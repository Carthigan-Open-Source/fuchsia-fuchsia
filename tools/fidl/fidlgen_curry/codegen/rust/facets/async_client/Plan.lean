-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.SdkPaths
import tools.fidl.fidlgen_curry.codegen.rust.IrAnalysis

/-!
# Target-Parameterized Async Client Planning & ABI Sizing (`Plan`)

Architecture-neutral type classification, request/response/event planning, identifier
collision escaping, and `TargetAbi` layout & budget heuristics for
`FidlgenCurry.Codegen.Rust.Facets.AsyncClient`, built over shared `IrAnalysis`
(`FidlPrimType`, `RustHandleKind`, `payloadWrapperNames`, `irTypeBorrows`, `irTypeHasHandles`,
`maxMsgBytesOfShape`, `al8`).
-/

open FidlgenCurry.Ir hiding shortName
open FidlgenCurry.Lower (alignUp)
open FidlgenCurry.Arch
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.SdkPaths
open FidlgenCurry.Codegen.Rust.IrAnalysis
open Sdk.Vx.Tcb.Fidl.Schema

namespace FidlgenCurry.Codegen.Rust.Facets.AsyncClient

/-- Shared structural recursion fuel (`32`, matching `Types` and `IrAnalysis`). -/
abbrev codecFuel : Nat := irAnalysisFuel

/-! ### Configuration & Reserved Identifiers -/

/-- Emission options for the Rust `AsyncClient` facet. -/
structure AsyncClientConfig where
  target : TargetAbi
  validatorCrate : String := "wire_validator"
  discoverables : List (String × String) := []
  standaloneModule : Bool := true
  emitMarkers : Bool := false
  emitSharedHelpers : Bool := true
  emitEncodedResponse : Bool := true
  emitSplitChannelFns : Bool := true
  lineWidth : Nat := 100
  deriving BEq, Repr

/-- Parameter names reserved inside generated async proxy methods and split encoders. -/
def asyncReservedParams : List String :=
  [ "ch", "cur", "handles", "raw_handles", "req_buf", "req_handles", "resp_buf", "resp_handles",
    "req_storage", "req_slice", "req_slice_buf", "req_disp", "nbytes", "nhandles",
    "dcount", "txid", "pending", "len", "fut", "msg", "reply", "polled", "tag",
    "out", "out_bytes", "out_handles", "ool", "hcount", "elems_start", "vi", "deadline" ]

/-- Maximum handle dispositions allocated on the stack (`8 * 20B = 160B`). -/
def maxStackReqHandles : Nat := 8

/-- Maximum reply `HandleInfo` slots allocated on the stack (`8 * 16B = 128B`). -/
def maxStackRespHandles : Nat := 8

def needsReqHandlesBuf (maxH : Nat) : Bool := maxH > maxStackReqHandles

/-- Inherent `<Proto>AsyncProxy` accessor names that FIDL method names must never collide with. -/
def proxyReservedMethods : List String :=
  [ "new", "from_async_client", "into_async_client", "async_client",
    "async_client_mut", "into_channel", "channel", "sealed_drop" ]

def asyncParamIdent (name : String) : String :=
  escapeIdent name asyncReservedParams "arg"

def asyncMethodIdent (name : String) : String :=
  escapeIdent name proxyReservedMethods "method"

/-! ### Async Client Type Classification -/

/-- Typed representation of a FIDL field in async client request/response/event positions. -/
inductive AsyncTy where
  | prim (p : FidlPrimType)
  | enumTy (declName rsName : String) (p : FidlPrimType) (strict : Bool)
  | bitsTy (declName rsName : String) (p : FidlPrimType) (strict : Bool) (mask : Nat)
  | handle (kind : RustHandleKind) (nullable : Bool) (objType : Nat := 0) (rights : Nat := 0x80000000)
  | string (maxLen : Option Nat) (nullable : Bool)
  | bytes (maxLen : Option Nat) (nullable : Bool)
  | boolVec (maxLen : Option Nat) (nullable : Bool)
  | scalarVec (elem : FidlPrimType) (maxLen : Option Nat) (nullable : Bool)
  | stringVec (elemMax : Option Nat) (elemNullable : Bool) (maxLen : Option Nat) (nullable : Bool)
  | structVec (declName rsName : String) (inlineSize : Nat) (borrows : Bool)
      (maxLen : Option Nat) (nullable : Bool)
  | tableTy (declName rsName : String) (borrows : Bool) (hasHandles : Bool)
      (rustSize : Nat := 16) (rustAlign : Nat := 8)
  | unionTy (declName rsName : String) (borrows : Bool) (hasHandles : Bool)
      (rustSize : Nat := 16) (rustAlign : Nat := 8)
  | raw
  deriving BEq, Repr

