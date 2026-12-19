/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Imports
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.rust.SdkPaths
import tools.fidl.fidlgen_curry.codegen.rust.Builders
import tools.fidl.fidlgen_curry.codegen.rust.IrAnalysis
import tools.fidl.fidlgen_curry.codegen.rust.facets.sync_client.Transport

/-!
# Structured Rust AST Facet: Synchronous Client Proxies (`SyncClient`)

Architecture-neutral, AST-backed emitter for `#![no_std]`, `#![forbid(unsafe_code)]`
synchronous FIDL v2 client proxies (`<Proto>SynchronousProxy`), built over shared
`SdkPaths`, `Builders`, and `IrAnalysis`.
-/

open Sdk.Vx.Tcb.Fidl.Schema
open FidlgenCurry.Ir
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.Print
open FidlgenCurry.Codegen.Rust.SdkPaths
open FidlgenCurry.Codegen.Rust.Builders
open FidlgenCurry.Codegen.Rust.IrAnalysis

namespace FidlgenCurry.Codegen.Rust.Facets.SyncClient

export FidlgenCurry.Codegen.Rust.IrAnalysis (payloadWrapperNames)

/-! ### Client Type Classification & Request/Response Planning -/

inductive SyncType where
  | prim (p : FidlPrimType)
  | enumTy (declName rsName : String) (p : FidlPrimType) (strict : Bool)
  | bitsTy (declName rsName : String) (p : FidlPrimType) (strict : Bool) (mask : Nat)
  | handle (kind : RustHandleKind) (nullable : Bool) (objType : Nat := 0) (rights : Nat := 0x80000000)
  | string (maxLen : Option Nat) (nullable : Bool)
  | bytes (maxLen : Option Nat) (nullable : Bool)
  | boolVec (maxLen : Option Nat) (nullable : Bool)
  | stringVec (elemMax : Option Nat) (elemNullable : Bool) (maxLen : Option Nat) (nullable : Bool)
  | structVec (declName rsName : String) (inlineSize : Nat) (borrows : Bool) (maxLen : Option Nat) (nullable : Bool)
  | structTy (declName rsName : String) (inlineSize : Nat) (borrows : Bool) (nullable : Bool := false)
  | tableTy (declName rsName : String) (borrows : Bool) (hasHandles : Bool := false)
  | unionTy (declName rsName : String) (borrows : Bool) (hasHandles : Bool := false)
  | raw
  deriving BEq, Repr

def isSimpleClientType (lib : IrLibrary) : IrType → Bool
  | .primitive _ _ | .string _ _ _ | .handle _ _ _ _ _ | .endpoint _ _ _ _
  | .vector (.primitive "uint8" _) _ _ _ | .internal "framework_error" _ => true
  | .identifier n false _ =>
    match lib.lookup n with
    | some (.enum en) => !en.members.isEmpty
    | some (.bits _) | some (.protocol _) => true
    | _ => false
  | _ => false

def simpleTypeBorrows : IrType → Bool
  | .string _ _ _ | .vector (.primitive "uint8" _) _ _ _ => true
  | _ => false

def isTableFieldType (lib : IrLibrary) : Nat → IrType → Bool
  | 0, _ => false
  | fuel + 1, t =>
    if isSimpleClientType lib t then
      match t with | .handle .. | .endpoint .. => false | _ => true
    else match t with
      | .identifier n false _ =>
        match lib.lookup n with
        | some (.table sub) =>
          !sub.resource && !sub.members.isEmpty && sub.shape.maxHandles == 0 &&
          sub.members.all (fun m => isTableFieldType lib fuel m.type)
        | _ => false
      | _ => false

def isSimpleSyncStruct (lib : IrLibrary) (wrappers : List String) (s : IrStruct) : Bool :=
  !s.isAnonymous && !s.isEmptySuccessStruct && !wrappers.contains s.name &&
  !s.members.isEmpty && s.members.all (fun m => isSimpleClientType lib m.type)

def structBorrows (s : IrStruct) : Bool := s.members.any (fun m => simpleTypeBorrows m.type)

def isSimpleSyncUnion (lib : IrLibrary) (u : IrUnion) : Bool :=
  !u.isResult && !u.members.isEmpty && u.members.all (fun m => isSimpleClientType lib m.type)

def unionBorrows (u : IrUnion) : Bool := u.members.any (fun m => simpleTypeBorrows m.type)

def unionHasHandles (lib : IrLibrary) (u : IrUnion) : Bool :=
  u.resource || u.shape.maxHandles > 0 ||
    u.members.any (fun m => irTypeHasHandles lib codecFuel m.type)

def isSimpleSyncTable (lib : IrLibrary) (t : IrTable) : Bool :=
  !t.resource && !t.members.isEmpty && t.shape.maxHandles == 0 &&
  t.members.all (fun m => isTableFieldType lib codecFuel m.type)

def tableTypeBorrows (lib : IrLibrary) : Nat → IrType → Bool
  | 0, _ => false
  | fuel + 1, t =>
    if simpleTypeBorrows t then true
    else match t with
      | .identifier n false _ =>
        match lib.lookup n with
        | some (.table sub) => sub.members.any (fun m => tableTypeBorrows lib fuel m.type)
        | _ => false
      | _ => false

def tableBorrows (lib : IrLibrary) (t : IrTable) : Bool :=
  t.members.any (fun m => tableTypeBorrows lib codecFuel m.type)

/-- Classify a FIDL `IrType` into a `SyncType`. -/
def classifyType (lib : IrLibrary) (wrappers : List String) (t : IrType)
    (allowBoxStruct : Bool := false) : SyncType :=
  match t with
  | .primitive s _ =>
    match primOfSubtype? s with | some p => .prim p | none => .raw
  | .string m nullable _ => .string m nullable
  | .handle subtype objType rights nullable _ =>
    .handle (RustHandleKind.classify subtype objType) nullable objType rights
  | .endpoint role protoName nullable _ =>
    .handle (RustHandleKind.classifyEndpoint lib true role protoName) nullable zxEndpointObjType zxEndpointRights
  | .internal s _ => if s == "framework_error" then .prim .int32 else .raw
  | .vector elem m nullable _ =>
    match elem with
    | .primitive "uint8" _ => .bytes m nullable
    | .primitive "bool" _ => .boolVec m nullable
    | .string em en _ => .stringVec em en m nullable
    | .identifier n false _ =>
      match lib.lookupLocal n with
      | some (.struct s) =>
        if s.shape.maxHandles == 0 && isSimpleSyncStruct lib wrappers s then
          .structVec n (typeIdent n) s.shape.inlineSize (structBorrows s) m nullable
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
    | some (.struct s) =>
      if (!nullable || allowBoxStruct) && isSimpleSyncStruct lib wrappers s then
        .structTy n (typeIdent n) s.shape.inlineSize (structBorrows s) nullable
      else .raw
    | some (.table tb) =>
      if !nullable && isSimpleSyncTable lib tb then .tableTy n (typeIdent tb.name) (tableBorrows lib tb) else .raw
    | some (.union u) =>
      if !nullable && isSimpleSyncUnion lib u then
        .unionTy n (typeIdent n) (unionBorrows u) (unionHasHandles lib u)
      else .raw
    | none =>
      match lib.lookup n with
      | some (.enum en) => if nullable || en.members.isEmpty then .raw else match primOfSubtype? en.subtype with | some p => .prim p | none => .raw
      | some (.bits b) => if nullable then .raw else match primOfSubtype? b.subtype with | some p => .prim p | none => .raw
      | some (.protocol _) => .handle .channel nullable zxEndpointObjType zxEndpointRights
      | _ => .raw
  | .array .. => .raw

def SyncType.paramTy : SyncType → RustTy
  | .prim p => primToRustTy p
  | .enumTy _ rs _ _ | .bitsTy _ rs _ _ _ => RustTy.named (RustPath.plain rs)
  | .handle hk nullable _ _ => hk.rustTy nullable
  | .string _ n => wrapOptTy n (RustTy.strRef none)
  | .bytes _ n => wrapOptTy n (RustTy.byteSlice none false)
  | .boolVec _ n => wrapOptTy n (.ref none false (.slice RustTy.bool))
  | .stringVec _ en _ n => wrapOptTy n (.ref none false (.slice (wrapOptTy en (RustTy.strRef none))))
  | .structVec _ rs _ b _ n =>
    wrapOptTy n (.ref none false (.slice (RustTy.named (RustPath.plain rs) (if b then [.lifetime "_"] else []))))
  | .structTy _ rs _ b n => wrapOptTy n (RustTy.named (RustPath.plain rs) (if b then [.lifetime "_"] else []))
  | .tableTy _ rs b h =>
    let base := RustTy.named (RustPath.plain rs) (if b then [.lifetime "_"] else [])
    if h then base else .ref none false base
  | .unionTy _ rs b _ => RustTy.named (RustPath.plain rs) (if b then [.lifetime "_"] else [])
  | .raw => RustTy.byteSlice none false

def SyncType.respTy (fidlName : String) : SyncType → RustTy
  | .prim .int32 => if fidlName == "status" then unitResultTy else RustTy.i32
  | .prim p => primToRustTy p
  | .enumTy _ rs _ _ | .bitsTy _ rs _ _ _ => RustTy.named (RustPath.plain rs)
  | .handle hk nullable _ _ => hk.rustTy nullable
  | .string _ n => wrapOptTy n (RustTy.strRef (some "a"))
  | .bytes _ n => wrapOptTy n (RustTy.byteSlice (some "a") false)
  | .boolVec _ n => wrapOptTy n (RustTy.named (vecViewsPath "BoolVec") [.lifetime "a"])
  | .stringVec _ en _ n =>
    wrapOptTy n (RustTy.named (vecViewsPath (if en then "OptStringVec" else "StringVec")) [.lifetime "a"])
  | .structTy _ rs _ b n => wrapOptTy n (RustTy.named (RustPath.plain rs) (if b then [.lifetime "a"] else []))
  | _ => RustTy.named (RustPath.plain "EncodedResponse") [.lifetime "a"]

def SyncType.errTy : SyncType → RustTy
  | .prim .int32 => statusTy
  | other => other.respTy ""

