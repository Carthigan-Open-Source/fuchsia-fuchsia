/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.SdkPaths
import tools.fidl.fidlgen_curry.codegen.rust.Builders
import tools.fidl.fidlgen_curry.codegen.rust.IrAnalysis

/-!
# Rust Server Facet Type Classification, Planning & Budget Analysis (`Plan`)

Architecture-neutral planning layer for `FidlgenCurry.Codegen.Rust.Facets.Server`,
built over shared `IrAnalysis` (`FidlPrimType`, `RustHandleKind`, `irTypeBorrowsWith`,
`irTypeHasOol`, `irTypeHasHandles`, `payloadWrapperNames`, `maxMsgBytesOfShape`, `al8`):
* `ServerConfig`: explicit `TargetAbi` + cross-facet composition flags.
* `ServerType`, `classifyServerType`: total, fuel-bounded FIDL IR classification.
* `sanitizeOpaqueOol`: sound OOL guard ensuring no opaque-OOL field (`.raw _ true _` or an
  array thereof) is ever followed by an OOL-consuming typed field.
* `planRequestMethod`, `planRequestChunks`, `planSendPayload`, `protocolBufBounds`,
  `SendPlan.fitsStack`: budget-parameterized chunking and stack-buffer sizing.
-/

open Sdk.Vx.Tcb.Fidl.Schema
open FidlgenCurry.Ir hiding shortName
open FidlgenCurry.Arch
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.SdkPaths
open FidlgenCurry.Codegen.Rust.Builders
open FidlgenCurry.Codegen.Rust.IrAnalysis

namespace FidlgenCurry.Codegen.Rust.Facets.Server

abbrev codecFuel : Nat := irAnalysisFuel

/-! ## 1. Configuration -/

/-- Emission options for the Rust server bindings facet.
    Callers pass `targetAbi` explicitly so no target-specific defaults are baked in. -/
structure ServerConfig where
  /-- Wire validator crate name (e.g. `"echo_fidl"`). Empty when validator items live in the same crate. -/
  validatorCrate : String := ""
  /-- Explicit target ABI governing stack-send thresholds and decoder chunking budgets. -/
  targetAbi : TargetAbi
  /-- Discoverable wire name overrides `(qualifiedProtocolName, wireName)`. -/
  discoverables : List (String × String) := []
  /-- Emit `<PROTO>_PROTOCOL_NAME` and `struct <Proto>Marker` (false when shared with client facet). -/
  emitSharedMarker : Bool := true
  /-- Emit `ClientEnd<M>` / `ServerEnd<M>` for local protocol endpoints. -/
  useTypedEndpoints : Bool := false
  /-- `(protocolName, methodName)` pairs whose `<Proto><Method>Result` alias was already emitted. -/
  skipResultAliases : List (String × String) := []
  /-- Emit crate-root attributes (`#![no_std]`, `#![forbid(unsafe_code)]`, `#![allow(...)]`). -/
  standaloneModule : Bool := true
  /-- Target pretty-printer line width in columns. -/
  lineWidth : Nat := 100
  deriving BEq, Repr

/-! ## 2. Recursive Server Type Classification -/

/-- Classified server-side FIDL type governing request decoding and responder/event encoding. -/
inductive ServerType where
  | prim (p : FidlPrimType)
  | enumTy (rsName : String) (p : FidlPrimType) (strict : Bool)
  | bitsTy (rsName : String) (p : FidlPrimType) (strict : Bool) (mask : Nat)
  | handle (kind : RustHandleKind) (nullable : Bool) (objType : Nat := 0) (rights : Nat := 0x80000000)
  | string (maxLen : Option Nat) (nullable : Bool)
  | bytes (maxLen : Option Nat) (nullable : Bool)
  | boolVec (maxLen : Option Nat) (nullable : Bool)
  | scalarVec (elemTy : RustTy) (elemSize : Nat) (maxLen : Option Nat) (nullable : Bool)
      (strictBits? : Option (FidlPrimType × Nat) := none)
  | stringVec (elemMax : Option Nat) (elemNullable : Bool) (maxLen : Option Nat) (nullable : Bool)
  | handleVec (kind : RustHandleKind) (elemNullable : Bool)
      (objType : Nat := 0) (rights : Nat := 0x80000000)
      (maxLen : Option Nat) (nullable : Bool) (arrayLen? : Option Nat := none)
  | compoundVec (rsName : String) (elemBorrows elemHasHandles elemNullable : Bool)
      (maxLen : Option Nat) (nullable : Bool)
      (elemOpaqueOol : Bool := false) (elemRawHandles : Bool := false)
      (elemEncodable : Bool := true)
  | byteArray (len : Nat) (borrowed : Bool)
  | array (elem : ServerType) (elemInlineSz : Nat) (count : Nat)
  | structTy (rsName : String) (inlineSize : Nat) (borrows hasOol hasHandles : Bool)
      (opaqueOol : Bool := false) (rawHandles : Bool := false) (isEncodable : Bool := true)
  | boxTy (rsName : String) (inlineSize : Nat) (borrows hasHandles : Bool)
      (opaqueOol : Bool := false) (rawHandles : Bool := false) (isEncodable : Bool := true)
  | tableTy (rsName : String) (borrows hasHandles : Bool)
  | unionTy (rsName : String) (strict nullable borrows hasHandles : Bool)
  | raw (inlineSize : Nat) (hasOol hasHandles : Bool)
  deriving BEq, Repr

