-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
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
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Classify
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Codec
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.VecViews

/-!
# Structured Rust AST Facet: FIDL Types Emitters (`FidlgenCurry.Codegen.Rust.Facets.Types`)

AST builders and module entry points for the architecture-neutral FIDL Types facet.
Configuration, declaration reachability/cycle analysis, and `FieldTypeInfo` / `DeclSummary`
classification live in sibling `Classify.lean` (re-exported in the same namespace).
-/

open FidlgenCurry.Ir
open FidlgenCurry.Lower (lowerIrToSchema validateLayoutHints)
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.Print
open FidlgenCurry.Codegen.Rust.SdkPaths
open FidlgenCurry.Codegen.Rust.Builders
open FidlgenCurry.Codegen.Rust.IrAnalysis
open Sdk.Vx.Tcb.Fidl.Schema

namespace FidlgenCurry.Codegen.Rust.Facets.Types

/-! ## 5. AST Builders: Attributes, Constants, Ordinals & Protocol Markers -/

/-- Canonical `#[derive(...)]` attributes for a generated struct, table, or union.
    Resource (handle-bearing) declarations never derive `Copy`, `Clone`, `Eq`, or `PartialEq`. -/
def deriveAttrs (hasHandles supportsEq : Bool) : List RustAttr :=
  if hasHandles then []
  else if supportsEq then [RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq"]]
  else [RustAttr.derive ["Copy", "Clone"]]

/-- Emit `pub const <NAME>: <PrimTy> = <val>;` items for primitive FIDL `const_declarations`. -/
def emitConstItems (consts : List IrConst) : List RustItem :=
  let unique := dedupBy (fun (c : IrConst) => constIdent c.name) consts
  unique.filterMap (fun c =>
    match subtypeToRustTy? c.subtype, formatConstExpr? c.subtype c.value with
    | some rsTy, some valExpr =>
      let cname := constIdent c.name
      let needsAllow := cname.any Char.isLower || cname.startsWith "_"
      some (.const_ {
        doc := [s!"FIDL constant `{c.name}`."]
        attrs := if needsAllow then [RustAttr.allow ["non_upper_case_globals"]] else []
        vis := .pub
        name := cname
        ty := rsTy
        value := valExpr
      })
    | _, _ => none)

/-- Emit `pub const <PROTO>_<METHOD>_ORDINAL: u64 = 0x...;` items for all protocol methods. -/
def emitProtocolOrdinalItems (protos : List IrProtocol) : List RustItem :=
  let raw := protos.flatMap (fun p =>
    p.methods.map (fun m =>
      let constName := ordinalConstName p.name m.name
      (constName, RustItem.const_ {
        doc := [s!"FIDL method ordinal for `{p.name}.{m.name}`."]
        vis := .pub
        name := constName
        ty := RustTy.u64
        value := .lit (.hex m.ordinal none)
      })))
  (dedupBy Prod.fst raw).map Prod.snd

/-- Emit deduplicated `pub const <NAME>: usize = ...;` items for every request, response,
    and event across `protos` for which `sizeOf` returns `some bytes`. -/
private def emitProtocolWireSizeItems (protos : List IrProtocol)
    (sizeOf : Option IrType → Option Nat)
    (reqName respName eventName : String → String → Option IrType → String)
    (docOf : IrProtocol → IrMethod → String → Option IrType → String) : List RustItem :=
  let mkConst (cname doc : String) (bytes : Nat) : String × RustItem :=
    (cname, RustItem.const_ {
      doc := [doc]
      vis := .pub
      name := cname
      ty := RustTy.usize
      value := intLit bytes
    })
  let emit (cname kind : String) (p : IrProtocol) (m : IrMethod) (payload : Option IrType) :=
    match sizeOf payload with
    | some bytes => [mkConst cname (docOf p m kind payload) bytes]
    | none => []
  let raw := protos.flatMap (fun p =>
    p.methods.flatMap (fun m =>
      let req :=
        if m.hasRequest then emit (reqName p.name m.name m.requestPayload) "requests" p m m.requestPayload
        else []
      let resp :=
        if m.hasResponse then
          let (cname, kind) :=
            if m.hasRequest then (respName p.name m.name m.responsePayload, "responses")
            else (eventName p.name m.name m.responsePayload, "events")
          emit cname kind p m m.responsePayload
        else []
      req ++ resp))
  (dedupBy Prod.fst raw).map Prod.snd

/-- Emit `pub const <PROTO>_<METHOD>_{REQUEST,RESPONSE,EVENT}_INLINE_BYTES: usize = ...;`
    (`16 + al8 payload.shape.inlineSize`, or `16` when a message has no payload). -/
def emitProtocolInlineSizeItems (protos : List IrProtocol) : List RustItem :=
  emitProtocolWireSizeItems protos
    (fun payload => some (16 + al8 (payload.map (·.shape.inlineSize) |>.getD 0)))
    (fun p m _ => requestInlineBytesConstName p m)
    (fun p m _ => responseInlineBytesConstName p m)
    (fun p m _ => eventInlineBytesConstName p m)
    (fun p m kind _ =>
      s!"Inline wire size (including the 16-byte FIDL header) for `{p.name}.{m.name}` {kind}.")

/-- Emit `pub const <PROTO>_<METHOD>_{REQUEST,RESPONSE,EVENT}_MAX_BYTES: usize = ...;`
    (or `*_MAX_KNOWN_BYTES` when `payload.shape.hasFlexibleEnvelope` is `true`, because
    unknown flexible fields from a newer schema are not counted) for messages whose finite
    FIDL bound (`16 + al8(inline) + al8(maxOutOfLine)`, or `16` with no payload) fits within
    `maxChannelMsgBytes` (`65536` bytes). Unbounded messages (`maxOutOfLine = 0xFFFFFFFF`)
    and bounds exceeding `65536` bytes are omitted. -/
def emitProtocolMaxSizeItems (protos : List IrProtocol) : List RustItem :=
  let payloadMaxBytes : Option IrType → Option Nat
    | none => some 16
    | some p => maxMsgBytesOfShape? p.shape
  let isFlexible (payload : Option IrType) : Bool :=
    payload.map (·.shape.hasFlexibleEnvelope) |>.getD false
  let pickName (strictFn flexFn : String → String → String)
      (p m : String) (payload : Option IrType) : String :=
    if isFlexible payload then flexFn p m else strictFn p m
  emitProtocolWireSizeItems protos payloadMaxBytes
    (pickName requestMaxBytesConstName requestMaxKnownBytesConstName)
    (pickName responseMaxBytesConstName responseMaxKnownBytesConstName)
    (pickName eventMaxBytesConstName eventMaxKnownBytesConstName)
    (fun p m kind payload =>
      if isFlexible payload then
        s!"Maximum wire size of declared schema fields (including the 16-byte FIDL header, excluding unknown flexible fields; not a receive-buffer bound) for `{p.name}.{m.name}` {kind}."
      else
        s!"Maximum wire size (including the 16-byte FIDL header) for `{p.name}.{m.name}` {kind}.")

/-- Emit `<PROTO>_PROTOCOL_NAME`, `#[derive(Copy, Clone)] pub struct <Proto>Marker;`, and
    (per `markerProxyMode`) `impl ProtocolMarker` and `impl DiscoverableProtocolMarker`. -/
def emitProtocolMarkerItems (protos : List IrProtocol)
    (discoverables : List (String × String) := [])
    (markerProxyMode : MarkerProxyMode := .noSyncProxy) : List RustItem :=
  let unique := dedupBy (fun (p : IrProtocol) => typeIdent p.name) protos
  unique.flatMap (fun p =>
    let pn := typeIdent p.name
    let markerName := s!"{pn}Marker"
    let constName := s!"{toScreamingSnakeCase (Names.shortName p.name)}_PROTOCOL_NAME"
    let discWireName? := (discoverableWireName? discoverables p.name).orElse (fun _ => p.discoverableName)
    let wireName := discWireName?.getD (p.name.replace "/" ".")
    let baseItems : List RustItem := [
      mkProtocolNameConst constName p.name wireName,
      mkProtocolMarkerStruct markerName s!"Zero-sized protocol marker for `{p.name}`."
    ]
    let implItems : List RustItem :=
      match markerProxyMode with
      | .omitImpl => []
      | .noSyncProxy | .generatedSyncProxy =>
        let syncProxyTy : RustTy :=
          match markerProxyMode with
          | .noSyncProxy => RustTy.named (asyncClientPath "NoSyncProxy")
          | _ => RustTy.named (RustPath.plain s!"{pn}SynchronousProxy")
        let discImpl : List RustItem :=
          match discWireName? with
          | none => []
          | some _ => [mkDiscoverableMarkerImpl markerName constName]
        mkProtocolMarkerImpl markerName syncProxyTy wireName :: discImpl
    baseItems ++ implItems)

/-! ## 6. AST Builders: `WireScalar`, `bits`, and `enum` -/

/-- Build `impl WireScalar for <rsName>` delegating to `vx_fidl_codec::{view, enc}`. -/
private def emitWireScalarImpl (rsName : String) (p : FidlPrimType)
    (decodeTail : RustExpr) (rawValExpr : RustExpr) : RustItem :=
  let readPath := codecViewPath (primViewFnName p)
  let writePath := codecEncPath (wireScalarWriteFn p)
  let writeArg : RustExpr :=
    match unsignedCastTy? p with
    | some uTy => .cast rawValExpr uTy
    | none =>
      if p == .bool then
        .if_ rawValExpr (.mk [] (some (intLit 1 (some "u8"))))
          (some (.block (.mk [] (some (intLit 0 (some "u8"))))))
      else rawValExpr
  .impl_ {
    traitPath := some (codecViewPath "WireScalar", [])
    selfTy := RustTy.named (RustPath.plain rsName)
    items := [
      .const_ { vis := .priv, name := "WIRE_SIZE", ty := RustTy.usize, value := intLit p.inlineSize },
      .fn_ {
        attrs := [RustAttr.inlineAlways]
        vis := .priv
        name := "read_wire"
        params := [{ name := "buf", ty := RustTy.byteSlice }, { name := "off", ty := RustTy.usize }]
        retTy := some (RustTy.option RustTy.selfTy)
        body := .mk [letVar "raw" (.try_ (callPath readPath [.var "buf", .var "off"]))] (some decodeTail)
      },
      .fn_ {
        attrs := [RustAttr.inlineAlways]
        vis := .priv
        name := "write_wire"
        selfParam := .value false
        params := [{ name := "buf", ty := mutByteSliceTy }, { name := "off", ty := RustTy.usize }]
        retTy := some RustTy.bool
        body := .mk [] (some (callPath writePath [.var "buf", .var "off", writeArg]))
      }
    ]
  }

private def mkConstInlineFn (name : String) (selfParam : RustSelfParam) (params : List RustParam)
    (retTy : RustTy) (tail : RustExpr) (doc : List String := []) : RustImplItem :=
  .fn_ {
    doc := doc, attrs := [RustAttr.inlineAlways], vis := .pub, isConst := true,
    name := name, selfParam := selfParam, params := params, retTy := some retTy,
    body := .mk [] (some tail)
  }

/-- Emit a FIDL `bits` declaration as a `#[repr(transparent)]` tuple struct with flag constants,
    const bitwise helpers, `core::ops::BitOr`, and optional `WireScalar` impl. -/
def emitBitsItems (emitWireScalar : Bool) (b : IrBits) : List RustItem :=
  let rsName := typeIdent b.name
  let p := primOfSubtype b.subtype
  let pTy := primToRustTy p
  let pRs := primRsName p
  let selfCall (arg : RustExpr) : RustExpr := callLocal "Self" [arg]
  let hasEmptyMember := b.members.any (fun m => toScreamingSnakeCase m.name == "EMPTY")
  let emptyConst : List RustImplItem :=
    if hasEmptyMember then []
    else [.const_ { vis := .pub, name := "EMPTY", ty := RustTy.selfTy, value := selfCall (intLit 0) }]
  let memberConsts : List RustImplItem :=
    b.members.map (fun m =>
      .const_ {
        vis := .pub
        name := toScreamingSnakeCase m.name
        ty := RustTy.selfTy
        value := selfCall (.lit (parseIntLit m.value))
      })
  let maskedBits : Nat := b.mask % (2 ^ (8 * p.inlineSize))
  let maskExpr : RustExpr := intLit maskedBits (some pRs)
  let truncateFn : RustImplItem :=
    if maskedBits == 0 then
      mkConstInlineFn "from_bits_truncate" .none [{ name := "_bits", ty := pTy }] RustTy.selfTy
        (selfCall (intLit 0 (some pRs)))
    else
      mkConstInlineFn "from_bits_truncate" .none [{ name := "bits", ty := pTy }] RustTy.selfTy
        (selfCall (.binary .bitAnd (.var "bits") maskExpr))
  let methods : List RustImplItem := [
    mkConstInlineFn "bits" (.value false) [] pTy (.field (.var "self") "0"),
    mkConstInlineFn "from_bits_retain" .none [{ name := "bits", ty := pTy }] RustTy.selfTy (selfCall (.var "bits")),
    truncateFn,
    mkConstInlineFn "contains" (.value false) [{ name := "other", ty := RustTy.selfTy }] RustTy.bool
      (.binary .eq (.binary .bitAnd (.field (.var "self") "0") (.field (.var "other") "0")) (.field (.var "other") "0")),
    mkConstInlineFn "union" (.value false) [{ name := "other", ty := RustTy.selfTy }] RustTy.selfTy
      (selfCall (.binary .bitOr (.field (.var "self") "0") (.field (.var "other") "0")))
  ]
  let structItem : RustItem := .struct_ {
    doc := [s!"FIDL bits `{b.name}`."]
    attrs := [RustAttr.curryStable, RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq", "Hash"], RustAttr.repr ["transparent"]]
    vis := .pub
    name := rsName
    kind := .tuple [(.pub, pTy)]
  }
  let inherentImpl : RustItem := .impl_ {
    selfTy := RustTy.named (RustPath.plain rsName)
    items := emptyConst ++ memberConsts ++ methods
  }
  let bitOrImpl : RustItem := .impl_ {
    traitPath := some (bitOrTraitPath, [])
    selfTy := RustTy.named (RustPath.plain rsName)
    items := [
      .type_ { vis := .priv, name := "Output", ty := RustTy.selfTy },
      .fn_ {
        attrs := [RustAttr.inlineAlways]
        vis := .priv
        name := "bitor"
        selfParam := .value false
        params := [{ name := "rhs", ty := RustTy.selfTy }]
        retTy := some RustTy.selfTy
        body := .mk [] (some (selfCall (.binary .bitOr (.field (.var "self") "0") (.field (.var "rhs") "0"))))
      }
    ]
  }
  let wireScalarItems : List RustItem :=
    if emitWireScalar then
      [emitWireScalarImpl rsName p
        (RustExpr.some_ (callPath (RustPath.plainAssoc "Self" ["from_bits_retain"]) [.var "raw"]))
        (.field (.var "self") "0")]
    else []
  [structItem, inherentImpl, bitOrImpl] ++ wireScalarItems

/-- Emit a FIDL `enum` declaration (strict `#[repr(<prim>)]` or flexible `#[repr(transparent)]`). -/
def emitEnumItems (emitWireScalar : Bool) (en : IrEnum) : List RustItem :=
  if en.members.isEmpty then []
  else
    let rsName := typeIdent en.name
    let p := primOfSubtype en.subtype
    let pTy := primToRustTy p
    let pRs := primRsName p
    if en.strict then
      let variants : List RustVariant :=
        en.members.map (fun m => {
          name := variantIdent m.name
          kind := .unit (some (.lit (parseIntLit m.value)))
        })
      let fromRawBody : RustBlock :=
        if en.members.length ≤ 3 then
          let arms : List RustMatchArm :=
            en.members.map (fun m =>
              .mk (.lit (parseIntLit m.value)) none
                (RustExpr.some_ (.pathOf (RustPath.plainAssoc "Self" [variantIdent m.name])))) ++
            [.mk .wild none RustExpr.none_]
          .mk [] (some (.match_ (.var "raw") arms))
        else
          let checks : List RustStmt :=
            en.members.map (fun m =>
              ifStmt (.binary .eq (.var "raw") (.lit (parseIntLit m.value)))
                [exprStmt (.return_ (some (RustExpr.some_
                  (.pathOf (RustPath.plainAssoc "Self" [variantIdent m.name])))))])
          .mk checks (some RustExpr.none_)
      let enumItem : RustItem := .enum_ {
        doc := [s!"Strict FIDL enum `{en.name}`."]
        attrs := [RustAttr.curryStable, RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq", "Ord", "PartialOrd", "Hash"], RustAttr.repr [pRs]]
        vis := .pub
        name := rsName
        variants := variants
      }
      let inherentImpl : RustItem := .impl_ {
        selfTy := RustTy.named (RustPath.plain rsName)
        items := [
          .fn_ {
            doc := [s!"Decode a raw `{pRs}` wire discriminant into `{rsName}`."]
            attrs := [RustAttr.inlineAlways], vis := .pub, isConst := true, name := "from_raw",
            params := [{ name := "raw", ty := pTy }], retTy := some (RustTy.option RustTy.selfTy),
            body := fromRawBody
          },
          mkConstInlineFn "into_raw" (.value false) [] pTy (.cast (.var "self") pTy)
            [s!"Encode `{rsName}` as its raw `{pRs}` wire discriminant."]
        ]
      }
      let wireScalarItems : List RustItem :=
        if emitWireScalar then
          [emitWireScalarImpl rsName p
            (callPath (RustPath.plainAssoc "Self" ["from_raw"]) [.var "raw"])
            (.method (.var "self") "into_raw")]
        else []
      [enumItem, inherentImpl] ++ wireScalarItems
    else
      let selfCall (arg : RustExpr) : RustExpr := callLocal "Self" [arg]
      let memberConsts : List RustImplItem :=
        en.members.map (fun m =>
          .const_ {
            vis := .pub
            name := toScreamingSnakeCase m.name
            ty := RustTy.selfTy
            value := selfCall (.lit (parseIntLit m.value))
          })
      let isKnownCond : RustExpr :=
        orChain (en.members.map (fun m => .binary .eq (.var "raw") (.lit (parseIntLit m.value))))
      let structItem : RustItem := .struct_ {
        doc := [s!"Flexible FIDL enum `{en.name}` (transparent wrapper; zero jump tables)."]
        attrs := [RustAttr.curryStable, RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq", "Ord", "PartialOrd", "Hash"], RustAttr.repr ["transparent"]]
        vis := .pub
        name := rsName
        kind := .tuple [(.pub, pTy)]
      }
      let inherentImpl : RustItem := .impl_ {
        selfTy := RustTy.named (RustPath.plain rsName)
        items := memberConsts ++ [
          mkConstInlineFn "from_raw" .none [{ name := "raw", ty := pTy }] (RustTy.option RustTy.selfTy)
            (.if_ isKnownCond
              (.mk [] (some (RustExpr.some_ (selfCall (.var "raw")))))
              (some (.block (.mk [] (some RustExpr.none_)))))
            [s!"Decode a known `{pRs}` wire discriminant into `{rsName}`."],
          mkConstInlineFn "from_raw_allow_unknown" .none [{ name := "raw", ty := pTy }] RustTy.selfTy
            (selfCall (.var "raw"))
            [s!"Decode any `{pRs}` wire discriminant, preserving unknown values losslessly."],
          mkConstInlineFn "is_unknown" (.value false) [] RustTy.bool
            (.method (callPath (RustPath.plainAssoc "Self" ["from_raw"]) [.field (.var "self") "0"]) "is_none")
            ["Returns `true` if `self` is not a known member discriminant."],
          mkConstInlineFn "into_raw" (.value false) [] pTy (.field (.var "self") "0")
            [s!"Encode `{rsName}` as its raw `{pRs}` wire discriminant."]
        ]
      }
      let wireScalarItems : List RustItem :=
        if emitWireScalar then
          [emitWireScalarImpl rsName p
            (RustExpr.some_ (callPath (RustPath.plainAssoc "Self" ["from_raw_allow_unknown"]) [.var "raw"]))
            (.field (.var "self") "0")]
        else []
      [structItem, inherentImpl] ++ wireScalarItems

/-! ## 7. AST Builders: `struct`, `table`, and `union` -/

/-- Emit a user FIDL `struct` declaration + `encode_at`/`decode_at` inherent impl in `wireView` mode. -/
def emitStructItemsWith (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (declSummaries : List (String × DeclSummary)) (cfg : TypesConfig)
    (s : IrStruct) (needSkip : Bool := false) : List RustItem :=
  let rsName := typeIdent s.name
  let fields := s.members.map (fun m =>
    (m, fieldIdent m.name, classifyFieldTypeWith lib cyclicDecls wrappers declSummaries cfg typeFuel m.type))
  let borrows := fields.any (fun (_, _, fi) => fi.borrows)
  let hasHandles := s.resource || s.shape.maxHandles > 0 || fields.any (fun (_, _, fi) => fi.hasHandles)
  let supportsEq := !hasHandles && fields.all (fun (_, _, fi) => fi.supportsEq)
  let isPod := !hasHandles && !borrows && !s.members.isEmpty && fields.all (fun (_, _, fi) => fi.isPod)
  let isStablePod := cfg.reprCForPod && isPod
  let attrs :=
    (if isStablePod then [RustAttr.curryStable] else []) ++
    deriveAttrs hasHandles supportsEq ++
    (if isStablePod then [RustAttr.repr ["C"]] else [])
  let generics : List RustGenericParam := if borrows then [.lifetime "a"] else []
  let declItem : RustItem :=
    if s.members.isEmpty then
      .struct_ { doc := [s!"Empty FIDL struct `{s.name}`."], attrs := attrs, vis := .pub, name := rsName, kind := .unit }
    else
      let rustFields := fields.map (fun (_, fn, fi) => ({ vis := .pub, name := fn, ty := fi.rustTy } : RustField))
      .struct_ { doc := [s!"FIDL struct `{s.name}`."], attrs := attrs, vis := .pub, name := rsName,
                 generics := generics, kind := .named rustFields }
  let codecItems :=
    if cfg.layoutMode == .wireView then
      emitStructCodecItems lib cyclicDecls wrappers declSummaries cfg needSkip s
    else []
  declItem :: codecItems

/-- Emit a user FIDL `table` declaration (sorted `Option<T>` fields, `EMPTY` const,
    `core::default::Default` impl, and `encode_at`/`decode_at` in `wireView` mode). -/
def emitTableItemsWith (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (declSummaries : List (String × DeclSummary)) (cfg : TypesConfig)
    (tb : IrTable) (needSkip : Bool := false) : List RustItem :=
  let rsName := typeIdent tb.name
  let members := tb.members.mergeSort (fun a b => a.ordinal < b.ordinal)
  let fields := members.map (fun m =>
    (m, fieldIdent m.name, classifyFieldTypeWith lib cyclicDecls wrappers declSummaries cfg typeFuel m.type))
  let borrows := fields.any (fun (_, _, fi) => fi.borrows)
  let hasHandles := tb.resource || tb.shape.maxHandles > 0 || fields.any (fun (_, _, fi) => fi.hasHandles)
  let supportsEq := !hasHandles && fields.all (fun (_, _, fi) => fi.supportsEq)
  let generics : List RustGenericParam := if borrows then [.lifetime "a"] else []
  let selfTy : RustTy := RustTy.named (RustPath.plain rsName) (if borrows then [.lifetime "a"] else [])
  let rustFields : List RustField :=
    fields.map (fun (_, fn, fi) => { vis := .pub, name := fn, ty := RustTy.option fi.rustTy })
  let emptyInits : List (String × Option RustExpr) :=
    fields.map (fun (_, fn, _) => (fn, some RustExpr.none_))
  let codecMethods : List RustImplItem :=
    if cfg.layoutMode == .wireView then
      emitTableCodecMethods lib cyclicDecls wrappers declSummaries cfg needSkip tb
    else []
  [ .struct_ {
      doc := [s!"FIDL table `{tb.name}`."], attrs := deriveAttrs hasHandles supportsEq,
      vis := .pub, name := rsName, generics := generics, kind := .named rustFields
    },
    .impl_ {
      generics := generics, selfTy := selfTy,
      items :=
        .const_ {
          doc := [s!"An empty `{rsName}` table with all fields unset."], vis := .pub, name := "EMPTY",
          ty := RustTy.selfTy, value := .structLit (RustPath.plain "Self") emptyInits none
        } :: codecMethods
    },
    .impl_ {
      generics := generics, traitPath := some (defaultTraitPath, []), selfTy := selfTy,
      items := [
        .fn_ {
          attrs := [RustAttr.inlineAlways], vis := .priv, name := "default",
          retTy := some RustTy.selfTy,
          body := .mk [] (some (.pathOf (RustPath.plainAssoc "Self" ["EMPTY"])))
        }
      ]
    } ]

/-- Emit a user FIDL `union` declaration + `encode_at`/`decode_at` inherent impl in `wireView` mode. -/
def emitUnionItemsWith (lib : IrLibrary) (cyclicDecls wrappers : List String)
    (declSummaries : List (String × DeclSummary)) (cfg : TypesConfig)
    (u : IrUnion) (needSkip : Bool := false) : List RustItem :=
  let rsName := typeIdent u.name
  let members := u.members.mergeSort (fun a b => a.ordinal < b.ordinal)
  let variants := members.map (fun m =>
    (m, variantIdent m.name, classifyFieldTypeWith lib cyclicDecls wrappers declSummaries cfg typeFuel m.type))
  let borrows := variants.any (fun (_, _, fi) => fi.borrows)
  let hasHandles := u.resource || u.shape.maxHandles > 0 || variants.any (fun (_, _, fi) => fi.hasHandles)
  let supportsEq := !hasHandles && variants.all (fun (_, _, fi) => fi.supportsEq)
  let generics : List RustGenericParam := if borrows then [.lifetime "a"] else []
  let withUnknown := (cfg.includeUnknownVariants || u.members.isEmpty) && !u.strict
  let unknownVariantName :=
    if variants.any (fun (_, vn, _) => vn == "Unknown") then "UnknownOrdinal" else "Unknown"
  let rustVariants : List RustVariant :=
    variants.map (fun (_, vn, fi) => { name := vn, kind := .tuple [fi.rustTy] }) ++
    (if withUnknown then
      [{ doc := ["Unknown flexible union ordinal (skipped during decoding)."]
         name := unknownVariantName
         kind := .named [{ vis := .priv, name := "ordinal", ty := RustTy.u64 }] }]
     else [])
  let codecItems :=
    if cfg.layoutMode == .wireView then
      emitUnionCodecItems lib cyclicDecls wrappers declSummaries cfg needSkip u
    else []
  .enum_ {
    doc := [s!"FIDL union `{u.name}`."], attrs := deriveAttrs hasHandles supportsEq,
    vis := .pub, name := rsName, generics := generics, variants := rustVariants
  } :: codecItems

/-! ## 8. Validation & Top-Level Facet Entry Points -/

/-- Validate primitive literal strings across `consts`, `enums`, and `bits`. -/
def validateIntLiterals (lib : IrLibrary) : Except String Unit := do
  for c in lib.consts do
    if (formatConstExpr? c.subtype c.value).isNone then
      throw s!"const '{c.name}': invalid {c.subtype} literal '{c.value}'"
  for en in lib.enums do
    for m in en.members do
      if (parseIntLit? m.value).isNone then
        throw s!"enum '{en.name}.{m.name}': invalid integer literal '{m.value}'"
  for b in lib.bits do
    for m in b.members do
      if (parseIntLit? m.value).isNone then
        throw s!"bits '{b.name}.{m.name}': invalid integer literal '{m.value}'"

private def selectDecls {α : Type} (nameOf : α → String) (keep : α → Bool)
    (localDecls depDecls : List α) (reachable : List String) (filterReachable : Bool) : List α :=
  let cands :=
    if filterReachable then
      (localDecls ++ depDecls).filter (fun d => reachable.contains (nameOf d) && keep d)
    else
      localDecls.filter keep ++ depDecls.filter (fun d => reachable.contains (nameOf d) && keep d)
  dedupBy (fun d => typeIdent (nameOf d)) cands

/-- Emit all structured `RustItem`s for the FIDL Types facet of `lib`. -/
def emitTypesItems (lib : IrLibrary) (cfg : TypesConfig := {}) : List RustItem :=
  let wrappers := payloadWrapperNames lib
  let cyclicDecls := computeCyclicDecls lib
  let reachable :=
    if cfg.filterReachable then reachableProtocolDecls lib
    else reachableLocalAndProtocolDecls lib cyclicDecls wrappers
  let summaries := computeDeclSummaries lib cyclicDecls wrappers cfg
  let scalarVecDecls :=
    if cfg.layoutMode == .wireView then collectScalarVecDecls lib else []
  let needWireScalar (declName : String) : Bool :=
    cfg.emitWireScalarImpls || scalarVecDecls.contains declName
  let ordItems := if cfg.emitProtocolOrdinals then emitProtocolOrdinalItems lib.protocols else []
  let inlineSizeItems :=
    if cfg.emitProtocolOrdinals || cfg.emitProtocolMarkers then
      emitProtocolInlineSizeItems lib.protocols ++ emitProtocolMaxSizeItems lib.protocols
    else []
  let markerItems :=
    if cfg.emitProtocolMarkers then
      emitProtocolMarkerItems lib.protocols cfg.discoverables cfg.markerProxyMode
    else []
  let constItems := emitConstItems lib.consts
  let selEnums := selectDecls (·.name) (fun _ => true) lib.enums (lib.deps.flatMap (·.enums)) reachable false
  let selBits := selectDecls (·.name) (fun _ => true) lib.bits (lib.deps.flatMap (·.bits)) reachable false
  let selStructs := selectDecls (·.name) (isEmittableStruct cyclicDecls wrappers)
    lib.structs (lib.deps.flatMap (·.structs)) reachable cfg.filterReachable
  let selTables := selectDecls (·.name) (isEmittableTable cyclicDecls)
    lib.tables (lib.deps.flatMap (·.tables)) reachable cfg.filterReachable
  let selUnions := selectDecls (·.name) (isEmittableUnion cyclicDecls)
    lib.unions (lib.deps.flatMap (·.unions)) reachable cfg.filterReachable
  let enumItems := selEnums.flatMap (fun en => emitEnumItems (needWireScalar en.name) en)
  let bitsItems := selBits.flatMap (fun b => emitBitsItems (needWireScalar b.name) b)
  let (handleVecSpecs, compoundVecSpecs) :=
    if cfg.layoutMode == .wireView then
      collectVecViewSpecs lib cyclicDecls wrappers summaries cfg selStructs selTables selUnions
    else ([], [])
  let skipTargets := collectSkipTargetDecls lib compoundVecSpecs
  let structItems := selStructs.flatMap (fun s =>
    emitStructItemsWith lib cyclicDecls wrappers summaries cfg s (skipTargets.contains s.name))
  let tableItems := selTables.flatMap (fun tb =>
    emitTableItemsWith lib cyclicDecls wrappers summaries cfg tb (skipTargets.contains tb.name))
  let unionItems := selUnions.flatMap (fun u =>
    emitUnionItemsWith lib cyclicDecls wrappers summaries cfg u (skipTargets.contains u.name))
  let vecViewItems :=
    handleVecSpecs.flatMap emitHandleVecItems ++
    compoundVecSpecs.flatMap emitCompoundVecItems
  ordItems ++ inlineSizeItems ++ markerItems ++ constItems ++ enumItems ++ bitsItems ++
  structItems ++ tableItems ++ unionItems ++ vecViewItems

/-- Build a complete `RustModule` for the FIDL Types facet of `lib`. -/
def emitTypesModule (lib : IrLibrary) (cfg : TypesConfig := {}) : RustModule :=
  { doc := [
      s!"Structured `#![no_std]` FIDL v2 Rust types for library `{lib.name}`.",
      "",
      "GENERATED by `//tools/fidl/fidlgen_curry`. DO NOT EDIT."
    ]
    innerAttrs := standaloneInnerAttrs cfg.standaloneModule
    items := emitTypesItems lib cfg }

/-- Validate `lib` via `FidlgenCurry.Lower` and `validateIntLiterals` before emitting its `RustModule`. -/
def emitValidatedTypesModule (lib : IrLibrary) (cfg : TypesConfig := {}) :
    Except String RustModule := do
  validateLayoutHints lib
  let _ ← lowerIrToSchema lib
  validateIntLiterals lib
  return emitTypesModule lib cfg

/-- Render the FIDL Types facet of `lib` to idiomatic `rustfmt`-style Rust source. -/
def renderTypesModule (lib : IrLibrary) (cfg : TypesConfig := {}) : String :=
  renderModule (emitTypesModule lib cfg) cfg.lineWidth

/-- Validate `lib` and render its FIDL Types facet to Rust source. -/
def renderValidatedTypesModule (lib : IrLibrary) (cfg : TypesConfig := {}) :
    Except String String := do
  let m ← emitValidatedTypesModule lib cfg
  return renderModule m cfg.lineWidth

/-! ## 9. Pure-Kernel Properties -/

theorem deriveAttrs_resource_empty (supportsEq : Bool) :
    deriveAttrs true supportsEq = [] := rfl

theorem deriveAttrs_value_eq :
    deriveAttrs false true = [RustAttr.derive ["Copy", "Clone", "Eq", "PartialEq"]] := rfl

theorem deriveAttrs_value_no_eq :
    deriveAttrs false false = [RustAttr.derive ["Copy", "Clone"]] := rfl

theorem emitEnumItems_empty_members (emitWs : Bool) (en : IrEnum) (h : en.members = []) :
    emitEnumItems emitWs en = [] := by
  simp [emitEnumItems, h]

theorem emitTypesModule_standalone_attrs (lib : IrLibrary) (cfg : TypesConfig) :
    (emitTypesModule lib { cfg with standaloneModule := true }).innerAttrs =
      [RustAttr.noStd, RustAttr.innerAttr "forbid(unsafe_code)",
       RustAttr.allowInner ["unused_crate_dependencies"]] := rfl

theorem emitTypesModule_embedded_no_inner_attrs (lib : IrLibrary) (cfg : TypesConfig) :
    (emitTypesModule lib { cfg with standaloneModule := false }).innerAttrs = [] := rfl

theorem emitConstItems_nil : emitConstItems [] = [] := rfl

theorem emitProtocolOrdinalItems_nil : emitProtocolOrdinalItems [] = [] := rfl

theorem emitProtocolMarkerItems_nil (discoverables : List (String × String))
    (mode : MarkerProxyMode) :
    emitProtocolMarkerItems [] discoverables mode = [] := rfl

theorem handleKind_generic_nullable_ty :
    HandleKind.toRustTy true .generic = RustTy.named (RustPath.ext ["vx_zx"] "NullableHandle") := rfl

theorem handleKind_generic_nonnull_ty :
    HandleKind.toRustTy false .generic = RustTy.named (RustPath.ext ["vx_zx"] "Handle") := rfl

theorem handleKind_channel_nullable_ty :
    HandleKind.toRustTy true .channel = RustTy.option (RustTy.named (RustPath.ext ["vx_zx"] "Channel")) := rfl

theorem handleKind_clientEnd_ty (proto marker : String) :
    HandleKind.toRustTy false (.clientEnd proto marker) =
      RustTy.named (RustPath.ext ["vx_fidl", "endpoints"] "ClientEnd")
        [.ty (RustTy.named (RustPath.plain marker))] := rfl

theorem handleKind_serverEnd_opt_ty (proto marker : String) :
    HandleKind.toRustTy true (.serverEnd proto marker) =
      RustTy.option
        (RustTy.named (RustPath.ext ["vx_fidl", "endpoints"] "ServerEnd")
          [.ty (RustTy.named (RustPath.plain marker))]) := rfl

theorem isEmittableStruct_anonymous_false (cyclic wrappers : List String) (s : IrStruct)
    (h : s.isAnonymous = true) :
    isEmittableStruct cyclic wrappers s = false := by
  simp [isEmittableStruct, h]

theorem isEmittableStruct_wrapper_false (cyclic wrappers : List String) (s : IrStruct)
    (h : wrappers.contains s.name = true) :
    isEmittableStruct cyclic wrappers s = false := by
  unfold isEmittableStruct
  rw [h]
  simp

theorem isEmittableUnion_result_false (cyclic : List String) (u : IrUnion)
    (h : u.isResult = true) :
    isEmittableUnion cyclic u = false := by
  simp [isEmittableUnion, h]

end FidlgenCurry.Codegen.Rust.Facets.Types