def SyncType.decodableFlatResp : SyncType → Bool
  | .prim _ | .enumTy .. | .bitsTy .. | .string .. | .bytes .. | .boolVec .. | .stringVec .. => true
  | _ => false

def SyncType.decodableCursorVal : SyncType → Bool
  | .prim _ | .enumTy .. | .bitsTy .. | .handle .. | .string .. | .bytes .. | .structTy .. => true
  | _ => false

/-- Recursively check that `t` (and every member of any nested `.structTy`) can be decoded
    through `DecodeCursor` with `take_handle_*` rights attenuation rather than falling back
    to an opaque `EncodedResponse`. -/
def SyncType.allCursorDecodable (lib : IrLibrary) (wrappers : List String) : Nat → SyncType → Bool
  | 0, _ => false
  | fuel + 1, t =>
    match t with
    | .prim _ | .enumTy .. | .bitsTy .. | .handle .. | .string .. | .bytes .. => true
    | .structTy declName _ _ _ _ =>
      match lib.lookup declName with
      | some (.struct s) =>
        s.members.all (fun m => SyncType.allCursorDecodable lib wrappers fuel (classifyType lib wrappers m.type true))
      | _ => false
    | _ => false

def SyncType.cursorRespTy (fidlName : String) (t : SyncType) : RustTy :=
  if t.decodableCursorVal then t.respTy fidlName
  else RustTy.named (RustPath.plain "EncodedResponse") [.lifetime "a"]

def SyncType.cursorErrTy (t : SyncType) : RustTy :=
  if t.decodableCursorVal then t.errTy
  else RustTy.named (RustPath.plain "EncodedResponse") [.lifetime "a"]

def SyncType.mutatesDecodeCursor (lib : IrLibrary) (wrappers : List String) : Nat → SyncType → Bool
  | 0, _ => false
  | fuel + 1, t =>
    match t with
    | .prim _ | .enumTy .. | .bitsTy .. => false
    | .handle .. | .string .. | .bytes .. => true
    | .structTy declName _ _ _ nullable =>
      nullable ||
      match lib.lookup declName with
      | some (.struct s) =>
        s.members.any (fun m => SyncType.mutatesDecodeCursor lib wrappers fuel (classifyType lib wrappers m.type true))
      | _ => true
    | _ => true

def SyncType.respBorrows : SyncType → Bool
  | .prim _ | .enumTy .. | .bitsTy .. | .handle .. => false
  | .structTy _ _ _ b _ => b
  | _ => true

def SyncType.hasOol : SyncType → Bool
  | .prim _ | .enumTy .. | .bitsTy .. | .handle .. => false
  | .structTy _ _ _ b _ => b
  | _ => true

def SyncType.hasHandles : SyncType → Bool
  | .handle .. => true | .tableTy _ _ _ h | .unionTy _ _ _ h => h | _ => false

def SyncType.encodableReq (twoWay : Bool := false) : SyncType → Bool
  | .raw => false
  | .unionTy _ _ _ true => !twoWay
  | _ => true

structure ReqField where
  fidlName : String
  param : String
  offset : Nat
  ty : SyncType
  deriving BEq, Repr

inductive ReqPlan where
  | empty
  | typed (inlineSize maxHandles maxWireBytes : Nat) (hasOol : Bool) (fields : List ReqField)
  | raw (maxHandles : Nat)
  deriving BEq, Repr

structure RespField where
  fidlName : String
  var : String
  offset : Nat
  ty : SyncType
  irTy : IrType
  deriving Repr

def respFieldsRustTy : List RespField → RustTy
  | [] => RustTy.unit
  | [f] => f.ty.respTy f.fidlName
  | fs => .tuple (fs.map (fun f => f.ty.respTy f.fidlName))

def cursorFieldsRustTy : List RespField → RustTy
  | [] => RustTy.unit
  | [f] => f.ty.cursorRespTy f.fidlName
  | fs => .tuple (fs.map (fun f => f.ty.cursorRespTy f.fidlName))

def cursorResultUsesAlias (okFs : List RespField) (errTy : SyncType) : Bool :=
  okFs.all (·.ty.decodableCursorVal) && errTy.decodableCursorVal

inductive RespPlan where
  | empty
  | single (fidlName : String) (ty : SyncType) (inlineSize maxWireBytes : Nat)
  | resultUnion (aliasName : String) (okIsUnit : Bool) (okFieldName : String) (okTy : SyncType)
      (okInline : Bool) (okOffset okStructInline : Nat) (errTy : SyncType)
      (errInline : Bool) (errInlineSize : Nat) (hasFw : Bool) (maxWireBytes : Nat)
  | cursorStruct (fields : List RespField) (inlineSize maxWireBytes maxHandles : Nat)
      (borrowsH : Bool) (payloadIrTy : IrType)
  | cursorFlexibleOk (okFields : List RespField) (okInline : Bool) (okStructInline : Nat)
      (maxWireBytes maxHandles : Nat) (borrowsH : Bool) (payloadIrTy : IrType)
  | cursorResultUnion (aliasName : String) (okFields : List RespField) (okInline : Bool)
      (okStructInline : Nat) (errTy : SyncType) (errInline : Bool) (errInlineSize : Nat)
      (hasFw : Bool) (maxWireBytes maxHandles : Nat) (borrowsH : Bool) (payloadIrTy : IrType)
  | raw
  deriving Repr

def planRequest (lib : IrLibrary) (wrappers : List String) (m : IrMethod)
    (allowTablePayloads : Bool := false) : ReqPlan :=
  match m.requestPayload with
  | none => .empty
  | some (.identifier n false sh) =>
    match lib.lookup n with
    | some (.struct s) =>
      let fields := s.members.map (fun mem =>
        { fidlName := mem.name, param := clientParamIdent mem.name
          offset := mem.fieldShape.offset, ty := classifyType lib wrappers mem.type })
      if fields.all (·.ty.encodableReq m.hasResponse) then
        .typed s.shape.inlineSize s.shape.maxHandles (maxMsgBytesOfShape s.shape)
          (s.shape.maxOutOfLine > 0 || fields.any (·.ty.hasOol)) fields
      else .raw sh.maxHandles
    | some (.table tb) =>
      if allowTablePayloads && !tb.members.isEmpty then
        let hasH := tb.resource || tb.shape.maxHandles > 0
        .typed tb.shape.inlineSize (Nat.min 64 tb.shape.maxHandles) (maxMsgBytesOfShape tb.shape) true
          [{ fidlName := "payload", param := "payload", offset := 0
             ty := .tableTy n (typeIdent tb.name) (tableBorrows lib tb) hasH }]
      else .raw sh.maxHandles
    | _ => .raw sh.maxHandles
  | some ty => .raw ty.shape.maxHandles

def planHandleResponse (lib : IrLibrary) (wrappers : List String) (p : IrProtocol) (m : IrMethod)
    (respTy : IrType) : RespPlan :=
  let maxH := Nat.min 64 respTy.shape.maxHandles
  let maxW := maxMsgBytesOfShape respTy.shape
  let borrowsH := irTypeBorrowsHandles lib syncFuel respTy
  let mkF (name : String) (off : Nat) (irTy : IrType) : RespField :=
    { fidlName := name, var := "f_" ++ fieldIdent name, offset := off
      ty := classifyType lib wrappers irTy true, irTy := irTy }
  let fallback := RespPlan.cursorStruct [mkF "payload" 0 respTy] respTy.shape.inlineSize maxW maxH borrowsH respTy
  match respTy with
  | .identifier n false _ =>
    match lib.lookup n with
    | some (.struct s) =>
      .cursorStruct (s.members.map (fun mem => mkF mem.name mem.fieldShape.offset mem.type))
        s.shape.inlineSize maxW maxH borrowsH respTy
    | some (.union u) =>
      if !u.isResult then fallback else
      match u.members.find? (·.ordinal == 1), u.members.find? (·.ordinal == 2) with
      | some okMem, some errMem =>
        let errTy := classifyType lib wrappers errMem.type true
        let errSz := errMem.type.shape.inlineSize
        let errInl := errSz <= 4
        let hasFw := u.members.any (·.ordinal == 3)
        let aliasName := s!"{typeIdent p.name}{variantIdent m.name}Result"
        let (okFs, okSz) := match okMem.type with
          | .identifier okN false okSh =>
            match lib.lookup okN with
            | some (.struct okS) => (okS.members.map (fun om => mkF om.name om.fieldShape.offset om.type), okSh.inlineSize)
            | _ => ([mkF "payload" 0 okMem.type], okSh.inlineSize)
          | _ => ([mkF "payload" 0 okMem.type], okMem.type.shape.inlineSize)
        .cursorResultUnion aliasName okFs (okSz <= 4) okSz errTy errInl errSz hasFw maxW maxH borrowsH respTy
      | some okMem, none =>
        let hasFw := u.members.any (·.ordinal == 3)
        if !hasFw then fallback else
        let (okFs, okSz) := match okMem.type with
          | .identifier okN false okSh =>
            match lib.lookup okN with
            | some (.struct okS) => (okS.members.map (fun om => mkF om.name om.fieldShape.offset om.type), okSh.inlineSize)
            | _ => ([mkF "payload" 0 okMem.type], okSh.inlineSize)
          | _ => ([mkF "payload" 0 okMem.type], okMem.type.shape.inlineSize)
        .cursorFlexibleOk okFs (okSz <= 4) okSz maxW maxH borrowsH respTy
      | _, _ => fallback
    | _ => fallback
  | _ => fallback