namespace ServerType

def isOpaqueOol : ServerType → Bool
  | .raw _ true _ => true
  | .array e _ _ => e.isOpaqueOol
  | .structTy _ _ _ _ _ opOol _ _ | .boxTy _ _ _ _ opOol _ _
  | .compoundVec _ _ _ _ _ _ opOol _ _ => opOol
  | _ => false

def isRawWithHandles : ServerType → Bool
  | .raw _ _ true => true
  | .array e _ _ => e.isRawWithHandles
  | .structTy _ _ _ _ _ _ rawH _ | .boxTy _ _ _ _ _ rawH _
  | .compoundVec _ _ _ _ _ _ _ rawH _ => rawH
  | _ => false

def encodable : ServerType → Bool
  | .raw _ _ _ => false
  | .array e _ _ => e.encodable
  | .structTy _ _ _ _ _ _ _ enc | .boxTy _ _ _ _ _ _ enc
  | .compoundVec _ _ _ _ _ _ _ _ enc => enc
  | _ => true

end ServerType

/-- Classify an `IrType` into a `ServerType` using precomputed `cyclicDecls`. -/
def classifyServerTypeWith (lib : IrLibrary) (cyclicDecls wrappers : List String) (useTyped : Bool) :
    Nat → IrType → ServerType
  | 0, t => .raw t.shape.inlineSize (t.shape.maxOutOfLine > 0) (t.shape.maxHandles > 0)
  | fuel + 1, t =>
    match t with
    | .primitive s _ => .prim (primOfSubtype s)
    | .internal s _ => if s == "framework_error" then .prim .int32 else .raw t.shape.inlineSize false false
    | .string maxLen nullable _ => .string maxLen nullable
    | .handle sub obj rights nullable _ => .handle (RustHandleKind.classify sub obj) nullable obj rights
    | .endpoint role proto nullable _ =>
      .handle (RustHandleKind.classifyEndpoint lib useTyped role proto) nullable zxEndpointObjType zxEndpointRights
    | .array elem count sh =>
      match elem with
      | .primitive "uint8" _ => .byteArray count (count > 32)
      | _ =>
        if count <= 16 then
          match classifyServerTypeWith lib cyclicDecls wrappers useTyped fuel elem with
          | .raw _ _ _ => .raw sh.inlineSize (sh.maxOutOfLine > 0) (sh.maxHandles > 0 || irTypeHasHandles lib fuel elem)
          | ect => .array ect elem.shape.inlineSize count
        else .raw sh.inlineSize (sh.maxOutOfLine > 0) (sh.maxHandles > 0 || irTypeHasHandles lib fuel elem)
    | .vector elem maxLen nullable sh =>
      let borrows (mty : IrType) := irTypeBorrowsWith lib cyclicDecls wrappers fuel mty
      let hasH (mty : IrType) := irTypeHasHandles lib fuel mty
      match elem with
      | .primitive "uint8" _ => .bytes maxLen nullable
      | .primitive "bool" _ => .boolVec maxLen nullable
      | .primitive s _ =>
        let pk := primOfSubtype s
        .scalarVec (primToRustTy pk) pk.inlineSize maxLen nullable
      | .string em en _ => .stringVec em en maxLen nullable
      | .handle sub obj rights en _ =>
        .handleVec (RustHandleKind.classify sub obj) en obj rights maxLen nullable
      | .endpoint role proto en _ =>
        .handleVec (RustHandleKind.classifyEndpoint lib useTyped role proto) en
          zxEndpointObjType zxEndpointRights maxLen nullable
      | .array inner count _ =>
        match classifyHandleArrayElem? lib useTyped (.array inner count elem.shape) with
        | some (hk, en, obj, rights, n) => .handleVec hk en obj rights maxLen nullable (some n)
        | none => .raw sh.inlineSize true (sh.maxHandles > 0 || hasH elem)
      | .identifier n en _ =>
        match lookupFullDecl lib n with
        | some (.enum e) =>
          if en || e.members.isEmpty then .raw sh.inlineSize true (sh.maxHandles > 0)
          else .scalarVec (RustTy.named (RustPath.plain (typeIdent n)))
            (primOfSubtype e.subtype).inlineSize maxLen nullable
        | some (.bits b) =>
          if en then .raw sh.inlineSize true (sh.maxHandles > 0)
          else
            let pk := primOfSubtype b.subtype
            .scalarVec (RustTy.named (RustPath.plain (typeIdent n)))
              pk.inlineSize maxLen nullable (if b.strict then some (pk, b.mask) else none)
        | some (.protocol _) =>
          .handleVec (RustHandleKind.classifyEndpoint lib useTyped "client" n) en
            zxEndpointObjType zxEndpointRights maxLen nullable
        | some (.struct s) =>
          if isEmittableStruct cyclicDecls wrappers s then
            let mcts := s.members.map (fun m =>
              classifyServerTypeWith lib cyclicDecls wrappers useTyped fuel m.type)
            .compoundVec (typeIdent n) (s.members.any (fun m => borrows m.type))
              (s.resource || s.shape.maxHandles > 0 || s.members.any (fun m => hasH m.type))
              en maxLen nullable
              (mcts.any (·.isOpaqueOol)) (mcts.any (·.isRawWithHandles)) (mcts.all (·.encodable))
          else .raw sh.inlineSize true (sh.maxHandles > 0)
        | some (.table tb) =>
          if !en && isEmittableTable cyclicDecls tb then
            .compoundVec (typeIdent n) (tb.members.any (fun m => borrows m.type))
              (tb.resource || tb.shape.maxHandles > 0 || tb.members.any (fun m => hasH m.type))
              false maxLen nullable
          else .raw sh.inlineSize true (sh.maxHandles > 0)
        | some (.union u) =>
          if isEmittableUnion cyclicDecls u then
            .compoundVec (typeIdent n) (u.members.any (fun m => borrows m.type))
              (u.resource || u.shape.maxHandles > 0 || u.members.any (fun m => hasH m.type))
              en maxLen nullable
          else .raw sh.inlineSize true (sh.maxHandles > 0)
        | _ => .raw sh.inlineSize true (sh.maxHandles > 0 || hasH elem)
      | _ => .raw sh.inlineSize true (sh.maxHandles > 0 || hasH elem)
    | .identifier n nullable sh =>
      let borrows (mty : IrType) := irTypeBorrowsWith lib cyclicDecls wrappers fuel mty
      let hasH (mty : IrType) := irTypeHasHandles lib fuel mty
      match lookupFullDecl lib n with
      | some (.enum en) =>
        if nullable || en.members.isEmpty then .raw sh.inlineSize false false
        else .enumTy (typeIdent n) (primOfSubtype en.subtype) en.strict
      | some (.bits b) =>
        if nullable then .raw sh.inlineSize false false
        else .bitsTy (typeIdent n) (primOfSubtype b.subtype) b.strict b.mask
      | some (.protocol _) =>
        .handle (RustHandleKind.classifyEndpoint lib useTyped "client" n) nullable zxEndpointObjType zxEndpointRights
      | some (.struct s) =>
        if isEmittableStruct cyclicDecls wrappers s then
          let mcts := s.members.map (fun m =>
            classifyServerTypeWith lib cyclicDecls wrappers useTyped fuel m.type)
          let b := s.members.any (fun m => borrows m.type)
          let ool := s.shape.maxOutOfLine > 0 || s.members.any (fun m => irTypeHasOol lib fuel m.type)
          let h := s.resource || s.shape.maxHandles > 0 || s.members.any (fun m => hasH m.type)
          let opOol := mcts.any (·.isOpaqueOol)
          let rawH := mcts.any (·.isRawWithHandles)
          let enc := mcts.all (·.encodable)
          if nullable then .boxTy (typeIdent n) s.shape.inlineSize b h opOol rawH enc
          else .structTy (typeIdent n) s.shape.inlineSize b ool h opOol rawH enc
        else .raw sh.inlineSize (nullable || sh.maxOutOfLine > 0) (sh.maxHandles > 0)
      | some (.table tb) =>
        if !nullable && isEmittableTable cyclicDecls tb then
          .tableTy (typeIdent n) (tb.members.any (fun m => borrows m.type))
            (tb.resource || tb.shape.maxHandles > 0 || tb.members.any (fun m => hasH m.type))
        else .raw sh.inlineSize true (sh.maxHandles > 0)
      | some (.union u) =>
        if isEmittableUnion cyclicDecls u then
          .unionTy (typeIdent n) u.strict nullable
            (u.members.any (fun m => borrows m.type))
            (u.resource || u.shape.maxHandles > 0 || u.members.any (fun m => hasH m.type))
        else .raw sh.inlineSize true (sh.maxHandles > 0)
      | none => .raw sh.inlineSize (nullable || sh.maxOutOfLine > 0) (sh.maxHandles > 0)