/-- One typed field in an async request, response, or event payload. -/
structure AsyncField where
  fidlName : String
  ident : String
  offset : Nat
  ty : AsyncTy
  deriving BEq, Repr

/-- Planned request encoding strategy for a request-bearing protocol method. -/
inductive AsyncReqPlan where
  | empty
  | typed (inlineSize maxHandles maxWireBytes : Nat) (hasOol : Bool) (fields : List AsyncField)
  | raw (maxHandles : Nat)
  deriving BEq, Repr

/-- Planned response or event decoding strategy for a response-bearing method. -/
inductive AsyncRespPlan where
  | empty
  | fields (fs : List AsyncField) (inlineSize maxWireBytes maxHandles : Nat)
  | flexibleOk
      (okFields : List AsyncField) (okInline : Bool) (okStructInline : Nat)
      (maxWireBytes maxHandles : Nat)
  | resultUnion
      (aliasName : String) (okFields : List AsyncField) (okInline : Bool) (okStructInline : Nat)
      (errTy : AsyncTy) (errInline : Bool) (errInlineSize : Nat) (hasFrameworkErr : Bool)
      (maxWireBytes maxHandles : Nat)
  | resultUnionRawOk
      (errTy : AsyncTy) (errInline : Bool) (errInlineSize : Nat) (hasFrameworkErr : Bool)
      (maxWireBytes maxHandles : Nat)
  | raw (maxHandles : Nat)
  deriving BEq, Repr

/-- Whether a struct member type can be encoded inline as a handle-free leaf inside `structVec`. -/
def isSimpleAsyncStructElem (lib : IrLibrary) : IrType → Bool
  | .primitive _ _ | .string _ _ _ | .vector (.primitive "uint8" _) _ _ _ => true
  | .identifier n false _ =>
    match lib.lookup n with
    | some (.enum en) => !en.members.isEmpty
    | some (.bits _) => true
    | _ => false
  | _ => false

/-- Whether `s` is a user-emitted handle-free struct with simple leaf fields (`structVec`). -/
def isSimpleAsyncStruct (lib : IrLibrary) (wrappers : List String) (s : IrStruct) : Bool :=
  !s.isAnonymous && !s.isEmptySuccessStruct && !wrappers.contains s.name &&
  !s.resource && s.shape.maxHandles == 0 && !s.members.isEmpty &&
  s.members.all (fun m => isSimpleAsyncStructElem lib m.type)

/-- Whether a simple leaf struct borrows lifetime `'a` in the `Types` facet. -/
def simpleStructBorrows (s : IrStruct) : Bool :=
  s.members.any (fun m =>
    match m.type with
    | .string .. | .vector (.primitive "uint8" _) .. => true
    | _ => false)

/-- Whether `tb`'s `Types`-generated `encode_at` takes `(&mut self, ..., handles, hcount)`. -/
def tableHasHandles (lib : IrLibrary) (tb : IrTable) : Bool :=
  tb.resource || tb.shape.maxHandles > 0 ||
    tb.members.any (fun m => irTypeHasHandles lib codecFuel m.type)

/-- Whether `u`'s `Types`-generated `encode_at` takes `(mut self, ..., handles, hcount)`. -/
def unionHasHandles (lib : IrLibrary) (u : IrUnion) : Bool :=
  u.resource || u.shape.maxHandles > 0 ||
    u.members.any (fun m => irTypeHasHandles lib codecFuel m.type)