def planResponse (lib : IrLibrary) (wrappers : List String) (p : IrProtocol) (m : IrMethod) : RespPlan :=
  match m.responsePayload with
  | none => .empty
  | some respTy =>
    if respTy.shape.maxHandles > 0 then planHandleResponse lib wrappers p m respTy
    else match respTy with
      | .identifier n false _ =>
        match lib.lookup n with
        | some (.struct s) =>
          match s.members with
          | [] => .empty
          | [mem] =>
            let cty := classifyType lib wrappers mem.type
            if cty.decodableFlatResp && mem.fieldShape.offset == 0 then
              .single mem.name cty s.shape.inlineSize (maxMsgBytesOfShape s.shape)
            else .raw
          | _ => .raw
        | some (.union u) =>
          if !u.isResult then .raw else
          match u.members.find? (·.ordinal == 1), u.members.find? (·.ordinal == 2) with
          | some okMem, some errMem =>
            let errCty := classifyType lib wrappers errMem.type
            let errSz := errMem.type.shape.inlineSize
            let errInl := errSz <= 4
            let hasFw := u.members.any (·.ordinal == 3)
            let aliasName := s!"{typeIdent p.name}{variantIdent m.name}Result"
            let maxW := maxMsgBytesOfShape u.shape
            if !errCty.decodableFlatResp then .raw
            else match okMem.type with
              | .identifier okN false okSh =>
                match lib.lookup okN with
                | some (.struct okS) =>
                  match okS.members with
                  | [] => .resultUnion aliasName true "" (.prim .uint8) (okSh.inlineSize <= 4) 0 okSh.inlineSize errCty errInl errSz hasFw maxW
                  | [om] =>
                    let okCty := classifyType lib wrappers om.type
                    if okCty.decodableFlatResp then
                      .resultUnion aliasName false om.name okCty (okSh.inlineSize <= 4) om.fieldShape.offset okSh.inlineSize errCty errInl errSz hasFw maxW
                    else .raw
                  | _ => .raw
                | _ => .raw
              | _ => .raw
          | _, _ => .raw
        | _ => .raw
      | _ => .raw

def RespPlan.maxRespHandles : RespPlan → Nat
  | .cursorStruct _ _ _ maxH _ _
  | .cursorFlexibleOk _ _ _ _ maxH _ _
  | .cursorResultUnion _ _ _ _ _ _ _ _ _ maxH _ _ => maxH
  | _ => 0

def RespPlan.borrows : RespPlan → Bool
  | .empty => false
  | .single _ ty _ _ => ty.respBorrows
  | .resultUnion _ okIsUnit _ okTy _ _ _ errTy .. => (!okIsUnit && okTy.respBorrows) || errTy.respBorrows
  | .cursorStruct fs .. | .cursorFlexibleOk fs .. => fs.any (·.ty.respBorrows)
  | .cursorResultUnion _ okFs _ _ errTy .. => okFs.any (·.ty.respBorrows) || errTy.respBorrows
  | .raw => true

def RespPlan.borrowsHandles : RespPlan → Bool
  | .cursorStruct _ _ _ _ bh _
  | .cursorFlexibleOk _ _ _ _ _ bh _
  | .cursorResultUnion _ _ _ _ _ _ _ _ _ _ bh _ => bh
  | _ => false

def RespPlan.needsRespBuf : RespPlan → Bool
  | .empty => false
  | .single _ ty _ maxW => ty.respBorrows || maxW > maxStackRespBytes
  | .resultUnion _ okIsUnit _ okTy _ _ _ errTy _ _ _ maxW =>
    (!okIsUnit && okTy.respBorrows) || errTy.respBorrows || maxW > maxStackRespBytes
  | .cursorStruct fs _ maxW .. => fs.any (·.ty.respBorrows) || maxW > maxStackRespBytes
  | .cursorFlexibleOk fs _ _ maxW .. => fs.any (·.ty.respBorrows) || maxW > maxStackRespBytes
  | .cursorResultUnion _ okFs _ _ errTy _ _ _ maxW .. =>
    okFs.any (·.ty.respBorrows) || errTy.respBorrows || maxW > maxStackRespBytes
  | .raw => true

def RespPlan.needsRespHandles (p : RespPlan) : Bool :=
  p.borrowsHandles || (p.borrows && p.maxRespHandles > 0) || p.maxRespHandles > maxStackRespHandles

def RespPlan.stackRespBytes : RespPlan → Nat
  | .empty => 24
  | .single _ _ _ maxW | .cursorStruct _ _ maxW .. => Nat.max 24 (al8 maxW)
  | .resultUnion _ _ _ _ _ _ _ _ _ _ _ maxW
  | .cursorFlexibleOk _ _ _ maxW ..
  | .cursorResultUnion _ _ _ _ _ _ _ _ maxW .. => Nat.max 32 (al8 maxW)
  | .raw => 0

def RespPlan.okRustTy : RespPlan → RustTy
  | .empty => RustTy.unit
  | .single name ty _ _ => ty.respTy name
  | .resultUnion aliasName okIsUnit _ okTy _ _ _ errTy .. =>
    RustTy.named (RustPath.plain aliasName)
      (if (!okIsUnit && okTy.respBorrows) || errTy.respBorrows then [.lifetime "a"] else [])
  | .cursorStruct fs .. | .cursorFlexibleOk fs .. => cursorFieldsRustTy fs
  | .cursorResultUnion aliasName okFs _ _ errTy .. =>
    if cursorResultUsesAlias okFs errTy then
      RustTy.named (RustPath.plain aliasName)
        (if okFs.any (·.ty.respBorrows) || errTy.respBorrows then [.lifetime "a"] else [])
    else
      RustTy.result (cursorFieldsRustTy okFs) errTy.cursorErrTy
  | .raw => RustTy.named (RustPath.plain "EncodedResponse") [.lifetime "a"]

/-! ### Safe AST Request Encoding (`vx_fidl_codec::enc`) -/

def emitEncodeLeafStmts (ty : SyncType) (bufVar : String) (offExpr valExpr : RustExpr)
    (useDisp : Bool := false) : List RustStmt :=
  let b := .var bufVar
  let ool := RustExpr.unary .refMut (.var "ool")
  let hMut := RustExpr.unary .refMut (.var "handles")
  let hcMut := RustExpr.unary .refMut (.var "hcount")
  let writeH (h : RustExpr) (objType rights : Nat) : RustStmt :=
    if useDisp then
      tryStmt (callPath (codecEncPath "write_handle_disposition")
        [b, offExpr, hMut, hcMut, h, zxObjTypeExpr objType, zxRightsExpr rights])
    else
      tryStmt (callPath (codecEncPath "write_handle") [b, offExpr, hMut, hcMut, h])
  match ty with
  | .prim pr => [retErrIfNot (callPath (codecEncPath (primEncFnName pr)) [b, offExpr, valExpr]) "BUFFER_TOO_SMALL"]
  | .enumTy _ _ pr _ => [retErrIfNot (callPath (codecEncPath (primEncFnName pr)) [b, offExpr, .method valExpr "into_raw"]) "BUFFER_TOO_SMALL"]
  | .bitsTy _ _ pr strict mask =>
    strictBitsCheckStmts strict pr mask (.field valExpr "0") ++
    [retErrIfNot (callPath (codecEncPath (primEncFnName pr)) [b, offExpr, .field valExpr "0"]) "BUFFER_TOO_SMALL"]
  | .handle .generic true objType rights => [writeH valExpr objType rights]
  | .handle hk nullable objType rights => wrapNullableStmts nullable "h" valExpr (fun v => [writeH (hk.toNullableExpr v) objType rights])
  | .string maxLen nullable =>
    wrapNullableStmts nullable "sv" valExpr (fun v => [tryStmt (callPath (codecEncPath "write_str") [b, offExpr, ool, v, maxMsgBoundExpr maxLen])])
  | .bytes maxLen nullable =>
    wrapNullableStmts nullable "bv" valExpr (fun v => [tryStmt (callPath (codecEncPath "write_u8_vec") [b, offExpr, ool, v, maxMsgBoundExpr maxLen])])
  | _ => []

def emitEncodeFieldStmts (lib : IrLibrary) (wrappers : List String)
    (ty : SyncType) (bufVar : String) (offExpr valExpr : RustExpr)
    (_includeUnknown : Bool := false) (useDisp : Bool := false) : List RustStmt :=
  let b := .var bufVar
  let ool := RustExpr.unary .refMut (.var "ool")
  match ty with
  | .prim _ | .enumTy .. | .bitsTy .. | .handle .. | .string .. | .bytes .. =>
    emitEncodeLeafStmts ty bufVar offExpr valExpr useDisp
  | .boolVec maxLen nullable =>
    wrapNullableStmts nullable "vv" valExpr (fun v =>
      [tryStmt (callPath (codecEncPath "write_bool_vec") [b, offExpr, ool, v, maxMsgBoundExpr maxLen])])
  | .stringVec elemMax elemNullable maxLen nullable =>
    let fn_ := if elemNullable then "write_opt_str_vec" else "write_str_vec"
    wrapNullableStmts nullable "vv" valExpr (fun v =>
      [tryStmt (callPath (codecEncPath fn_) [b, offExpr, ool, v, maxMsgBoundExpr elemMax, maxMsgBoundExpr maxLen])])
  | .structVec declName _ elemSz _ maxLen nullable =>
    match lib.lookup declName with
    | some (.struct s) =>
      let memStmts := s.members.flatMap (fun m =>
        emitEncodeLeafStmts (classifyType lib wrappers m.type) bufVar
          (offPlusExpr (.var "eoff") m.fieldShape.offset) (.field (.var "elem") (fieldIdent m.name)) useDisp)
      wrapNullableStmts nullable "vv" valExpr (fun v =>
        [ letVar "elems_start" (.try_ (callPath (codecEncPath "alloc_vec_ool") [b, offExpr, ool, .method v "len", intLit elemSz, maxMsgBoundExpr maxLen])),
          retErrIfNot (callPath (codecEncPath "zero_range") [b, .var "elems_start", .binary .mul (.method v "len") (intLit elemSz)]) "BUFFER_TOO_SMALL",
          letVar "vi" (intLit 0) true (some RustTy.usize),
          .while_ (.binary .lt (.var "vi") (.method v "len"))
            (.mk ([ letVar "elem" (okOrStatus (.method v "get" [.var "vi"])),
                    letVar "eoff" (.binary .add (.var "elems_start") (.binary .mul (.var "vi") (intLit elemSz))) ] ++
                  memStmts ++ [.assign .addAssign (.var "vi") (intLit 1)]) none) ])
    | _ => []
  | .structTy declName _ _ _ false =>
    match lib.lookup declName with
    | some (.struct s) =>
      s.members.flatMap (fun m =>
        emitEncodeLeafStmts (classifyType lib wrappers m.type) bufVar
          (offPlusExpr offExpr m.fieldShape.offset) (.field valExpr (fieldIdent m.name)) useDisp)
    | _ => []
  | .tableTy _ _ _ false | .unionTy _ _ _ false =>
    [tryStmt (.method valExpr "encode_at" [b, offExpr, ool])]
  | .tableTy _ _ _ true | .unionTy _ _ _ true =>
    [tryStmt (.method valExpr "encode_at" [b, offExpr, ool, .unary .refMut (.var "handles"), .unary .refMut (.var "hcount")])]
  | _ => []