/-- Classify an `IrType` into a `ServerType` (total, bounded by explicit `fuel`). -/
def classifyServerType (lib : IrLibrary) (wrappers : List String) (useTyped : Bool) :
    Nat → IrType → ServerType :=
  classifyServerTypeWith lib (computeCyclicDecls lib) wrappers useTyped

namespace ServerType

def borrows : ServerType → Bool
  | .prim _ | .enumTy _ _ _ | .bitsTy _ _ _ _ | .handle _ _ _ _ => false
  | .byteArray _ b => b
  | .array e _ _ => e.borrows
  | .structTy _ _ b _ _ _ _ _ | .boxTy _ _ b _ _ _ _ | .tableTy _ b _ | .unionTy _ _ _ b _ => b
  | _ => true

def hasHandles : ServerType → Bool
  | .handle _ _ _ _ | .handleVec _ _ _ _ _ _ _ => true
  | .compoundVec _ _ h _ _ _ _ _ _ => h
  | .array e _ _ => e.hasHandles
  | .structTy _ _ _ _ h _ _ _ | .boxTy _ _ _ h _ _ _ | .tableTy _ _ h | .unionTy _ _ _ _ h
  | .raw _ _ h => h
  | _ => false

def hasOol : ServerType → Bool
  | .prim _ | .enumTy _ _ _ | .bitsTy _ _ _ _ | .handle _ _ _ _ | .byteArray _ _ => false
  | .array e _ _ => e.hasOol
  | .structTy _ _ _ ool _ _ _ _ => ool
  | .raw _ ool _ => ool
  | _ => true