/-- Classify a FIDL `IrType` into an `AsyncTy` (total on `fuel`). -/
def classifyAsyncType (lib : IrLibrary) : Nat → IrType → AsyncTy
  | 0, _ => .raw
  | _ + 1, t =>
    match t with
    | .primitive s _ => match primOfSubtype? s with | some p => .prim p | none => .raw
    | .string maxLen nullable _ => .string maxLen nullable
    | .handle subtype objType rights nullable _ =>
      .handle (RustHandleKind.classify subtype objType) nullable objType rights
    | .endpoint role protoName nullable _ =>
      .handle (RustHandleKind.classifyEndpoint lib true role protoName) nullable zxEndpointObjType zxEndpointRights
    | .internal s _ => if s == "framework_error" then .prim .int32 else .raw
    | .vector elem maxLen nullable _ =>
      match elem with
      | .primitive "uint8" _ => .bytes maxLen nullable
      | .primitive "bool" _ => .boolVec maxLen nullable
      | .primitive "float32" _ | .primitive "float64" _ => .raw
      | .primitive s _ =>
        match primOfSubtype? s with | some p => .scalarVec p maxLen nullable | none => .raw
      | .string elemMax elemNull _ => .stringVec elemMax elemNull maxLen nullable
      | .identifier n false _ =>
        match lib.lookupLocal n with
        | some (.struct s) =>
          let wrappers := payloadWrapperNames lib
          if isSimpleAsyncStruct lib wrappers s then
            .structVec n (typeIdent n) s.shape.inlineSize (simpleStructBorrows s) maxLen nullable
          else .raw
        | _ => .raw
      | _ => .raw
    | .identifier n nullable _ =>
      match lib.lookupLocal n with
      | some (.enum en) =>
        if nullable || en.members.isEmpty then .raw
        else match primOfSubtype? en.subtype with
          | some p => .enumTy n (typeIdent n) p en.strict
          | none => .raw
      | some (.bits b) =>
        if nullable then .raw
        else match primOfSubtype? b.subtype with
          | some p => .bitsTy n (typeIdent n) p b.strict b.mask
          | none => .raw
      | some (.protocol _) =>
        .handle (.clientEnd n s!"{typeIdent n}Marker") nullable zxEndpointObjType zxEndpointRights
      | some (.table tb) =>
        let cyclicDecls := computeCyclicDecls lib
        if !nullable && !tb.members.isEmpty && isEmittableTable cyclicDecls tb then
          let wrappers := payloadWrapperNames lib
          let borrows := tb.members.any (fun mem => irTypeBorrowsWith lib cyclicDecls wrappers codecFuel mem.type)
          .tableTy n (typeIdent tb.name) borrows (tableHasHandles lib tb)
        else .raw
      | some (.union u) =>
        let cyclicDecls := computeCyclicDecls lib
        if !nullable && isEmittableUnion cyclicDecls u then
          let wrappers := payloadWrapperNames lib
          let borrows := u.members.any (fun mem => irTypeBorrowsWith lib cyclicDecls wrappers codecFuel mem.type)
          .unionTy n (typeIdent n) borrows (unionHasHandles lib u)
        else .raw
      | _ =>
        match lib.lookup n with
        | some (.enum en) =>
          if nullable || en.members.isEmpty then .raw else match primOfSubtype? en.subtype with | some p => .prim p | none => .raw
        | some (.bits b) =>
          if nullable then .raw else match primOfSubtype? b.subtype with | some p => .prim p | none => .raw
        | some (.protocol _) => .handle .channel nullable zxEndpointObjType zxEndpointRights
        | _ => .raw
    | .array _ _ _ => .raw

def AsyncTy.borrows : AsyncTy → Bool
  | .prim _ | .enumTy _ _ _ _ | .bitsTy _ _ _ _ _ | .handle .. => false
  | .tableTy _ _ b _ _ _ | .unionTy _ _ b _ _ _ => b
  | _ => true

def AsyncTy.hasOol : AsyncTy → Bool
  | .prim _ | .enumTy _ _ _ _ | .bitsTy _ _ _ _ _ | .handle .. => false
  | _ => true

def AsyncTy.encodable : AsyncTy → Bool | .raw => false | _ => true

def AsyncTy.needsRawEnc : AsyncTy → Bool
  | .handle .. | .structVec .. | .tableTy .. | .unionTy .. => true
  | _ => false

def AsyncTy.usesRawHandles : AsyncTy → Bool
  | .handle .. => true
  | .tableTy _ _ _ hasH _ _ | .unionTy _ _ _ hasH _ _ => hasH
  | _ => false

def AsyncTy.isStringVec : AsyncTy → Bool
  | .stringVec .. => true
  | _ => false