/-! ### Safe AST Flat Response Decoding (0 Reply Handles) -/

private def decodeOptVec (replyVar : String) (offE : RustExpr) (outVar : String) (innerTy : RustTy)
    (presentStmts : List RustStmt) (presentExpr : RustExpr) : List RustStmt :=
  [ letVar (outVar ++ "_present") (okOrStatus (callPath (codecViewPath "vec_presence_at") [.var replyVar, offE])),
    letVar outVar
      (.if_ (.var (outVar ++ "_present")) (.mk presentStmts (some (RustExpr.some_ presentExpr))) (some RustExpr.none_))
      false (some (RustTy.option innerTy)) ]

def emitDecodeFlatValueStmts (ty : SyncType) (replyVar : String) (off oolStart : Nat)
    (outVar : String) : List RustStmt :=
  let r := .var replyVar
  let offE := intLit off
  let oolE := intLit oolStart
  let oolVar := outVar ++ "_ool"
  match ty with
  | .prim pr => [letVar outVar (okOrStatus (callPath (codecViewPath (primViewFnName pr)) [r, offE]))]
  | .enumTy _ rs pr true =>
    [ letVar (outVar ++ "_raw") (okOrStatus (callPath (codecViewPath (primViewFnName pr)) [r, offE])),
      letVar outVar (okOrStatus (callPath (RustPath.plainAssoc rs ["from_raw"]) [.var (outVar ++ "_raw")])) ]
  | .enumTy _ rs pr false =>
    [ letVar (outVar ++ "_raw") (okOrStatus (callPath (codecViewPath (primViewFnName pr)) [r, offE])),
      letVar outVar (callPath (RustPath.plainAssoc rs ["from_raw_allow_unknown"]) [.var (outVar ++ "_raw")]) ]
  | .bitsTy _ rs pr _ _ =>
    [ letVar outVar (callLocal rs [okOrStatus (callPath (codecViewPath (primViewFnName pr)) [r, offE])]) ]
  | .string maxLen nullable =>
    let takeE := okOrStatus (callPath (codecViewPath "take_str_present") [r, offE, .unary .refMut (.var oolVar), maxMsgBoundExpr maxLen])
    letVar oolVar oolE true (some RustTy.usize) ::
      if nullable then decodeOptVec replyVar offE outVar (RustTy.strRef (some "a")) [] takeE
      else [letVar outVar takeE false (some (RustTy.strRef (some "a")))]
  | .bytes maxLen nullable =>
    let takeE := okOrStatus (callPath (codecViewPath "vec_bytes_present") [r, offE, .unary .refMut (.var oolVar), intLit 1, maxMsgBoundExpr maxLen])
    letVar oolVar oolE true (some RustTy.usize) ::
      if nullable then decodeOptVec replyVar offE outVar (RustTy.byteSlice (some "a") false) [] takeE
      else [letVar outVar takeE false (some (RustTy.byteSlice (some "a") false))]
  | .boolVec maxLen nullable =>
    let takeE := okOrStatus (callPath (codecViewPath "vec_bytes_present") [r, offE, .unary .refMut (.var oolVar), intLit 1, maxMsgBoundExpr maxLen])
    let wrapE (d : RustExpr) := callPath (vecViewsPath "BoolVec" ["from_wire"]) [d]
    letVar oolVar oolE true (some RustTy.usize) ::
      if nullable then
        decodeOptVec replyVar offE outVar (RustTy.named (vecViewsPath "BoolVec") [.lifetime "a"])
          [letVar "vdata" takeE] (wrapE (.var "vdata"))
      else [letVar (outVar ++ "_data") takeE, letVar outVar (wrapE (.var (outVar ++ "_data")))]
  | .stringVec _ elemNullable _ nullable =>
    let vn := if elemNullable then "OptStringVec" else "StringVec"
    let viewTy := RustTy.named (vecViewsPath vn) [.lifetime "a"]
    let mkView (cnt : String) := callPath (vecViewsPath vn ["from_wire"])
      [r, oolE, .binary .add oolE (.binary .mul (.var cnt) (intLit 16)), .var cnt]
    if nullable then
      decodeOptVec replyVar offE outVar viewTy
        [letVar "vcnt" (.cast (okOrStatus (callPath (codecViewPath "u64_at") [r, offE])) RustTy.usize)] (mkView "vcnt")
    else
      [ letVar (outVar ++ "_cnt") (.cast (okOrStatus (callPath (codecViewPath "u64_at") [r, offE])) RustTy.usize),
        letVar outVar (mkView (outVar ++ "_cnt")) ]
  | _ => [letVar outVar (.structLit (RustPath.plain "EncodedResponse") [("bytes", some r)] none)]

def emitDecodeFlatResp (plan : RespPlan) (replyVar : String) : List RustStmt × RustExpr :=
  let r := .var replyVar
  let decodeFieldOrStatus (name : String) (ty : SyncType) (off ool : Nat) (var : String) :=
    match ty with
    | .prim .int32 =>
      if name == "status" then
        [letVar var (callPath (zxPath "Status" ["ok"]) [okOrStatus (callPath (codecViewPath "i32_at") [r, intLit off])])]
      else emitDecodeFlatValueStmts ty replyVar off ool var
    | _ => emitDecodeFlatValueStmts ty replyVar off ool var
  match plan with
  | .empty => ([], RustExpr.ok RustExpr.unit)
  | .single fieldName ty inlineSz _ =>
    (decodeFieldOrStatus fieldName ty 16 (16 + al8 inlineSz) "decoded", RustExpr.ok (.var "decoded"))
  | .resultUnion _ okIsUnit okFieldName okTy okInline okOff okStructInline errTy errInline errInlineSz hasFw _ =>
    let okBlock : RustBlock :=
      if okIsUnit then .mk [] (some (RustExpr.ok (RustExpr.ok RustExpr.unit)))
      else
        let base := if okInline then 24 else 32
        let ool := if okInline then 32 else 32 + al8 okStructInline
        .mk (decodeFieldOrStatus okFieldName okTy (base + okOff) ool "ok_val") (some (RustExpr.ok (RustExpr.ok (.var "ok_val"))))
    let errBase := if errInline then 24 else 32
    let errOol := if errInline then 32 else 32 + al8 errInlineSz
    let errBlock : RustBlock :=
      match errTy with
      | .prim .int32 =>
        .mk [letVar "err_raw" (okOrStatus (callPath (codecViewPath "i32_at") [r, intLit errBase]))]
            (some (RustExpr.ok (RustExpr.err (callPath (zxPath "Status" ["err_from_raw"]) [.var "err_raw"]))))
      | _ => .mk (emitDecodeFlatValueStmts errTy replyVar errBase errOol "err_val") (some (RustExpr.ok (RustExpr.err (.var "err_val"))))
    let arms :=
      [ .mk (.lit (.int 1 none)) none (.block okBlock),
        .mk (.lit (.int 2 none)) none (.block errBlock) ] ++
      (if hasFw then [mkFrameworkErrArm r] else []) ++
      [ .mk .wild none (statusErr "INVALID_ARGS") ]
    ([letVar "union_ord" (okOrStatus (callPath (codecViewPath "u64_at") [r, intLit 16]))], RustExpr.match_ (.var "union_ord") arms)
  | .raw => ([], RustExpr.ok (.structLit (RustPath.plain "EncodedResponse") [("bytes", some r)] none))
  | .cursorStruct .. | .cursorFlexibleOk .. | .cursorResultUnion .. => ([], statusErr "INVALID_ARGS")

/-! ### Safe Schema-Order Reply Handle Tagging & `DecodeCursor` Extraction -/

private def tagOolAdvance (alSz : Nat) (varName : String) (inner : List RustStmt) : RustStmt :=
  let rLen := .method (.var "reply") "len"
  ifStmt (.binary .and (.binary .le (.var "tag_ool") rLen) (.binary .le (intLit alSz) (.binary .sub rLen (.var "tag_ool"))))
    ([letVar varName (.var "tag_ool"), .assign .assign (.var "tag_ool") (.binary .add (.var varName) (intLit alSz))] ++ inner)

private def irTypeNeedsTagWalk (lib : IrLibrary) (fuel : Nat) (ty : IrType) : Bool :=
  irTypeHasHandles lib fuel ty || irTypeHasOol lib fuel ty ||
  match ty with
  | .identifier name _ _ =>
    match lib.lookup name with
    | some (.table _) => true
    | some (.union u) => !u.strict
    | _ => false
  | _ => false