def consumesOol : ServerType → Bool
  | .raw _ _ _ => false
  | t => t.hasOol

def needsCursor : ServerType → Bool
  | .prim _ | .enumTy _ _ _ | .bitsTy _ _ _ _ | .byteArray _ _ => false
  | .array e _ _ => e.needsCursor
  | _ => true

def hasCompoundDecodeFrame : ServerType → Bool
  | .structTy _ _ _ _ _ _ _ _ | .boxTy _ _ _ _ _ _ _ | .tableTy _ _ _ | .unionTy _ _ _ _ _
  | .handleVec _ _ _ _ _ _ _ | .compoundVec _ _ _ _ _ _ _ _ _ => true
  | .array e _ _ => e.hasCompoundDecodeFrame
  | _ => false

def inlineSize : ServerType → Nat
  | .prim p | .enumTy _ p _ | .bitsTy _ p _ _ => p.inlineSize
  | .handle _ _ _ _ => 4
  | .string _ _ | .bytes _ _ | .boolVec _ _ | .scalarVec _ _ _ _ _
  | .stringVec _ _ _ _ | .handleVec _ _ _ _ _ _ _ | .compoundVec _ _ _ _ _ _ _ _ _ => 16
  | .byteArray n _ => n
  | .array _ esz n => esz * n
  | .structTy _ sz _ _ _ _ _ _ => sz
  | .boxTy _ _ _ _ _ _ _ => 8
  | .tableTy _ _ _ | .unionTy _ _ _ _ _ => 16
  | .raw sz _ _ => sz

def estDecodeInsts : ServerType → Nat
  | .prim _ | .enumTy _ _ _ | .bitsTy _ _ _ _ => 6
  | .handle _ _ _ _ | .byteArray _ _ | .string _ _ | .bytes _ _ => 12
  | .boolVec _ _ | .structTy _ _ _ _ _ _ _ _ => 16
  | .tableTy _ _ _ | .unionTy _ _ _ _ _ => 20
  | .boxTy _ _ _ _ _ _ _ | .handleVec _ _ _ _ _ _ _ | .compoundVec _ _ _ _ _ _ _ _ _ => 24
  | .scalarVec _ _ _ _ _ => 26
  | .stringVec _ _ _ _ => 30
  | .array e _ n => n * e.estDecodeInsts
  | .raw _ _ _ => 8

private def namedLt (name : String) (b : Bool) (lt : Option String) : RustTy :=
  RustTy.named (RustPath.plain name) (if b then [.lifetime (lt.getD "_")] else [])

def fieldTy (lt : Option String := some "a") : ServerType → RustTy
  | .prim p => primToRustTy p
  | .enumTy rs _ _ | .bitsTy rs _ _ _ => RustTy.named (RustPath.plain rs)
  | .handle hk nullable _ _ => hk.rustTy nullable
  | .string _ nullable => wrapOptTy nullable (RustTy.strRef lt)
  | .bytes _ nullable => wrapOptTy nullable (RustTy.byteSlice lt false)
  | .boolVec _ nullable => wrapOptTy nullable (RustTy.named (vecViewsPath "BoolVec") [.lifetime (lt.getD "_")])
  | .scalarVec elemTy _ _ nullable _ =>
    wrapOptTy nullable (RustTy.named (vecViewsPath "ScalarVec") [.lifetime (lt.getD "_"), .ty elemTy])
  | .stringVec _ elemNull _ nullable =>
    let vn := if elemNull then "OptStringVec" else "StringVec"
    wrapOptTy nullable (RustTy.named (vecViewsPath vn) [.lifetime (lt.getD "_")])
  | .handleVec hk elemNull _ _ _ nullable arrLen? =>
    let vn := match arrLen? with | some n => hk.arrayVecTypeName elemNull n | none => hk.vecTypeName elemNull
    wrapOptTy nullable (RustTy.named (RustPath.plain vn) [.lifetime (lt.getD "_")])
  | .compoundVec rs _ _ elemNull _ nullable _ _ _ =>
    wrapOptTy nullable (RustTy.named (RustPath.plain (compoundVecTypeName rs elemNull)) [.lifetime (lt.getD "_")])
  | .byteArray n true => .ref lt false (.array RustTy.u8 (toString n))
  | .byteArray n false => .array RustTy.u8 (toString n)
  | .array e _ n => .array (e.fieldTy lt) (toString n)
  | .structTy rs _ b _ _ _ _ _ | .tableTy rs b _ => namedLt rs b lt
  | .boxTy rs _ b _ _ _ _ => RustTy.option (namedLt rs b lt)
  | .unionTy rs _ nullable b _ => wrapOptTy nullable (namedLt rs b lt)
  | .raw _ _ _ => encodedViewTy (lt.getD "_")