def AsyncTy.decodable : AsyncTy → Bool
  | .raw | .scalarVec _ _ _ | .structVec .. | .tableTy .. | .unionTy .. => false
  | _ => true

def noOolAfterStringVec : List AsyncField → Bool
  | [] => true
  | f :: rest => (!f.ty.isStringVec || !rest.any (·.ty.hasOol)) && noOolAfterStringVec rest

def fieldsDecodable (fs : List AsyncField) : Bool :=
  fs.all (·.ty.decodable) && noOolAfterStringVec fs

/-! ### TargetAbi Return-Slot & Stack-Budget Modeling -/

def rustValueLayout (target : TargetAbi) : AsyncTy → Nat × Nat
  | .prim p | .enumTy _ _ p _ | .bitsTy _ _ p _ _ => primRustLayout p
  | .handle .. => (4, 4)
  | .string _ _ | .bytes _ _ | .raw | .structVec .. => (2 * target.ptrBytes, target.ptrBytes)
  | .boolVec _ _ | .scalarVec _ _ _ => (4 * target.ptrBytes, target.ptrBytes)
  | .stringVec _ _ _ _ => (8 * target.ptrBytes, target.ptrBytes)
  | .tableTy _ _ borrows _ sz al | .unionTy _ _ borrows _ sz al =>
    if borrows then (Nat.max sz (2 * target.ptrBytes), Nat.max al target.ptrBytes) else (sz, al)

def respFieldLayout (target : TargetAbi) (f : AsyncField) : Nat × Nat :=
  rustValueLayout target f.ty

def tupleRustLayout : List (Nat × Nat) → Nat × Nat
  | [] => (0, 1)
  | [single] => single
  | elems =>
    let maxA := elems.foldl (fun acc (_, a) => Nat.max acc a) 1
    let endOff := elems.foldl (fun off (sz, a) => alignUp off a + sz) 0
    (alignUp endOff maxA, maxA)

def resultWithStatusLayout (okSize okAlign : Nat) : Nat × Nat :=
  if okSize == 0 then (4, 4)
  else
    let align := Nat.max okAlign 4
    (alignUp (align + Nat.max okSize 4) align, align)

def resultPairLayout (okSz okAl errSz errAl : Nat) (errIsStatus : Bool) : Nat × Nat :=
  if errIsStatus then resultWithStatusLayout okSz okAl
  else
    let align := Nat.max okAl errAl
    let payload := Nat.max okSz errSz
    if payload == 0 then (1, 1) else (alignUp (align + payload) align, align)

private def optionRustLayout (sz al : Nat) : Nat × Nat :=
  let a := Nat.max al 1
  (alignUp (a + sz) a, a)

def respOkLayout (target : TargetAbi) (plan : AsyncRespPlan) : Nat × Nat :=
  match plan with
  | .empty => (0, 1)
  | .fields fs _ _ _ | .flexibleOk fs _ _ _ _ =>
    tupleRustLayout (fs.map (respFieldLayout target))
  | .resultUnion _ okFs _ _ errTy _ _ _ _ _ =>
    let (okSz, okAl) := tupleRustLayout (okFs.map (respFieldLayout target))
    let (errSz, errAl) := rustValueLayout target errTy
    let errIsStatus := match errTy with | .prim .int32 => true | _ => false
    resultPairLayout okSz okAl errSz errAl errIsStatus
  | .resultUnionRawOk errTy _ _ _ _ _ =>
    let (okSz, okAl) := rustValueLayout target .raw
    let (errSz, errAl) := rustValueLayout target errTy
    let errIsStatus := match errTy with | .prim .int32 => true | _ => false
    resultPairLayout okSz okAl errSz errAl errIsStatus
  | .raw _ => rustValueLayout target .raw

def respResultBytes (target : TargetAbi) (plan : AsyncRespPlan) : Nat :=
  let (sz, al) := respOkLayout target plan
  (resultWithStatusLayout sz al).1

def pollRespResultBytes (target : TargetAbi) (plan : AsyncRespPlan) : Nat :=
  let (sz, al) := respOkLayout target plan
  let (optSz, optAl) := optionRustLayout sz al
  (resultWithStatusLayout optSz optAl).1

def respUsesSret (target : TargetAbi) (plan : AsyncRespPlan) : Bool :=
  target.usesSret (respResultBytes target plan)