def emitTagHandleTypesStmts (lib : IrLibrary) : Nat → IrType → RustExpr → List RustStmt
  | 0, _, _ => []
  | fuel + 1, ty, offExpr =>
    if !irTypeNeedsTagWalk lib (fuel + 1) ty then []
    else
      let r := .var "reply"
      let tagH (objType : Nat) :=
        [exprStmt (callLocal "tag_handle_at" [r, offExpr, .var "hslice", .unary .refMut (.var "tag_hidx"), intLit objType (some "u32")])]
      let tagUnknownEnv (envOff : RustExpr) : RustExpr :=
        callLocal "tag_unknown_envelope"
          [r, envOff, .method (.var "hslice") "len", .unary .refMut (.var "tag_ool"), .unary .refMut (.var "tag_hidx")]
      let ifPresent (body : List RustStmt) :=
        [ifStmt (.binary .eq (callPath (codecViewPath "vec_presence_at") [r, offExpr]) (RustExpr.some_ (.lit (.bool true)))) body]
      match ty with
      | .handle _ objType _ _ _ => tagH objType
      | .endpoint .. => tagH 4
      | .string maxLen nullable _ =>
        let adv := [.let_ .wild none (callPath (codecViewPath "vec_bytes_present") [r, offExpr, .unary .refMut (.var "tag_ool"), intLit 1, maxMsgBoundExpr maxLen])]
        if nullable then ifPresent adv else adv
      | .vector elem _ nullable _ =>
        let slotSz := elem.shape.inlineSize
        let maxCnt := 0x7fff_fff8 / Nat.max 1 slotSz
        let elemBody := emitTagHandleTypesStmts lib fuel elem (.binary .add (.var "t_vs") (.binary .mul (.var "t_vi") (intLit slotSz)))
        let loopS := if elemBody.isEmpty then [] else
          [ letVar "t_vi" (intLit 0) true (some RustTy.usize),
            .while_ (.binary .lt (.var "t_vi") (.var "t_vcnt")) (.mk (elemBody ++ [.assign .addAssign (.var "t_vi") (intLit 1)]) none) ]
        let rLen := .method r "len"
        let inner :=
          [ ifLetSomeStmt "t_vcnt_u64" (callPath (codecViewPath "u64_at") [r, offExpr])
              [ letVar "t_vcnt" (.cast (.var "t_vcnt_u64") RustTy.usize),
                 ifStmt (.binary .and (.binary .le (.var "tag_ool") rLen) (.binary .le (.var "t_vcnt") (intLit maxCnt)))
                  [ letVar "t_vp" (.binary .bitAnd (.binary .add (.binary .mul (.var "t_vcnt") (intLit slotSz)) (intLit 7)) (.unary .not (intLit 7 (some "usize")))),
                    ifStmt (.binary .le (.var "t_vp") (.binary .sub rLen (.var "tag_ool")))
                      ([letVar "t_vs" (.var "tag_ool"), .assign .assign (.var "tag_ool") (.binary .add (.var "t_vs") (.var "t_vp"))] ++ loopS) ] ] ]
        if nullable then ifPresent inner else inner
      | .array elem count _ =>
        let esz := elem.shape.inlineSize
        let elemBody := emitTagHandleTypesStmts lib fuel elem (.binary .add offExpr (.binary .mul (.var "t_ai") (intLit esz)))
        if elemBody.isEmpty then [] else
          [ letVar "t_ai" (intLit 0) true (some RustTy.usize),
            .while_ (.binary .lt (.var "t_ai") (intLit count)) (.mk (elemBody ++ [.assign .addAssign (.var "t_ai") (intLit 1)]) none) ]
      | .identifier name nullable _ =>
        match lib.lookup name with
        | some (.protocol _) => tagH 4
        | some (.struct s) =>
          let memBody (bE : RustExpr) := s.members.flatMap (fun m => emitTagHandleTypesStmts lib fuel m.type (offPlusExpr bE m.fieldShape.offset))
          if nullable then
            [ifStmt (.binary .ne (callPath (codecViewPath "u64_at") [r, offExpr]) (RustExpr.some_ (intLit 0 (some "u64"))))
              [tagOolAdvance (al8 s.shape.inlineSize) "t_bo" (memBody (.var "t_bo"))]]
          else memBody offExpr
        | some (.union u) =>
          let arms := (u.members.mergeSort (·.ordinal < ·.ordinal)).map (fun m =>
            let sz := m.type.shape.inlineSize
            let body := if sz <= 4 then emitTagHandleTypesStmts lib fuel m.type (offPlusExpr offExpr 8)
              else [tagOolAdvance (al8 sz) "t_vo" (emitTagHandleTypesStmts lib fuel m.type (.var "t_vo"))]
            .mk (.lit (.int m.ordinal none)) none (.block (.mk body none)))
          let tailArms :=
            if u.strict then [.mk .wild none RustExpr.unit]
            else [.mk (.lit (.int 0 none)) none RustExpr.unit, .mk .wild none (tagUnknownEnv (offPlusExpr offExpr 8))]
          [ifLetSomeStmt "t_uord" (callPath (codecViewPath "u64_at") [r, offExpr]) [blockStmt (.match_ (.var "t_uord") (arms ++ tailArms))]]
        | some (.table tb) =>
          let arms := (tb.members.mergeSort (·.ordinal < ·.ordinal)).map (fun m =>
            let sz := m.type.shape.inlineSize
            let body := if sz <= 4 then emitTagHandleTypesStmts lib fuel m.type (.var "t_eo")
              else [tagOolAdvance (al8 sz) "t_vo" (emitTagHandleTypesStmts lib fuel m.type (.var "t_vo"))]
            .mk (.lit (.int m.ordinal none)) none (.block (.mk body none)))
          let wildArm := RustMatchArm.mk .wild none (if tb.strict then RustExpr.unit else tagUnknownEnv (.var "t_eo"))
          let rLen := .method r "len"
          [ ifLetSomeStmt "t_max_u64" (callPath (codecViewPath "u64_at") [r, offExpr])
              [ letVar "t_max_ord" (.cast (.var "t_max_u64") RustTy.usize),
                ifStmt (.binary .and (.binary .gt (.var "t_max_ord") (intLit 0))
                  (.binary .and (.binary .le (.var "t_max_ord") (intLit 0x1fff_ffff)) (.binary .le (.var "tag_ool") rLen)))
                  [ letVar "t_eb" (.binary .mul (.var "t_max_ord") (intLit 8)),
                    ifStmt (.binary .le (.var "t_eb") (.binary .sub rLen (.var "tag_ool")))
                      [ letVar "t_es" (.var "tag_ool"),
                        .assign .assign (.var "tag_ool") (.binary .add (.var "t_es") (.var "t_eb")),
                        letVar "t_ord" (intLit 1) true (some RustTy.usize),
                        .while_ (.binary .le (.var "t_ord") (.var "t_max_ord"))
                          (.mk [ letVar "t_eo" (.binary .add (.var "t_es") (.binary .mul (.binary .sub (.var "t_ord") (intLit 1)) (intLit 8))),
                                 ifStmt (.binary .ne (callPath (codecViewPath "u64_at") [r, .var "t_eo"]) (RustExpr.some_ (intLit 0 (some "u64"))))
                                   [blockStmt (.match_ (.var "t_ord") (arms ++ [wildArm]))],
                                 .assign .addAssign (.var "t_ord") (intLit 1) ] none) ] ] ] ]
        | _ => []
      | _ => []

def emitDecodeCursorValStmts (lib : IrLibrary) (wrappers : List String) :
    Nat → SyncType → String → RustExpr → String → List RustStmt
  | 0, _, _, _, outVar => [letVar outVar (statusErr "INVALID_ARGS")]
  | fuel + 1, ty, curVar, offExpr, outVar =>
    let cur := .var curVar
    let encFallback :=
      [ letVar outVar (.structLit (RustPath.plain "EncodedResponse") [("bytes", some (.method cur "msg"))] none) ]
    match ty with
    | .prim pr => [letVar outVar (readPrimResultFromCursor curVar pr offExpr)]
    | .enumTy _ rs pr true =>
      [ letVar (outVar ++ "_raw") (readPrimResultFromCursor curVar pr offExpr),
        letVar outVar (okOrStatus (callPath (RustPath.plainAssoc rs ["from_raw"]) [.var (outVar ++ "_raw")])) ]
    | .enumTy _ rs pr false =>
      [ letVar (outVar ++ "_raw") (readPrimResultFromCursor curVar pr offExpr),
        letVar outVar (callPath (RustPath.plainAssoc rs ["from_raw_allow_unknown"]) [.var (outVar ++ "_raw")]) ]
    | .bitsTy _ rs pr _ _ => [letVar outVar (callLocal rs [readPrimResultFromCursor curVar pr offExpr])]
    | .handle .generic false objType rights =>
      [ letVar (outVar ++ "_nh") (okOrStatus (.method cur "take_handle_present_checked" [zxObjTypeExpr objType, zxRightsExpr rights])),
        letVar outVar (.match_ (callPath (zxPath "Handle" ["try_from"]) [.var (outVar ++ "_nh")])
          [ .mk (.tupleStruct (RustPath.plain "Ok") [.ident "h" false]) none (.var "h"),
            .mk (.tupleStruct (RustPath.plain "Err") [.wild]) none (.return_ (some (statusErr "INVALID_ARGS"))) ]) ]
    | .handle .generic true objType rights =>
      [ letVar outVar (.method (okOrStatus (.method cur "take_handle_checked" [offExpr, zxObjTypeExpr objType, zxRightsExpr rights]))
          "unwrap_or" [callPath (zxPath "NullableHandle" ["invalid"])]) ]
    | .handle hk false objType rights =>
      [ letVar outVar (hk.fromNullableTypedExpr (okOrStatus (.method cur "take_handle_present_checked" [zxObjTypeExpr objType, zxRightsExpr rights])))
          false (some (hk.rustTy false)) ]
    | .handle hk true objType rights =>
      [ letVar outVar (matchSomeExpr (okOrStatus (.method cur "take_handle_checked" [offExpr, zxObjTypeExpr objType, zxRightsExpr rights]))
          "h" (hk.fromNullableTypedExpr (.var "h"))) false (some (hk.rustTy true)) ]
    | .string maxLen false => [letVar outVar (okOrStatus (.method cur "take_str_present" [offExpr, maxMsgBoundExpr maxLen]))]
    | .string maxLen true => [letVar outVar (okOrStatus (.method cur "take_str" [offExpr, maxMsgBoundExpr maxLen]))]
    | .bytes maxLen false => [letVar outVar (okOrStatus (.method cur "take_bytes_present" [offExpr, maxMsgBoundExpr maxLen]))]
    | .bytes maxLen true => [letVar outVar (okOrStatus (.method cur "take_bytes" [offExpr, maxMsgBoundExpr maxLen]))]
    | .structTy declName rsName _ borrows nullable =>
      match lib.lookup declName with
      | some (.struct s) =>
        let mkFields (baseE : RustExpr) :=
          (s.members.flatMap (fun m =>
            emitDecodeCursorValStmts lib wrappers fuel (classifyType lib wrappers m.type true) curVar
              (offPlusExpr baseE m.fieldShape.offset) (outVar ++ "_" ++ fieldIdent m.name)),
           s.members.map (fun m => let fn_ := fieldIdent m.name; (fn_, some (.var (outVar ++ "_" ++ fn_)))))
        if !nullable then
          let (ms, inits) := mkFields offExpr
          ms ++ [letVar outVar (.structLit (RustPath.plain rsName) inits none)]
        else
          let alSz := al8 s.shape.inlineSize
          let boVar := outVar ++ "_bo"
          let (ms, inits) := mkFields (.var boVar)
          let claimStmts : List RustStmt :=
            [letVar boVar (.try_ (.method cur "advance_ool" [intLit alSz]))]
          let sTy := RustTy.named (RustPath.plain rsName) (if borrows then [.lifetime "a"] else [])
          [ letVar (outVar ++ "_tag") (okOrStatus (.method cur "u64_at" [offExpr])),
            letVar outVar
              (.if_ (.binary .eq (.var (outVar ++ "_tag")) (intLit 0 (some "u64")))
                (.mk [] (some RustExpr.none_))
                (some (.block (.mk (claimStmts ++ ms)
                  (some (RustExpr.some_ (.structLit (RustPath.plain rsName) inits none)))))))
              false (some (RustTy.option sTy)) ]
      | _ => encFallback
    | _ => encFallback