def paramTy (lt : Option String := none) : ServerType → RustTy
  | .prim p => primToRustTy p
  | .enumTy rs _ _ | .bitsTy rs _ _ _ => RustTy.named (RustPath.plain rs)
  | .handle hk nullable _ _ => hk.rustTy nullable
  | .string _ nullable => wrapOptTy nullable (RustTy.strRef lt)
  | .bytes _ nullable => wrapOptTy nullable (RustTy.byteSlice lt false)
  | .boolVec _ nullable => wrapOptTy nullable (.ref lt false (.slice RustTy.bool))
  | .scalarVec elemTy _ _ nullable _ => wrapOptTy nullable (.ref lt false (.slice elemTy))
  | .stringVec _ elemNull _ nullable =>
    wrapOptTy nullable (.ref lt false (.slice (wrapOptTy elemNull (RustTy.strRef lt))))
  | .handleVec hk elemNull _ _ _ nullable arrLen? =>
    let elemTy := match arrLen? with
      | some n => .array (hk.rustTy elemNull) (toString n)
      | none => hk.rustTy elemNull
    wrapOptTy nullable (.ref lt true (.slice (RustTy.option elemTy)))
  | .compoundVec rs b h elemNull _ nullable _ _ _ =>
    let elemTy := wrapOptTy elemNull (namedLt rs b lt)
    let sliceTy := if h then .ref lt true (.slice (RustTy.option elemTy)) else .ref lt false (.slice elemTy)
    wrapOptTy nullable sliceTy
  | .byteArray n true => .ref lt false (.array RustTy.u8 (toString n))
  | .byteArray n false => .array RustTy.u8 (toString n)
  | .array e _ n =>
    let inner := .array (e.paramTy lt) (toString n)
    if e.hasHandles then inner else .ref lt false inner
  | .structTy rs _ b _ h _ _ _ | .tableTy rs b h =>
    let base := namedLt rs b lt
    if h then base else .ref lt false base
  | .boxTy rs _ b h _ _ _ =>
    let base := namedLt rs b lt
    RustTy.option (if h then base else .ref lt false base)
  | .unionTy rs _ nullable b h =>
    let base := namedLt rs b lt
    wrapOptTy nullable (if h then base else .ref lt false base)
  | .raw _ _ _ => RustTy.byteSlice lt false

def paramBorrows : ServerType → Bool
  | .prim _ | .enumTy _ _ _ | .bitsTy _ _ _ _ | .handle _ _ _ _ | .byteArray _ false => false
  | .structTy _ _ b _ true _ _ _ | .boxTy _ _ b true _ _ _ | .tableTy _ b true | .unionTy _ _ _ b true => b
  | .array e _ _ => if e.hasHandles then e.paramBorrows else true
  | _ => true

def needsSharedParamLifetime : ServerType → Bool
  | .compoundVec _ true true _ _ _ _ _ _ => true
  | .array e _ _ => e.needsSharedParamLifetime
  | _ => false

def resultArmTy (isStatusArm : Bool) (lt : Option String := none) : ServerType → RustTy
  | .prim .int32 => if isStatusArm then statusTy else RustTy.i32
  | t => t.paramTy lt

end ServerType

/-! ## 3. Request & Send Planning (Parameterized by `TargetAbi.codegenBudget`) -/

structure ReqFieldPlan where
  fidlName : String
  fieldName : String
  varName : String
  offset : Nat
  ty : ServerType
  deriving BEq, Repr

structure ReqMethodPlan where
  method : IrMethod
  fields : List ReqFieldPlan
  inlineSize : Nat
  estInsts : Nat
  deriving Repr

structure SendFieldPlan where
  fidlName : String
  paramName : String
  offset : Nat
  ty : ServerType
  deriving BEq, Repr

inductive SendPlan where
  | empty (inlineSize : Nat)
  | structPayload (inlineSize maxHandles maxWireBytes : Nat) (fields : List SendFieldPlan)
  | valuePayload (inlineSize maxHandles maxWireBytes : Nat) (paramName : String) (ty : ServerType)
  | resultUnion
      (aliasName : String)
      (maxHandles maxWireBytes : Nat)
      (okFields : List SendFieldPlan)
      (okIsSingleValue : Bool)
      (okInlineSize : Nat)
      (okHasHandles : Bool)
      (errTy : ServerType)
  | flexOkUnion
      (maxHandles maxWireBytes : Nat)
      (okFields : List SendFieldPlan)
      (okIsSingleValue : Bool)
      (okInlineSize : Nat)
      (okHasHandles : Bool)
  | raw (maxHandles : Nat)
  deriving BEq, Repr

def sanitizeOpaqueOolAux (demoteOol : Bool) : List ReqFieldPlan → List ReqFieldPlan
  | [] => []
  | f :: rest =>
    if demoteOol then
      let f' :=
        if f.ty.consumesOol then { f with ty := .raw f.ty.inlineSize true f.ty.hasHandles }
        else f
      f' :: sanitizeOpaqueOolAux true rest
    else if f.ty.isOpaqueOol && (f.ty.consumesOol || rest.any (·.ty.consumesOol)) then
      let f' :=
        if f.ty.consumesOol then { f with ty := .raw f.ty.inlineSize true f.ty.hasHandles }
        else f
      f' :: sanitizeOpaqueOolAux true rest
    else
      f :: sanitizeOpaqueOolAux false rest