def pollRespUsesSret (target : TargetAbi) (plan : AsyncRespPlan) : Bool :=
  target.usesSret (pollRespResultBytes target plan)

def encodeHandlesUsesSret (target : TargetAbi) : Bool :=
  target.usesSret (resultWithStatusLayout (2 * target.ptrBytes) target.ptrBytes).1

def fitsStackReq (target : TargetAbi) (wireBytes : Nat) : Bool :=
  target.fitsStackSend wireBytes

def fitsStackResp (target : TargetAbi) (wireBytes : Nat) : Bool :=
  target.fitsStackSend wireBytes

def irTypeRustLayoutForTable (lib : IrLibrary) (wrappers : List String) : Nat → IrType → Nat × Nat
  | 0, _ => (24, 8)
  | fuel + 1, t =>
    match t with
    | .primitive s _ =>
      match primOfSubtype? s with | some p => primRustLayout p | none => (24, 8)
    | .handle _ _ _ nullable _ | .endpoint _ _ nullable _ => if nullable then (8, 4) else (4, 4)
    | .internal s _ => if s == "framework_error" then (4, 4) else (24, 8)
    | .string .. | .vector .. => (24, 8)
    | .array elem n _ =>
      match elem with
      | .primitive "uint8" _ => if n <= 32 then (n, 1) else (24, 8)
      | _ =>
        if n <= 16 then
          let (esz, eal) := irTypeRustLayoutForTable lib wrappers fuel elem
          (n * esz, eal)
        else (24, 8)
    | .identifier n nullable _ =>
      let base := match lookupFullDecl lib n with
        | some (.enum en) =>
          if en.members.isEmpty then (24, 8)
          else match primOfSubtype? en.subtype with | some p => primRustLayout p | none => (24, 8)
        | some (.bits b) =>
          match primOfSubtype? b.subtype with | some p => primRustLayout p | none => (24, 8)
        | some (.protocol _) => (4, 4)
        | some (.struct s) =>
          if !s.isAnonymous && !s.isEmptySuccessStruct && !wrappers.contains s.name then
            tupleRustLayout (s.members.map (fun m => irTypeRustLayoutForTable lib wrappers fuel m.type))
          else (24, 8)
        | some (.table tb) =>
          tupleRustLayout (tb.members.map (fun m =>
            let (msz, mal) := irTypeRustLayoutForTable lib wrappers fuel m.type
            optionRustLayout msz mal))
        | some (.union u) =>
          if !u.isResult && !u.members.isEmpty then
            let layouts := u.members.map (fun m => irTypeRustLayoutForTable lib wrappers fuel m.type)
            let maxA := layouts.foldl (fun acc (_, a) => Nat.max acc a) 1
            let maxS := layouts.foldl (fun acc (s, _) => Nat.max acc s) 0
            let tagA := if u.strict then maxA else Nat.max maxA 8
            (alignUp (tagA + maxS) tagA, tagA)
          else (24, 8)
        | none => (24, 8)
      if nullable then optionRustLayout base.1 base.2 else base

def tableRustLayout (lib : IrLibrary) (wrappers : List String) (tb : IrTable) : Nat × Nat :=
  tupleRustLayout (tb.members.map (fun m =>
    let (msz, mal) := irTypeRustLayoutForTable lib wrappers codecFuel m.type
    optionRustLayout msz mal))

def unionRustLayout (lib : IrLibrary) (wrappers : List String) (u : IrUnion) : Nat × Nat :=
  let layouts := u.members.map (fun m => irTypeRustLayoutForTable lib wrappers codecFuel m.type)
  let maxA := layouts.foldl (fun acc (_, a) => Nat.max acc a) 1
  let maxS := layouts.foldl (fun acc (s, _) => Nat.max acc s) 0
  let tagA := if u.strict then maxA else Nat.max maxA 8
  (alignUp (tagA + maxS) tagA, tagA)

/-! ### Method Planning -/

private def planFuel : Nat := codecFuel