private def emitDecodeCursorFieldStmts (lib : IrLibrary) (wrappers : List String)
    (f : RespField) (curVar : String) (baseOff : RustExpr) : List RustStmt :=
  let offE := offPlusExpr baseOff f.offset
  match f.ty with
  | .prim .int32 =>
    if f.fidlName == "status" then [letVar f.var (callPath (zxPath "Status" ["ok"]) [readPrimResultFromCursor curVar .int32 offE])]
    else emitDecodeCursorValStmts lib wrappers syncFuel f.ty curVar offE f.var
  | _ => emitDecodeCursorValStmts lib wrappers syncFuel f.ty curVar offE f.var

private def tupleVarsExpr : List RespField → RustExpr
  | [] => RustExpr.unit | [f] => .var f.var | fs => .tuple (fs.map (fun f => .var f.var))

def emitCursorRespCallAndDecode (lib : IrLibrary) (wrappers : List String)
    (ordPath : RustPath) (flexible : Bool) (reqSliceExpr : RustExpr)
    (maxReqHandles : Nat) (hsliceExpr : RustExpr) (respPlan : RespPlan) : List RustStmt × RustExpr :=
  let maxRH := respPlan.maxRespHandles
  let needsBuf := respPlan.needsRespBuf
  let needsH := respPlan.needsRespHandles
  let (inlineSz, payloadIrTy) := match respPlan with
    | .cursorStruct _ isz _ _ _ irTy => (isz, irTy)
    | .cursorFlexibleOk _ _ _ _ _ _ irTy
    | .cursorResultUnion _ _ _ _ _ _ _ _ _ _ _ irTy => (16, irTy)
    | _ => (0, .primitive "uint8" default)
  let oolStart := 16 + al8 inlineSz
  let hinfosSetup := if needsH then
    [retErrIf (.binary .lt (.method (.var "resp_handles") "len") (intLit maxRH)) "BUFFER_TOO_SMALL"]
    else [invalidHandleInfosDecl "hinfos_storage" maxRH]
  let hinfosMut := if needsH then .var "resp_handles" else .unary .refMut (.var "hinfos_storage")
  let hinfosBase := if needsH then "resp_handles" else "hinfos_storage"
  let callFn := if maxReqHandles > 0 then "call_two_way_raw_handles" else "call_two_way_resp_handles"
  let respBufSetup : List RustStmt :=
    if needsBuf then [] else alignedBufStmts "resp_storage" "resp_buf" respPlan.stackRespBytes
  let mkCall :=
    .try_ (callLocal callFn ([selfChanRef, .pathOf ordPath, .lit (.bool flexible), reqSliceExpr] ++
      (if maxReqHandles > 0 then [hsliceExpr] else []) ++ [.var "resp_buf", .unary .refMut (.var "rd_handles")]))
  let replyBind :=
    if respPlan.borrows then
      [ letVar "resp_ro" (.var "resp_buf") false (some (RustTy.byteSlice (some "a") false)),
        letVar "reply" (slicePrefix "resp_ro" "actual_bytes" false) ]
    else
      [ letVar "reply" (slicePrefix "resp_buf" "actual_bytes" false) ]
  let callAndReply : List RustStmt :=
    respBufSetup ++
    [ .let_ (.tuple [.ident "actual_bytes" false, .ident "actual_handles" false]) none
        (.block (.mk
          [ invalidHandlesDecl "rd_handles" maxRH,
            letVar "res" mkCall,
            tryStmt (callLocal "pack_reply_handle_infos" [.unary .refMut (.var "rd_handles"), .field (.var "res") "1", hinfosMut]) ]
          (some (.var "res")))) ] ++
    replyBind
  -- Bound AST recursion at `lowerFuel = 64` (>= 2 * `maxOolDepth = 32` for inline+OOL wrappers).
  let tagStmts := emitTagHandleTypesStmts lib 64 payloadIrTy (intLit 16)
  let usesTagOol := stmtsUsesVar "tag_ool" tagStmts
  let tagOolDecl := if usesTagOol then [letVar "tag_ool" (intLit oolStart) true (some RustTy.usize)] else []
  let tagOolDiscard := if usesTagOol then [.let_ .wild none (.var "tag_ool")] else []
  let tagHidxDecl := if stmtsUsesVar "tag_hidx" tagStmts then [letVar "tag_hidx" (intLit 0) true (some RustTy.usize)] else []
  let hsliceE := RustExpr.var "hslice"
  let tagAndVal :=
    [ letVar "hslice" (slicePrefix hinfosBase "actual_handles" true) ] ++
    tagOolDecl ++ tagHidxDecl ++ tagStmts ++ tagOolDiscard ++
    [ blockStmt (.ifLet (.tupleStruct (RustPath.plain "Err") [.ident "err" false])
        (callLocal "validate_reply_handles" [.var "reply", .pathOf ordPath, hsliceE])
        (closeHandlesBlock hsliceE (.var "err")) none) ]
  let mkCur (ool : Nat) (isMut : Bool) :=
    letVar "cur" (.try_ (callPath (RustPath.plainAssoc "SyncRespCursorGuard" ["new"]) [.var "reply", hsliceE, intLit ool])) isMut
  let opaqueHandleRejectStmts : List RustStmt :=
    [ .comment "opaque handle-bearing response rejected: handles cannot be attenuated without typed decoding",
      exprStmt (callPath (fidlServerPath "close_handle_infos") [hsliceE]) ]
  let allDecodable (fs : List RespField) : Bool :=
    fs.all (fun f => f.ty.allCursorDecodable lib wrappers syncFuel)
  match respPlan with
  | .cursorStruct fs .. =>
    if !allDecodable fs then
      (hinfosSetup ++ callAndReply ++ tagAndVal ++ opaqueHandleRejectStmts,
       statusErr "NOT_SUPPORTED")
    else
      let curMut := fs.any (fun f => SyncType.mutatesDecodeCursor lib wrappers syncFuel f.ty)
      (hinfosSetup ++ callAndReply ++ tagAndVal ++ [mkCur oolStart curMut] ++
        fs.flatMap (fun f => emitDecodeCursorFieldStmts lib wrappers f "cur" (intLit 16)),
       RustExpr.ok (tupleVarsExpr fs))
  | .cursorFlexibleOk okFs okInl okStructInl .. =>
    let okBlock : RustBlock :=
      if okFs.isEmpty then
        .mk [exprStmt (callPath (fidlServerPath "close_handle_infos") [hsliceE])]
          (some (RustExpr.ok RustExpr.unit))
      else if !allDecodable okFs then
        .mk opaqueHandleRejectStmts (some (statusErr "NOT_SUPPORTED"))
      else
        let okCurMut := okFs.any (fun f => SyncType.mutatesDecodeCursor lib wrappers syncFuel f.ty)
        .mk ([mkCur (if okInl then 32 else 32 + al8 okStructInl) okCurMut] ++
          okFs.flatMap (fun f => emitDecodeCursorFieldStmts lib wrappers f "cur" (intLit (if okInl then 24 else 32))))
          (some (RustExpr.ok (tupleVarsExpr okFs)))
    let arms :=
      [ .mk (.lit (.int 1 none)) none (.block okBlock),
        mkFrameworkErrArm (.var "reply") (some hsliceE),
        .mk .wild none (.block (closeHandlesBlock hsliceE (statusExpr "INVALID_ARGS"))) ]
    (hinfosSetup ++ callAndReply ++ tagAndVal ++
      [letVar "union_ord" (okOrCloseHandles (callPath (codecViewPath "u64_at") [.var "reply", intLit 16]) hsliceE)],
     RustExpr.match_ (.var "union_ord") arms)
  | .cursorResultUnion _ okFs okInl okStructInl errTy errInl errInlineSz hasFw .. =>
    let okBlock : RustBlock :=
      if okFs.isEmpty then
        .mk [exprStmt (callPath (fidlServerPath "close_handle_infos") [hsliceE])]
          (some (RustExpr.ok (RustExpr.ok RustExpr.unit)))
      else if !allDecodable okFs then
        .mk opaqueHandleRejectStmts (some (statusErr "NOT_SUPPORTED"))
      else
        let okCurMut := okFs.any (fun f => SyncType.mutatesDecodeCursor lib wrappers syncFuel f.ty)
        .mk ([mkCur (if okInl then 32 else 32 + al8 okStructInl) okCurMut] ++
          okFs.flatMap (fun f => emitDecodeCursorFieldStmts lib wrappers f "cur" (intLit (if okInl then 24 else 32))))
          (some (RustExpr.ok (RustExpr.ok (tupleVarsExpr okFs))))
    let errBase := if errInl then 24 else 32
    let errOol := if errInl then 32 else 32 + al8 errInlineSz
    let errBlock : RustBlock := match errTy with
      | .prim .int32 =>
        .mk [ letVar "err_raw" (okOrCloseHandles (callPath (codecViewPath "i32_at") [.var "reply", intLit errBase]) hsliceE),
              exprStmt (callPath (fidlServerPath "close_handle_infos") [hsliceE]) ]
            (some (RustExpr.ok (RustExpr.err (callPath (zxPath "Status" ["err_from_raw"]) [.var "err_raw"]))))
      | _ =>
        if !errTy.allCursorDecodable lib wrappers syncFuel then
          .mk opaqueHandleRejectStmts (some (statusErr "NOT_SUPPORTED"))
        else
          let errCurMut := SyncType.mutatesDecodeCursor lib wrappers syncFuel errTy
          .mk ([mkCur errOol errCurMut] ++
               emitDecodeCursorValStmts lib wrappers syncFuel errTy "cur" (intLit errBase) "err_val")
              (some (RustExpr.ok (RustExpr.err (.var "err_val"))))
    let arms :=
      [ .mk (.lit (.int 1 none)) none (.block okBlock),
        .mk (.lit (.int 2 none)) none (.block errBlock) ] ++
      (if hasFw then [mkFrameworkErrArm (.var "reply") (some hsliceE)] else []) ++
      [ .mk .wild none (.block (closeHandlesBlock hsliceE (statusExpr "INVALID_ARGS"))) ]
    (hinfosSetup ++ callAndReply ++ tagAndVal ++
      [letVar "union_ord" (okOrCloseHandles (callPath (codecViewPath "u64_at") [.var "reply", intLit 16]) hsliceE)],
     RustExpr.match_ (.var "union_ord") arms)
  | _ => ([], statusErr "INVALID_ARGS")