def sanitizeOpaqueOol (fs : List ReqFieldPlan) : List ReqFieldPlan :=
  sanitizeOpaqueOolAux false fs

def noOolAfterOpaqueOol : List ReqFieldPlan → Bool
  | [] => true
  | f :: rest =>
    (!f.ty.isOpaqueOol || !rest.any (·.ty.consumesOol)) && noOolAfterOpaqueOol rest

def planRequestMethod (lib : IrLibrary) (wrappers : List String) (useTyped : Bool)
    (m : IrMethod) : ReqMethodPlan :=
  let cls := classifyServerType lib wrappers useTyped codecFuel
  let singleField (ty : IrType) : List ReqFieldPlan × Nat :=
    ([{ fidlName := "payload", fieldName := "payload", varName := "f_payload", offset := 16,
        ty := cls ty }], ty.shape.inlineSize)
  let (rawFields, inlSz) : List ReqFieldPlan × Nat :=
    match m.requestPayload with
    | none => ([], 0)
    | some (.identifier n false sh) =>
      match lookupFullDecl lib n with
      | some (.struct s) =>
        (s.members.map (fun mem =>
          { fidlName := mem.name, fieldName := serverFieldIdent mem.name,
            varName := "f_" ++ toSnakeCase mem.name, offset := 16 + mem.fieldShape.offset,
            ty := cls mem.type }),
         s.shape.inlineSize)
      | _ => singleField (.identifier n false sh)
    | some ty => singleField ty
  let fields := sanitizeOpaqueOol rawFields
  let armBase := if fields.any (·.ty.needsCursor) then 20 else 6
  { method := m, fields := fields, inlineSize := inlSz,
    estInsts := fields.foldl (fun acc f => acc + f.ty.estDecodeInsts) armBase }

/-- Fixed prologue, epilogue, and `None` return overhead (words) per decoder/chunk function. -/
def decoderPrologueInsts : Nat := 14

/-- Greedily pack request arms into chunks respecting `(maxInsts, maxFields)`. -/
def packRequestChunks (maxInsts maxFields : Nat)
    (cur : List ReqMethodPlan) (curInsts curFields : Nat) :
    List ReqMethodPlan → List (List ReqMethodPlan)
  | [] => if cur.isEmpty then [] else [cur]
  | m :: rest =>
    if cur.isEmpty then
      packRequestChunks maxInsts maxFields [m] m.estInsts m.fields.length rest
    else
      let nextInsts := curInsts + m.estInsts
      let nextFields := curFields + m.fields.length
      if nextInsts ≤ maxInsts && nextFields ≤ maxFields then
        packRequestChunks maxInsts maxFields (cur ++ [m]) nextInsts nextFields rest
      else
        cur :: packRequestChunks maxInsts maxFields [m] m.estInsts m.fields.length rest

/-- Partition request arms into helper chunks parameterized by `abi.codegenBudget`. -/
def planRequestChunks (abi : TargetAbi) (plans : List ReqMethodPlan) : List (List ReqMethodPlan) :=
  let totalInsts := plans.foldl (fun acc p => acc + p.estInsts) decoderPrologueInsts
  let totalFields := plans.foldl (fun acc p => acc + p.fields.length) 0
  if plans.length ≤ 1 ||
     (!abi.exceedsLocalBudget totalInsts && totalFields ≤ abi.codegenBudget.maxInlineFieldsPerFn) then
    []
  else
    let chunkBodyBudget := abi.codegenBudget.maxLocalInsts - decoderPrologueInsts
    packRequestChunks chunkBodyBudget abi.codegenBudget.maxInlineFieldsPerFn [] 0 0 plans