def planAsyncRequest (lib : IrLibrary) (m : IrMethod) : AsyncReqPlan :=
  match m.requestPayload with
  | none => .empty
  | some (.identifier n false sh) =>
    match lib.lookup n with
    | some (.struct s) =>
      if s.members.isEmpty then .empty
      else
        let fs := s.members.map (fun mem => {
          fidlName := mem.name, ident := asyncParamIdent mem.name,
          offset := mem.fieldShape.offset, ty := classifyAsyncType lib planFuel mem.type
        })
        if fs.all (·.ty.encodable) then
          let hasOol := s.shape.maxOutOfLine > 0 || fs.any (·.ty.hasOol)
          .typed s.shape.inlineSize (Nat.min 64 s.shape.maxHandles) (maxMsgBytesOfShape s.shape) hasOol fs
        else .raw (Nat.min 64 sh.maxHandles)
    | some (.table tb) =>
      let cyclicDecls := computeCyclicDecls lib
      if !tb.members.isEmpty && isEmittableTable cyclicDecls tb then
        let wrappers := payloadWrapperNames lib
        let borrows := tb.members.any (fun mem => irTypeBorrowsWith lib cyclicDecls wrappers codecFuel mem.type)
        let hasH := tableHasHandles lib tb
        let (rSz, rAl) := tableRustLayout lib wrappers tb
        .typed tb.shape.inlineSize (Nat.min 64 tb.shape.maxHandles) (maxMsgBytesOfShape tb.shape) true
          [{ fidlName := "payload", ident := "payload", offset := 0,
             ty := .tableTy n (typeIdent tb.name) borrows hasH rSz rAl }]
      else .raw (Nat.min 64 sh.maxHandles)
    | _ => .raw (Nat.min 64 sh.maxHandles)
  | some ty => .raw (Nat.min 64 ty.shape.maxHandles)

private def extractResultOkFields (lib : IrLibrary) (okTy : IrType) :
    Option (List AsyncField × Bool × Nat) :=
  match okTy with
  | .identifier okName false okSh =>
    match lib.lookup okName with
    | some (.struct okS) =>
      let okFs := okS.members.map (fun om => {
        fidlName := om.name, ident := fieldIdent om.name,
        offset := om.fieldShape.offset, ty := classifyAsyncType lib planFuel om.type
      })
      if fieldsDecodable okFs then some (okFs, okSh.inlineSize ≤ 4, okSh.inlineSize) else none
    | _ => none
  | _ =>
    let ct := classifyAsyncType lib planFuel okTy
    if ct.decodable then
      let f : AsyncField := { fidlName := "payload", ident := "payload", offset := 0, ty := ct }
      some ([f], okTy.shape.inlineSize ≤ 4, okTy.shape.inlineSize)
    else none

def planAsyncResponse (lib : IrLibrary) (p : IrProtocol) (m : IrMethod) : AsyncRespPlan :=
  match m.responsePayload with
  | none => .empty
  | some respTy =>
    let maxH := Nat.min 64 respTy.shape.maxHandles
    let maxW := maxMsgBytesOfShape respTy.shape
    match respTy with
    | .identifier n false _ =>
      match lib.lookup n with
      | some (.struct s) =>
        if s.members.isEmpty then .empty
        else
          let fs := s.members.map (fun mem => {
            fidlName := mem.name, ident := fieldIdent mem.name,
            offset := mem.fieldShape.offset, ty := classifyAsyncType lib planFuel mem.type
          })
          if fieldsDecodable fs then .fields fs s.shape.inlineSize maxW maxH else .raw maxH
      | some (.table tb) =>
        let cyclicDecls := computeCyclicDecls lib
        if !tb.members.isEmpty && isEmittableTable cyclicDecls tb then
          let wrappers := payloadWrapperNames lib
          let borrows := tb.members.any (fun mem => irTypeBorrowsWith lib cyclicDecls wrappers codecFuel mem.type)
          let hasH := tableHasHandles lib tb
          let (rSz, rAl) := tableRustLayout lib wrappers tb
          .fields
            [{ fidlName := "payload", ident := "payload", offset := 0,
               ty := .tableTy n (typeIdent tb.name) borrows hasH rSz rAl }]
            tb.shape.inlineSize maxW maxH
        else .raw maxH
      | some (.union u) =>
        if !u.isResult then
          let cyclicDecls := computeCyclicDecls lib
          if isEmittableUnion cyclicDecls u then
            let wrappers := payloadWrapperNames lib
            let borrows := u.members.any (fun mem => irTypeBorrowsWith lib cyclicDecls wrappers codecFuel mem.type)
            let hasH := unionHasHandles lib u
            let (rSz, rAl) := unionRustLayout lib wrappers u
            .fields
              [{ fidlName := "payload", ident := "payload", offset := 0,
                 ty := .unionTy n (typeIdent u.name) borrows hasH rSz rAl }]
              u.shape.inlineSize maxW maxH
          else .raw maxH
        else
          let hasFw := u.members.any (·.ordinal == 3)
          match u.members.find? (·.ordinal == 1), u.members.find? (·.ordinal == 2) with
          | some okMem, some errMem =>
            let errTy := classifyAsyncType lib planFuel errMem.type
            let errSz := errMem.type.shape.inlineSize
            let aliasName := s!"{typeIdent p.name}{variantIdent m.name}Result"
            if !errTy.decodable then .raw maxH
            else match extractResultOkFields lib okMem.type with
              | some (okFs, okInl, okInlSz) =>
                .resultUnion aliasName okFs okInl okInlSz errTy (errSz ≤ 4) errSz hasFw maxW maxH
              | none => .raw maxH
          | some okMem, none =>
            if !hasFw then .raw maxH
            else match extractResultOkFields lib okMem.type with
              | some (okFs, okInl, okInlSz) => .flexibleOk okFs okInl okInlSz maxW maxH
              | none => .raw maxH
          | _, _ => .raw maxH
      | _ => .raw maxH
    | _ => .raw maxH