/-! ### Per-Protocol Marker, Result Aliases, Proxy Methods & Proxy Struct -/

def emitProtocolMarkerItems (cfg : SyncClientConfig) (p : IrProtocol) : List RustItem :=
  let pn := typeIdent p.name
  let markerName := s!"{pn}Marker"
  let proxyName := s!"{pn}SynchronousProxy"
  let wireName? := (discoverableWireName? cfg.discoverables p.name).orElse (fun _ => p.discoverableName)
  let debugName := wireName?.getD (p.name.replace "/" ".")
  let markerStruct :=
    if !cfg.emitMarkers then []
    else [mkProtocolMarkerStruct markerName s!"Protocol marker for `{p.name}`."]
  let protoImpl := mkProtocolMarkerImpl markerName (RustTy.named (RustPath.plain proxyName)) debugName
  let discItems := match wireName? with
    | none => []
    | some wireName =>
      let constName := s!"{toScreamingSnakeCase (Names.shortName p.name)}_PROTOCOL_NAME"
      (if cfg.emitProtocolNameConsts then [mkProtocolNameConst constName p.name wireName] else []) ++
      [mkDiscoverableMarkerImpl markerName constName]
  markerStruct ++ [protoImpl] ++ discItems

/-- Method names in `p` for which `SyncClient` emits a typed `pub type <Proto><Method>Result` alias. -/
def resultAliasMethodNames (lib : IrLibrary) (wrappers : List String) (p : IrProtocol) : List String :=
  p.methods.filterMap (fun m =>
    if !m.hasRequest || !m.hasResponse then none
    else match planResponse lib wrappers p m with
      | .resultUnion .. => some m.name
      | .cursorResultUnion _ okFs _ _ errTy .. =>
        if cursorResultUsesAlias okFs errTy then some m.name else none
      | _ => none)

def emitResultAliasItems (lib : IrLibrary) (wrappers : List String) (p : IrProtocol) : List RustItem :=
  p.methods.filterMap (fun m =>
    if !m.hasRequest || !m.hasResponse then none
    else match planResponse lib wrappers p m with
      | .resultUnion aliasName okIsUnit okFieldName okTy _ _ _ errTy .. =>
        some (.typeAlias
          { doc := [s!"Application result type for `{p.name}.{m.name}`."], vis := .pub, name := aliasName
            generics := if (!okIsUnit && okTy.respBorrows) || errTy.respBorrows then [.lifetime "a"] else []
            ty := RustTy.result (if okIsUnit then RustTy.unit else okTy.respTy okFieldName) errTy.errTy })
      | .cursorResultUnion aliasName okFs _ _ errTy .. =>
        if cursorResultUsesAlias okFs errTy then
          some (.typeAlias
            { doc := [s!"Application result type for `{p.name}.{m.name}`."], vis := .pub, name := aliasName
              generics := if okFs.any (·.ty.respBorrows) || errTy.respBorrows then [.lifetime "a"] else []
              ty := RustTy.result (cursorFieldsRustTy okFs) errTy.errTy })
        else none
      | _ => none)

private def emitTwoWayCallAndDecode (lib : IrLibrary) (wrappers : List String)
    (ordPath : RustPath) (flexible : Bool) (reqSliceExpr : RustExpr)
    (maxReqH : Nat) (hsliceExpr : RustExpr) (respPlan : RespPlan) : List RustStmt × RustExpr :=
  match respPlan with
  | .cursorStruct .. | .cursorFlexibleOk .. | .cursorResultUnion .. =>
    emitCursorRespCallAndDecode lib wrappers ordPath flexible reqSliceExpr maxReqH hsliceExpr respPlan
  | _ =>
    let respSetup := if respPlan.needsRespBuf then [] else alignedBufStmts "resp_storage" "resp_buf" respPlan.stackRespBytes
    let callExpr :=
      if maxReqH > 0 then
        .try_ (callLocal "call_two_way_handles" [selfChanRef, .pathOf ordPath, .lit (.bool flexible), reqSliceExpr, hsliceExpr, .var "resp_buf"])
      else
        .try_ (callLocal "call_two_way" [selfChanRef, .pathOf ordPath, .lit (.bool flexible), reqSliceExpr, .var "resp_buf"])
    let replyBind := match respPlan with
      | .empty => [.let_ .wild none callExpr]
      | _ =>
        let sliceSrc := if respPlan.borrows then "resp_ro" else "resp_buf"
        let downgrade := if respPlan.borrows then [letVar "resp_ro" (.var "resp_buf") false (some (RustTy.byteSlice (some "a") false))] else []
        [letVar "actual_bytes" callExpr] ++ downgrade ++ [letVar "reply" (slicePrefix sliceSrc "actual_bytes" false)]
    let (decS, tailE) := emitDecodeFlatResp respPlan "reply"
    (respSetup ++ replyBind ++ decS, tailE)

/-- Build the `impl <P>SynchronousProxy` method(s) for protocol method `m`. -/
def emitProxyMethodFns (cfg : SyncClientConfig) (lib : IrLibrary) (wrappers : List String)
    (p : IrProtocol) (m : IrMethod) : List RustFn :=
  if !m.hasRequest then [] else
  let fnName := clientMethodIdent m.name
  let ordPath := RustPath.ext [cfg.validatorCrate] (ordinalConstName p.name m.name)
  let flexible := !m.strict
  let reqPlan := planRequest lib wrappers m
  let sp := Names.shortName p.name
  let (generics, respParams, respFwdArgs, retTy, verb, finish) :=
    if !m.hasResponse then
      ( ([] : List RustGenericParam), ([] : List RustParam), ([] : List RustExpr),
        unitResultTy, "Send one-way",
        fun (reqE : RustExpr) (_ : Nat) (hE : RustExpr) =>
          (([] : List RustStmt), callLocal cfg.sendOnewayFnName [selfChanRef, .pathOf ordPath, .lit (.bool flexible), reqE, hE]) )
    else
      let rp := planResponse lib wrappers p m
      let gs : List RustGenericParam := if rp.borrows || rp.borrowsHandles then [.lifetime "a"] else []
      let rBuf := if rp.needsRespBuf then [{ name := "resp_buf", ty := RustTy.byteSlice (if rp.borrows then some "a" else none) true }] else []
      let rH := if rp.needsRespHandles then [{ name := "resp_handles", ty := .ref (if rp.borrows || rp.borrowsHandles then some "a" else none) true (.slice handleInfoTy) }] else []
      let fwd := (if rp.needsRespBuf then [.var "resp_buf"] else []) ++ (if rp.needsRespHandles then [.var "resp_handles"] else [])
      ( gs, rBuf ++ rH, fwd, RustTy.result rp.okRustTy statusTy, "Call two-way",
        fun (reqE : RustExpr) (maxH : Nat) (hE : RustExpr) =>
          emitTwoWayCallAndDecode lib wrappers ordPath flexible reqE maxH hE rp )
  let mkFn (docLine name : String) (params : List RustParam) (stmts : List RustStmt) (tail : RustExpr) : RustFn :=
    { doc := [docLine], attrs := [RustAttr.inlineNever], vis := .pub, name := name, generics := generics
      selfParam := .ref none, params := params, retTy := some retTy, body := .mk stmts (some tail) }
  match reqPlan with
  | .empty =>
    let (finS, finE) := finish (.var "req_slice") 0 emptyMutSlice
    [ mkFn s!"{verb} `{sp}.{m.name}` (empty payload)." fnName respParams
        (alignedBufStmts "req_storage" "req_slice" 16 ++ finS) finE ]
  | .typed inlineSz maxH maxW hasOol fields =>
    let useDisp := !m.hasResponse
    let inlBytes := al8 inlineSz
    let params := fields.map (fun f => { name := f.param, ty := f.ty.paramTy : RustParam })
    let paramsMut := fields.map (fun f =>
      let isMut := match f.ty with | .tableTy _ _ _ true => true | _ => false
      { name := f.param, mutable := isMut, ty := f.ty.paramTy : RustParam })
    let paramVars := fields.map (fun f => RustExpr.var f.param)
    let needsH := maxH > 0 || (useDisp && fields.any (·.ty.hasHandles))
    let hDecl :=
      if !needsH then []
      else if useDisp then [invalidHandleDispsDecl "handles" maxH, letVar "hcount" (intLit 0) true (some RustTy.usize)]
      else [invalidHandlesDecl "handles" maxH, letVar "hcount" (intLit 0) true (some RustTy.usize)]
    let hSliceDecl := if maxH > 0 then [letVar "hslice" (slicePrefix "handles" "hcount" true "OUT_OF_RANGE")] else []
    let hSliceE := if maxH > 0 then .var "hslice" else emptyMutSlice
    let oolDecl := if hasOol then [letVar "ool" (intLit (16 + inlBytes)) true (some RustTy.usize)] else []
    let encFor (b : String) := fields.flatMap (fun f =>
      emitEncodeFieldStmts lib wrappers f.ty b (intLit (16 + f.offset)) (.var f.param) cfg.includeUnknownUnionArm useDisp)
    let (finS, finE) := finish (.var "req_slice") maxH hSliceE
    if !hasOol && maxW <= maxStackReqBytes then
      [ mkFn s!"{verb} `{sp}.{m.name}`." fnName (paramsMut ++ respParams)
          (alignedBufStmts "req_storage" "req_slice" (16 + inlBytes) ++
           hDecl ++ encFor "req_slice" ++ hSliceDecl ++ finS) finE ]
    else
      let intoName := if maxW <= maxStackReqBytes then s!"{fnName}_into" else fnName
      let lenE := if hasOol then .var "ool" else intLit (16 + inlBytes)
      let intoFn := mkFn s!"{verb} `{sp}.{m.name}` encoding into 8-byte-aligned `req_buf`." intoName
        (paramsMut ++ [{ name := "req_buf", ty := mutByteSliceTy }] ++ respParams)
        ([ alignCheckStmt (.var "req_buf"),
           retErrIf (.binary .lt (.method (.var "req_buf") "len") (intLit (16 + inlBytes))) "BUFFER_TOO_SMALL",
           retErrIfNot (callPath (codecEncPath "zero_range") [.var "req_buf", intLit 16, intLit inlBytes]) "BUFFER_TOO_SMALL" ] ++
         oolDecl ++ hDecl ++ encFor "req_buf" ++ hSliceDecl ++
         [ letVar "req_slice" (okOrStatus (.method (.var "req_buf") "get_mut" [.range none (some lenE) false]) "BUFFER_TOO_SMALL") ] ++
         finS) finE
      if maxW <= maxStackReqBytes then
        [ intoFn,
          mkFn s!"{verb} `{sp}.{m.name}` using a small stack request buffer." fnName (params ++ respParams)
            [alignedBufDecl "req_storage" (al8 maxW)]
            (.method (.var "self") intoName (paramVars ++ [.method (.var "req_storage") "as_zeroed_mut"] ++ respFwdArgs)) ]
      else [intoFn]
  | .raw maxH =>
    let rawHTy := if !m.hasResponse then handleDispTy "_" else nullableHandleTy
    let hParam := if maxH > 0 then [{ name := "handles", ty := .ref none true (.slice rawHTy) }] else []
    let (finS, finE) := finish (.var "req_buf") maxH (if maxH > 0 then .var "handles" else emptyMutSlice)
    [ mkFn s!"{verb} `{sp}.{m.name}` with a pre-encoded request payload." s!"{fnName}_encoded"
        ([{ name := "req_buf", ty := mutByteSliceTy }] ++ hParam ++ respParams) finS finE ]