def planSendPayload (lib : IrLibrary) (wrappers : List String) (useTyped : Bool)
    (protoName methodName : String) (payload : Option IrType) : SendPlan :=
  let cls := classifyServerType lib wrappers useTyped codecFuel
  let planSingleValue (ty : IrType) (inlSz : Nat) : SendPlan :=
    let maxH := Nat.min 64 ty.shape.maxHandles
    let ct := cls ty
    if ct.encodable then .valuePayload inlSz maxH (maxMsgBytesOfShape ty.shape) "payload" ct
    else .raw maxH
  match payload with
  | none => .empty 0
  | some (.identifier n false sh) =>
    let maxH := Nat.min 64 sh.maxHandles
    let maxW := maxMsgBytesOfShape sh
    match lookupFullDecl lib n with
    | some (.struct s) =>
      if s.members.isEmpty then .empty s.shape.inlineSize
      else
        let fields := s.members.map (fun m =>
          { fidlName := m.name, paramName := paramIdent m.name, offset := m.fieldShape.offset,
            ty := cls m.type })
        if fields.all (·.ty.encodable) then .structPayload s.shape.inlineSize maxH maxW fields
        else .raw maxH
    | some (.union u) =>
      if !u.isResult then planSingleValue (.identifier n false sh) 16
      else
        let planOkFields (okMem : IrUnionMember)
            (k : List SendFieldPlan → Bool → Nat → Bool → SendPlan) : SendPlan :=
          let mkSingleOk : SendPlan :=
            let okCt := cls okMem.type
            if okCt.encodable then
              let f : SendFieldPlan := { fidlName := "payload", paramName := "payload", offset := 0, ty := okCt }
              k [f] true okCt.inlineSize okCt.hasHandles
            else .raw maxH
          match okMem.type with
          | .identifier okName false okSh =>
            match lookupFullDecl lib okName with
            | some (.struct okS) =>
              let okFs := okS.members.map (fun om =>
                { fidlName := om.name, paramName := paramIdent om.name, offset := om.fieldShape.offset,
                  ty := cls om.type })
              if okFs.all (·.ty.encodable) then
                let okHasH := okS.resource || okS.shape.maxHandles > 0 || okFs.any (·.ty.hasHandles)
                k okFs false okSh.inlineSize okHasH
              else .raw maxH
            | _ => mkSingleOk
          | _ => mkSingleOk
        match u.members.find? (·.ordinal == 1), u.members.find? (·.ordinal == 2) with
        | some okMem, some errMem =>
          let errCt := cls errMem.type
          if !errCt.encodable then .raw maxH
          else
            let aliasName := typeIdent protoName ++ variantIdent methodName ++ "Result"
            planOkFields okMem (fun okFs okIsSingle okInlSz okHasH =>
              .resultUnion aliasName maxH maxW okFs okIsSingle okInlSz okHasH errCt)
        | some okMem, none =>
          if (u.members.find? (·.ordinal == 3)).isSome &&
             u.members.all (fun m => m.ordinal == 1 || m.ordinal == 3) then
            planOkFields okMem (fun okFs okIsSingle okInlSz okHasH =>
              .flexOkUnion maxH maxW okFs okIsSingle okInlSz okHasH)
          else .raw maxH
        | _, _ => .raw maxH
    | some (.table _) => planSingleValue (.identifier n false sh) 16
    | _ => .raw maxH
  | some ty => planSingleValue ty ty.shape.inlineSize

def protocolBufBounds (p : IrProtocol) : Nat × Nat :=
  let reqs := p.methods.filter (·.hasRequest)
  let maxBytes := reqs.foldl (fun acc m =>
    Nat.max acc (match m.requestPayload with | none => 16 | some ty => maxMsgBytesOfShape ty.shape)) 16
  let maxHandles := reqs.foldl (fun acc m =>
    Nat.max acc (match m.requestPayload with | none => 0 | some ty => Nat.min 64 ty.shape.maxHandles)) 0
  (al8 maxBytes, maxHandles)

/-- Whether a `SendPlan` fits in a stack-allocated `AlignedBuf` under `abi.codegenBudget`. -/
def SendPlan.fitsStack (abi : TargetAbi) : SendPlan → Bool
  | .empty inlineSz => abi.fitsStackSend (16 + al8 inlineSz)
  | .structPayload _ maxH maxW fields =>
    let spill := if fields.length > 4 then (fields.length - 4) * (4 * abi.ptrBytes) else 0
    abi.fitsStackSend (maxW + maxH * abi.ptrBytes + spill)
  | .valuePayload _ maxH maxW _ _ => abi.fitsStackSend (maxW + maxH * abi.ptrBytes)
  | .resultUnion _ maxH maxW okFs _ _ _ _ =>
    let spill := if okFs.length > 3 then (okFs.length - 3) * (4 * abi.ptrBytes) else 0
    abi.fitsStackSend (maxW + maxH * abi.ptrBytes + spill)
  | .flexOkUnion maxH maxW okFs _ _ _ =>
    let spill := if okFs.length > 4 then (okFs.length - 4) * (4 * abi.ptrBytes) else 0
    abi.fitsStackSend (maxW + maxH * abi.ptrBytes + spill)
  | .raw _ => false

/-! ## 4. Pure-Kernel Planning & Safety Invariants -/

theorem planRequestChunks_empty (abi : TargetAbi) :
    planRequestChunks abi [] = [] := by
  simp [planRequestChunks]

theorem planRequestChunks_single_flat (abi : TargetAbi) (m : ReqMethodPlan) :
    planRequestChunks abi [m] = [] := by
  simp [planRequestChunks]

theorem packRequestChunks_flatten (maxInsts maxFields : Nat)
    (cur : List ReqMethodPlan) (ci cf : Nat) (rest : List ReqMethodPlan) :
    (packRequestChunks maxInsts maxFields cur ci cf rest).flatten = cur ++ rest := by
  induction rest generalizing cur ci cf with
  | nil => cases cur <;> simp [packRequestChunks]
  | cons m ms ih =>
    unfold packRequestChunks
    cases cur with
    | nil => simp [ih]
    | cons x xs =>
      simp only [List.isEmpty_cons, Bool.false_eq_true, ↓reduceIte]
      split
      · simp [ih, List.append_assoc]
      · simp [ih]