def planSplitAsyncResponse (lib : IrLibrary) (p : IrProtocol) (m : IrMethod) : AsyncRespPlan :=
  match planAsyncResponse lib p m with
  | .raw maxH =>
    match m.responsePayload with
    | some (.identifier n false _) =>
      match lib.lookup n with
      | some (.union u) =>
        if !u.isResult then .raw maxH
        else
          let hasFw := u.members.any (·.ordinal == 3)
          let maxW := maxMsgBytesOfShape u.shape
          match u.members.find? (·.ordinal == 1), u.members.find? (·.ordinal == 2) with
          | some _, some errMem =>
            let errTy := classifyAsyncType lib planFuel errMem.type
            let errSz := errMem.type.shape.inlineSize
            if errTy.decodable then
              .resultUnionRawOk errTy (errSz ≤ 4) errSz hasFw maxW maxH
            else .raw maxH
          | _, _ => .raw maxH
      | _ => .raw maxH
    | _ => .raw maxH
  | other => other

def AsyncRespPlan.borrows : AsyncRespPlan → Bool
  | .empty => false
  | .fields fs _ _ _ | .flexibleOk fs _ _ _ _ => fs.any (·.ty.borrows)
  | .resultUnion _ okFs _ _ errTy _ _ _ _ _ => okFs.any (·.ty.borrows) || errTy.borrows
  | .resultUnionRawOk .. | .raw _ => true

def AsyncRespPlan.maxHandles : AsyncRespPlan → Nat
  | .empty => 0
  | .fields _ _ _ mh | .flexibleOk _ _ _ _ mh => mh
  | .resultUnion _ _ _ _ _ _ _ _ _ mh => mh
  | .resultUnionRawOk _ _ _ _ _ mh => mh
  | .raw mh => mh

def AsyncRespPlan.needsRespBuf (target : TargetAbi) : AsyncRespPlan → Bool
  | .empty => false
  | .fields fs _ maxW _ | .flexibleOk fs _ _ maxW _ => fs.any (·.ty.borrows) || !fitsStackResp target maxW
  | .resultUnion _ okFs _ _ errTy _ _ _ maxW _ =>
    okFs.any (·.ty.borrows) || errTy.borrows || !fitsStackResp target maxW
  | .resultUnionRawOk .. | .raw _ => true

def AsyncRespPlan.needsRespHandles (plan : AsyncRespPlan) : Bool :=
  (plan.borrows && plan.maxHandles > 0) || plan.maxHandles > maxStackRespHandles

def AsyncRespPlan.stackRespBytes : AsyncRespPlan → Nat
  | .empty => 24
  | .fields _ _ maxW _ => Nat.max 24 (al8 maxW)
  | .flexibleOk _ _ _ maxW _ | .resultUnion _ _ _ _ _ _ _ _ maxW _
  | .resultUnionRawOk _ _ _ _ maxW _ => Nat.max 32 (al8 maxW)
  | .raw _ => 0

/-! ### Pure-Kernel Target-Independence Properties -/