def emitProtocolProxyItems (cfg : SyncClientConfig) (lib : IrLibrary) (wrappers : List String)
    (p : IrProtocol) : List RustItem :=
  let proxyName := s!"{typeIdent p.name}SynchronousProxy"
  let proxyTy := RustTy.named (RustPath.plain proxyName)
  let mkWrap (vis : RustVis) (doc : List String) (name : String) (sp : RustSelfParam)
      (ps : List RustParam) (rt : RustTy) (bodyE : RustExpr) : RustImplItem :=
    .fn_ { doc := doc, attrs := [RustAttr.inlineAlways], vis := vis, name := name, selfParam := sp
           params := ps, retTy := some rt, body := .mk [] (some bodyE) }
  let selfLit := RustExpr.structLit (RustPath.plain "Self") [("channel", none)] none
  [ .struct_ { doc :=
                 [ s!"Synchronous `#![no_std]` FIDL client proxy for protocol `{p.name}`.",
                   "",
                   "Note: two-way calls currently use `vx_zx::Channel::call` (`zx_channel_call`),",
                   "so reply handle `ObjectType` is not checked: the expected `ObjectType` is",
                   "stamped before validation until `vx_zx` wraps `zx_channel_call_etc` (reply",
                   "handle rights are still enforced via `zx_handle_replace`). Use the async",
                   "proxy or server bindings when kernel-reported `ObjectType` verification is required." ],
               attrs := [RustAttr.outer "curry::stable(handle_leaf)", RustAttr.repr ["transparent"]], vis := .pub, name := proxyName,
               kind := .named [{ vis := .priv, name := "channel", ty := channelTy }] },
    .impl_
      { traitPath := some (endpointsPath "SynchronousProxy", []), selfTy := proxyTy
        items :=
          [ mkWrap .priv [] "from_channel" .none [{ name := "channel", ty := channelTy }] RustTy.selfTy selfLit,
            mkWrap .priv [] "into_channel" (.value false) [] channelTy (.field (.var "self") "channel"),
            mkWrap .priv [] "as_channel" (.ref none) [] (.ref none false channelTy) selfChanRef ] },
    .impl_
      { selfTy := proxyTy
        items :=
          [ mkWrap .pub ["Wrap an open Zircon [`Channel`]."] "new" .none [{ name := "channel", ty := channelTy }] RustTy.selfTy selfLit,
            mkWrap .pub ["Consume the proxy and return its underlying [`Channel`]."] "into_channel" (.value false) [] channelTy (.field (.var "self") "channel"),
            mkWrap .pub ["Return a reference to the underlying [`Channel`]."] "channel" (.ref none) [] (.ref none false channelTy) selfChanRef ] ++
          (p.methods.flatMap (emitProxyMethodFns cfg lib wrappers p)).map RustImplItem.fn_ } ]

def emitEncodedResponseItem : RustItem :=
  mkEncodedResponseItem ["Complete validated transactional response bytes (8-byte aligned)."]

/-! ### Top-Level Facet Entry Points (`List RustItem`, `RustModule`, `String`) -/

def emitSyncClientItems (cfg : SyncClientConfig) (lib : IrLibrary) : List RustItem :=
  let wrappers := payloadWrapperNames lib
  (if cfg.emitEncodedResponse then [emitEncodedResponseItem] else []) ++
  emitTransportHelperItems cfg lib ++
  lib.protocols.flatMap (fun p =>
    emitProtocolMarkerItems cfg p ++ emitResultAliasItems lib wrappers p ++ emitProtocolProxyItems cfg lib wrappers p)

def emitSyncClientModule (cfg : SyncClientConfig) (lib : IrLibrary) : RustModule :=
  let ordNames := dedupStrings (lib.protocols.flatMap (fun p =>
    p.methods.filterMap (fun m => if m.hasRequest then some (ordinalConstName p.name m.name) else none)))
  let ordReexport : List RustUse :=
    if !cfg.emitOrdinalReexports || ordNames.isEmpty then []
    else [{ doc := ["Method ordinals (re-exported from the verified validator crate)."],
            vis := .pub, modulePath := [cfg.validatorCrate], items := ordNames.map (fun n => { name := n }) }]
  { doc := [ s!"Typed synchronous `#![no_std]` FIDL v2 client proxies for library `{lib.name}`.", "",
             "GENERATED by `//tools/fidl/fidlgen_curry` (`SyncClient` AST facet). DO NOT EDIT." ]
    innerAttrs := standaloneInnerAttrs true
    explicitUses :=
      [ { vis := .pub, modulePath := ["vx_fidl"], items := [{ name := "AlignedBuf" }] },
        { vis := .pub, modulePath := ["vx_zx"], items := [{ name := "Status" }] },
        { doc := ["The verified validator crate these client proxies sit on."],
          vis := .pub, modulePath := [], items := [{ name := cfg.validatorCrate, alias := some "wire" }] } ] ++ ordReexport
    items := emitSyncClientItems cfg lib }

def renderSyncClientModule (cfg : SyncClientConfig) (lib : IrLibrary) (width : Nat := 100) : String :=
  renderModule (emitSyncClientModule cfg lib) width

/-! ### Structural Invariant Theorems (Pure Kernel) -/

theorem emitSyncClientModule_has_noStd (cfg : SyncClientConfig) (lib : IrLibrary) :
    RustAttr.noStd ∈ (emitSyncClientModule cfg lib).innerAttrs := by
  simp [emitSyncClientModule, standaloneInnerAttrs]

theorem emitSyncClientModule_forbids_unsafe (cfg : SyncClientConfig) (lib : IrLibrary) :
    RustAttr.innerAttr "forbid(unsafe_code)" ∈ (emitSyncClientModule cfg lib).innerAttrs := by
  simp [emitSyncClientModule, standaloneInnerAttrs]

theorem emitProxyMethodFns_event_empty (cfg : SyncClientConfig) (lib : IrLibrary)
    (wrappers : List String) (p : IrProtocol) (m : IrMethod) (h : m.hasRequest = false) :
    emitProxyMethodFns cfg lib wrappers p m = [] := by
  simp [emitProxyMethodFns, h]

theorem emitEncodedResponseItem_no_unsafe :
    itemHasUnsafe emitEncodedResponseItem = false := by
  rfl

theorem emitProtocolMarkerItems_no_unsafe (cfg : SyncClientConfig) (p : IrProtocol) :
    itemsHasUnsafe (emitProtocolMarkerItems cfg p) = false := by
  unfold emitProtocolMarkerItems
  dsimp only
  cases cfg.emitMarkers <;> cases cfg.emitProtocolNameConsts <;>
  cases ((discoverableWireName? cfg.discoverables p.name).orElse (fun _ => p.discoverableName)) <;>
  rfl

theorem emitSyncClientItems_empty_no_protocols (cfg : SyncClientConfig) :
    (emitSyncClientItems { cfg with emitEncodedResponse := false }
      { name := "empty", protocols := [], structs := [], tables := [], unions := [], enums := [], bits := [] }) = [] := by
  simp [emitSyncClientItems, emitTransportHelperItems, computeTransportNeeds]

end FidlgenCurry.Codegen.Rust.Facets.SyncClient