theorem planRequestChunks_flatten_eq (abi : TargetAbi) (plans : List ReqMethodPlan)
    (h : planRequestChunks abi plans ≠ []) :
    (planRequestChunks abi plans).flatten = plans := by
  dsimp only [planRequestChunks] at h ⊢
  split
  · next hc => simp [hc] at h
  · simpa using packRequestChunks_flatten
      (abi.codegenBudget.maxLocalInsts - decoderPrologueInsts) abi.codegenBudget.maxInlineFieldsPerFn [] 0 0 plans

theorem packRequestChunks_nonempty (maxInsts maxFields : Nat)
    (cur : List ReqMethodPlan) (ci cf : Nat) (rest : List ReqMethodPlan) :
    ∀ ch ∈ packRequestChunks maxInsts maxFields cur ci cf rest, ch ≠ [] := by
  induction rest generalizing cur ci cf with
  | nil => cases cur <;> simp [packRequestChunks]
  | cons m ms ih =>
    unfold packRequestChunks
    cases cur with
    | nil => simpa using ih [m] m.estInsts m.fields.length
    | cons x xs =>
      simp only [List.isEmpty_cons, Bool.false_eq_true, ↓reduceIte]
      split
      · exact ih ((x :: xs) ++ [m]) (ci + m.estInsts) (cf + m.fields.length)
      · intro ch hch
        simp only [List.mem_cons] at hch
        rcases hch with rfl | hmem
        · simp
        · exact ih [m] m.estInsts m.fields.length ch hmem

theorem planRequestChunks_all_nonempty (abi : TargetAbi) (plans : List ReqMethodPlan) :
    ∀ ch ∈ planRequestChunks abi plans, ch ≠ [] := by
  dsimp only [planRequestChunks]
  split
  · simp
  · exact packRequestChunks_nonempty
      (abi.codegenBudget.maxLocalInsts - decoderPrologueInsts) abi.codegenBudget.maxInlineFieldsPerFn [] 0 0 plans

theorem fitsStackSend_monotone (abi1 abi2 : TargetAbi) (n : Nat)
    (hBudget : abi1.codegenBudget.maxStackSendBytes ≤ abi2.codegenBudget.maxStackSendBytes)
    (hFit : abi1.fitsStackSend n = true) :
    abi2.fitsStackSend n = true := by
  rw [TargetAbi.fitsStackSend_eq_true_iff] at hFit ⊢
  omega

private theorem sanitizeOpaqueOolAux_demote_no_consumesOol (fs : List ReqFieldPlan) :
    (sanitizeOpaqueOolAux true fs).any (·.ty.consumesOol) = false := by
  induction fs with
  | nil => rfl
  | cons f rest ih =>
    unfold sanitizeOpaqueOolAux
    simp only [↓reduceIte, List.any_cons, ih, Bool.or_false]
    cases hc : f.ty.consumesOol with
    | false => simp [hc]
    | true => simp [ServerType.consumesOol]

private theorem sanitizeOpaqueOolAux_demote_sound (fs : List ReqFieldPlan) :
    noOolAfterOpaqueOol (sanitizeOpaqueOolAux true fs) = true := by
  induction fs with
  | nil => rfl
  | cons f rest ih =>
    unfold sanitizeOpaqueOolAux noOolAfterOpaqueOol
    simp only [↓reduceIte, sanitizeOpaqueOolAux_demote_no_consumesOol, Bool.not_false,
      Bool.or_true, ih, Bool.and_true]

private theorem sanitizeOpaqueOolAux_false_consumesOol_false (fs : List ReqFieldPlan)
    (h : fs.any (·.ty.consumesOol) = false) :
    (sanitizeOpaqueOolAux false fs).any (·.ty.consumesOol) = false := by
  induction fs with
  | nil => rfl
  | cons f rest ih =>
    simp only [List.any_cons, Bool.or_eq_false_iff] at h
    unfold sanitizeOpaqueOolAux
    simp only [Bool.false_eq_true, ↓reduceIte, h.1, h.2, Bool.or_false, Bool.and_false,
      List.any_cons, Bool.false_or]
    exact ih h.2

/-- Pure-kernel soundness of the opaque-OOL guard: after `sanitizeOpaqueOol`,
    no opaque-OOL field is ever followed by any field reading out-of-line bytes
    from `cur.ool` (`consumesOol = true`). -/
theorem sanitizeOpaqueOol_sound (fs : List ReqFieldPlan) :
    noOolAfterOpaqueOol (sanitizeOpaqueOol fs) = true := by
  unfold sanitizeOpaqueOol
  induction fs with
  | nil => rfl
  | cons f rest ih =>
    unfold sanitizeOpaqueOolAux
    simp only [Bool.false_eq_true, ↓reduceIte]
    split
    · unfold noOolAfterOpaqueOol
      simp [sanitizeOpaqueOolAux_demote_no_consumesOol, sanitizeOpaqueOolAux_demote_sound]
    · next h =>
      unfold noOolAfterOpaqueOol
      rw [ih, Bool.and_true]
      cases hop : f.ty.isOpaqueOol with
      | false => simp
      | true =>
        cases hany : rest.any (·.ty.consumesOol) with
        | false => simp [sanitizeOpaqueOolAux_false_consumesOol_false rest hany]
        | true => simp [hop, hany] at h

end FidlgenCurry.Codegen.Rust.Facets.Server