theorem respUsesSret_eq_iff (target : TargetAbi) (plan : AsyncRespPlan) :
    respUsesSret target plan = true ↔ respResultBytes target plan > target.maxRegReturnBytes := by
  simp [respUsesSret, TargetAbi.usesSret]

theorem respUsesSret_mono (t1 t2 : TargetAbi) (plan : AsyncRespPlan)
    (hptr : t1.ptrBytes = t2.ptrBytes)
    (hmax : t1.maxRegReturnBytes ≤ t2.maxRegReturnBytes)
    (h : respUsesSret t2 plan = true) :
    respUsesSret t1 plan = true := by
  have hbytes : respResultBytes t1 plan = respResultBytes t2 plan := by
    have hok : respOkLayout t1 plan = respOkLayout t2 plan := by
      cases plan with
      | empty => rfl
      | fields fs _ _ _ | flexibleOk fs _ _ _ _ =>
        have hmap : fs.map (respFieldLayout t1) = fs.map (respFieldLayout t2) := by
          apply List.map_congr_left
          intro f _
          cases fty : f.ty <;> simp [respFieldLayout, rustValueLayout, hptr, fty]
        simp [respOkLayout, hmap]
      | resultUnion _ okFs _ _ errTy _ _ _ _ _ =>
        have hmap : okFs.map (respFieldLayout t1) = okFs.map (respFieldLayout t2) := by
          apply List.map_congr_left
          intro f _
          cases fty : f.ty <;> simp [respFieldLayout, rustValueLayout, hptr, fty]
        have herr : rustValueLayout t1 errTy = rustValueLayout t2 errTy := by
          cases errTy <;> simp [rustValueLayout, hptr]
        simp [respOkLayout, hmap, herr]
      | resultUnionRawOk errTy _ _ _ _ _ =>
        cases errTy <;> simp [respOkLayout, rustValueLayout, hptr]
      | raw _ =>
        simp [respOkLayout, rustValueLayout, hptr]
    simp [respResultBytes, hok]
  rw [respUsesSret_eq_iff] at h ⊢
  omega

theorem respUsesSret_empty_false (target : TargetAbi) (h : 4 ≤ target.maxRegReturnBytes) :
    respUsesSret target .empty = false := by
  simp [respUsesSret, TargetAbi.usesSret, respResultBytes, respOkLayout, resultWithStatusLayout]
  omega

theorem fitsStackReq_eq_iff (target : TargetAbi) (n : Nat) :
    fitsStackReq target n = true ↔ n ≤ target.codegenBudget.maxStackSendBytes := by
  simp [fitsStackReq, TargetAbi.fitsStackSend]

theorem needsRespHandles_iff (plan : AsyncRespPlan) :
    plan.needsRespHandles = true ↔
      (plan.borrows = true ∧ plan.maxHandles > 0) ∨ plan.maxHandles > maxStackRespHandles := by
  simp [AsyncRespPlan.needsRespHandles]

theorem scalarVec_resp_not_decodable (elem : FidlPrimType) (m : Option Nat) (n : Bool) :
    (AsyncTy.scalarVec elem m n).decodable = false :=
  rfl

theorem fieldsDecodable_noOolAfterStringVec (fs : List AsyncField)
    (h : fieldsDecodable fs = true) :
    noOolAfterStringVec fs = true := by
  simp [fieldsDecodable] at h
  exact h.2

theorem resultUnionRawOk_borrows (errTy : AsyncTy) (errInl : Bool) (errSz : Nat)
    (hasFw : Bool) (maxW maxH : Nat) :
    (AsyncRespPlan.resultUnionRawOk errTy errInl errSz hasFw maxW maxH).borrows = true :=
  rfl

theorem unionTy_resp_not_decodable (dn rs : String) (b h : Bool) (sz al : Nat) :
    (AsyncTy.unionTy dn rs b h sz al).decodable = false :=
  rfl

theorem unionTy_borrows_eq (dn rs : String) (b h : Bool) (sz al : Nat) :
    (AsyncTy.unionTy dn rs b h sz al).borrows = b :=
  rfl

theorem tableTy_borrows_eq (dn rs : String) (b h : Bool) (sz al : Nat) :
    (AsyncTy.tableTy dn rs b h sz al).borrows = b :=
  rfl

end FidlgenCurry.Codegen.Rust.Facets.AsyncClient
