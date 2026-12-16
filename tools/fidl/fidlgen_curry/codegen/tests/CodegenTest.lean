-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.doc.Doc
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Imports
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.lean.Ast
import tools.fidl.fidlgen_curry.codegen.lean.Print

/-!
# Unit & Golden Tests for Architecture-Neutral Codegen (`Doc`, `Rust`, `Lean`, `TargetAbi`)
-/

namespace FidlgenCurry.Codegen.Tests

open FidlgenCurry.Arch
open FidlgenCurry.Codegen
open FidlgenCurry.Codegen.Doc
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.Print
open FidlgenCurry.Codegen.Lean
open FidlgenCurry.Codegen.Lean.Print

private def assertEq [BEq α] [Repr α] (label : String) (actual expected : α) : IO Unit := do
  if actual != expected then
    throw <| IO.userError
      s!"FAIL [{label}]\n--- actual ---\n{repr actual}\n--- expected ---\n{repr expected}"

private def assertStrEq (label : String) (actual expected : String) : IO Unit := do
  if actual != expected then
    throw <| IO.userError
      s!"FAIL [{label}]\n--- actual ---\n{actual}\n--- expected ---\n{expected}\n--- end ---"

private def assertTrue (label : String) (ok : Bool) : IO Unit := do
  if !ok then
    throw <| IO.userError s!"FAIL [{label}]: expected true"

private def containsSubstr (haystack needle : String) : Bool :=
  (haystack.splitOn needle).length > 1

/-! ### 1. Wadler-Lindig `Doc` Tests -/

private def testDoc : IO Unit := do
  -- Basic text & empty identities.
  assertStrEq "doc.empty" (Doc.render .empty) ""
  assertStrEq "doc.text" (Doc.render (.text "hello")) "hello"
  assertStrEq "doc.hsep" (Doc.render (hsep [.text "a", .text "b", .text "c"])) "a b c"
  assertStrEq "doc.vsep" (Doc.render (vsep [.text "a", .text "b"])) "a\nb"
  assertStrEq "doc.enclose"
    (Doc.render (parens (.text "x") ++ braces (.text "y") ++ brackets (.text "z")))
    "(x){y}[z]"

  -- Group fits on single line vs breaks at exact width boundary.
  let grp := Doc.group (.text "fn f(" ++ Doc.nest 4 (.softline ++ sepBy (comma ++ .line)
    [.text "a: u32", .text "b: u64"] ++ trailingComma) ++ .softline ++ .text ")")
  -- Flat length: "fn f(a: u32, b: u64)" = 20 chars.
  assertStrEq "doc.group.exact_fit" (Doc.render grp 20) "fn f(a: u32, b: u64)"
  assertStrEq "doc.group.break_19" (Doc.render grp 19)
    "fn f(\n    a: u32,\n    b: u64,\n)"

  -- Nested groups: outer breaks while inner fits on its indented line.
  let inner := Doc.group (.text "call(" ++ sepBy (comma ++ .line) [.text "x", .text "y"] ++ .text ")")
  let outer := Doc.group (.text "let result =" ++ Doc.nest 4 (.line ++ inner ++ semi))
  assertStrEq "doc.nested.flat" (Doc.render outer 40) "let result = call(x, y);"
  assertStrEq "doc.nested.outer_breaks_inner_flat" (Doc.render outer 18)
    "let result =\n    call(x, y);"

  -- Hardline inside group forces enclosing group to break.
  let withHard := Doc.group (.text "{" ++ Doc.nest 4 (.line ++ .text "a;" ++ .hardline ++ .text "b;") ++ .line ++ .text "}")
  assertStrEq "doc.hardline_breaks_group" (Doc.render withHard 100)
    "{\n    a;\n    b;\n}"

  -- No trailing whitespace on blank lines inside nested indentation.
  let nestedBlank := Doc.nest 4 (.text "x" ++ .hardline ++ .hardline ++ .text "y")
  assertStrEq "doc.no_trailing_ws_blank_line" (Doc.render nestedBlank 80)
    "x\n\n    y"

  -- Empty braceBlock vs non-empty braceBlock.
  assertStrEq "doc.braceBlock.empty" (Doc.render (braceBlock [])) "{}"
  assertStrEq "doc.braceBlock.items" (Doc.render (braceBlock [.text "x();", .text "y();"]))
    "{\n    x();\n    y();\n}"

  -- Multi-line commentLines splits embedded `\n` cleanly.
  assertStrEq "doc.commentLines.embedded_nl"
    (Doc.render (vsep (commentLines "///" ["line one\nline two\n\nline four"])))
    "/// line one\n/// line two\n///\n/// line four"

/-! ### 2. Rust `Names` Tests -/

private def testRustNames : IO Unit := do
  assertStrEq "names.snake.camel" (toSnakeCase "EchoString") "echo_string"
  assertStrEq "names.snake.acronym_prefix" (toSnakeCase "HTTPServer") "http_server"
  assertStrEq "names.snake.acronym_io" (toSnakeCase "IOError") "io_error"
  assertStrEq "names.snake.acronym_suffix" (toSnakeCase "GetVMO") "get_vmo"
  assertStrEq "names.snake.all_upper_single" (toSnakeCase "VMO") "vmo"
  assertStrEq "names.snake.digits" (toSnakeCase "Open3") "open3"
  assertStrEq "names.snake.dotted" (toSnakeCase "fuchsia.io") "fuchsia_io"
  assertStrEq "names.snake.kebab" (toSnakeCase "fidl-examples") "fidl_examples"
  assertStrEq "names.snake.screaming" (toSnakeCase "UPPER_SNAKE") "upper_snake"
  assertStrEq "names.snake.already" (toSnakeCase "read_at") "read_at"

  assertStrEq "names.pascal.snake" (toPascalCase "echo_string") "EchoString"
  assertStrEq "names.pascal.screaming" (toPascalCase "UPPER_SNAKE") "UpperSnake"
  assertStrEq "names.pascal.kebab" (toPascalCase "boot-args") "BootArgs"
  assertStrEq "names.pascal.camel" (toPascalCase "EchoString") "EchoString"
  assertStrEq "names.pascal.digits" (toPascalCase "vmo2_info") "Vmo2Info"

  assertStrEq "names.screaming" (toScreamingSnakeCase "EchoString") "ECHO_STRING"
  assertStrEq "names.shortName" (shortName "fidl.examples.routing.echo/Echo") "Echo"

  assertStrEq "names.escape.kw_type" (fieldIdent "type") "r#type"
  assertStrEq "names.escape.kw_match" (fieldIdent "match") "r#match"
  assertStrEq "names.escape.kw_gen_2024" (fieldIdent "gen") "r#gen"
  assertStrEq "names.escape.nonraw_self" (fieldIdent "self") "self_"
  assertStrEq "names.escape.nonraw_crate" (fieldIdent "crate") "crate_"
  assertStrEq "names.escape.digit" (fieldIdent "3d") "f_3d"
  assertStrEq "names.escape.server_txid" (serverFieldIdent "txid") "txid_"
  assertStrEq "names.escape.server_responder" (serverFieldIdent "responder") "responder_"
  assertStrEq "names.escape.param_req_buf" (paramIdent "req_buf") "req_buf_"
  assertStrEq "names.variant.self" (variantIdent "Self") "Self_"
  assertStrEq "names.variant.digit" (variantIdent "2d") "V2d"
  assertStrEq "names.variant.upper" (variantIdent "NOT_FOUND") "NotFound"
  assertStrEq "names.type.qualified" (typeIdent "fuchsia.io/NodeInfo") "NodeInfo"

  assertStrEq "names.cratePrefixSym" (cratePrefixSym "echo_fidl" "validateRequest")
    "echo_fidl_validate_request"
  assertStrEq "names.methodStem" (methodStem "echo_fidl" "fidl.examples.routing.echo/Echo" "EchoString")
    "echo_fidl_echo_echo_string"
  assertStrEq "names.ordinalConst" (ordinalConstName "fidl.examples.routing.echo/Echo" "EchoString")
    "ECHO_ECHO_STRING_ORDINAL"
  assertStrEq "names.fidlCrateName" (fidlCrateName "fuchsia.io") "fidl_fuchsia_io"
  assertStrEq "names.hexLit" (hexLit 42 (some "_u32")) "0x2a_u32"

/-! ### 3. Rust `Ast` → `Imports` → `Print` Golden & Collision Tests -/

private def sampleEchoModule : RustModule :=
  let statusPath := RustPath.ext ["vx_zx"] "Status"
  let statusOk := RustPath.extAssoc ["vx_zx"] "Status" ["OK"]
  let statusInvalidArgs := RustPath.extAssoc ["vx_zx"] "Status" ["INVALID_ARGS"]
  let channelPath := RustPath.ext ["vx_zx"] "Channel"
  let responderPath := RustPath.ext ["vx_fidl"] "Responder"
  let protoMarkerPath := RustPath.ext ["vx_fidl", "endpoints"] "ProtocolMarker"
  let discMarkerPath := RustPath.ext ["vx_fidl", "endpoints"] "DiscoverableProtocolMarker"
  let clientEndPath := RustPath.ext ["vx_fidl", "endpoints"] "ClientEnd"
  let serverEndPath := RustPath.ext ["vx_fidl", "endpoints"] "ServerEnd"
  let headerSizePath := RustPath.ext ["vx_fidl_wire"] "FIDL_HEADER_SIZE"
  let writeHeaderPath := RustPath.ext ["vx_fidl_wire"] "write_header"
  let fromRawPartsPath := RustPath.qual ["core", "slice"] "from_raw_parts"
  { doc :=
      [ "Unified `#![no_std]` FIDL v2 bindings for `fidl.examples.routing.echo`.",
        "",
        "GENERATED by `//tools/fidl/fidlgen_curry`. DO NOT EDIT." ]
    innerAttrs := [RustAttr.noStd, RustAttr.allowInner ["unused_crate_dependencies"]]
    explicitUses :=
      [ { vis := .pub, modulePath := ["vx_fidl"], items := [{ name := "AlignedBuf" }] },
        { vis := .pub, modulePath := ["vx_zx"], items := [{ name := "Status" }] },
        { vis := .pub, modulePath := [], items := [{ name := "echo_fidl", alias := some "wire" }] } ]
    items :=
      [ .const_
          { doc := ["Method ordinal for `Echo.EchoString`."]
            vis := .pub
            name := "ECHO_ECHO_STRING_ORDINAL"
            ty := RustTy.u64
            value := .lit (.hex 0x563963c81749b218 none) },
        .static_
          { doc := ["Compact validation coding table for `Echo`."]
            vis := .pub
            name := "CODING_TABLE"
            ty := .array RustTy.u32 "4"
            value := .array [.lit (.hex 1 none), .lit (.hex 2 none), .lit (.hex 3 none), .lit (.hex 4 none)] },
        .struct_
          { doc := ["Protocol marker for `fidl.examples.routing.echo/Echo`."]
            attrs := [RustAttr.derive ["Copy", "Clone"]]
            vis := .pub
            name := "EchoMarker"
            kind := .unit },
        .impl_
          { traitPath := some (protoMarkerPath, [])
            selfTy := RustTy.named (RustPath.plain "EchoMarker")
            items :=
              [ .type_ { vis := .priv, name := "Client", ty := RustTy.named clientEndPath [.ty (RustTy.named (RustPath.plain "EchoMarker"))] },
                .type_ { vis := .priv, name := "Server", ty := RustTy.named serverEndPath [.ty (RustTy.named (RustPath.plain "EchoMarker"))] } ] },
        .impl_
          { traitPath := some (discMarkerPath, [])
            selfTy := RustTy.named (RustPath.plain "EchoMarker")
            items :=
              [ .const_
                  { vis := .priv
                    name := "PROTOCOL_NAME"
                    ty := RustTy.strRef (some "static")
                    value := .lit (.str "fidl.examples.routing.echo.Echo") } ] },
        .enum_
          { doc := ["Decoded server requests for `Echo`."]
            vis := .pub
            name := "EchoRequest"
            generics := [.lifetime "a"]
            variants :=
              [ { name := "EchoString"
                  kind := .named
                    [ { vis := .priv, name := "value", ty := RustTy.option (RustTy.strRef (some "a")) },
                      { vis := .priv, name := "responder", ty := RustTy.named responderPath } ] } ] },
        .struct_
          { doc := ["Non-blocking async proxy for `Echo`."]
            attrs := [RustAttr.repr ["C"]]
            vis := .pub
            name := "EchoAsyncProxy"
            kind := .named [{ vis := .priv, name := "channel", ty := RustTy.named channelPath }] },
        .impl_
          { selfTy := RustTy.named (RustPath.plain "EchoAsyncProxy")
            items :=
              [ .fn_
                  { doc := ["Encode an `EchoString` header into `buf`."]
                    attrs := [RustAttr.curryVerified]
                    vis := .pub
                    name := "encode_header"
                    selfParam := .ref none
                    params :=
                      [ { name := "txid", ty := RustTy.u32 },
                        { name := "buf", ty := RustTy.byteSlice none true } ]
                    retTy := some (RustTy.result RustTy.usize (RustTy.named statusPath))
                    body := .mk
                      [ .expr
                          (.if_
                            (.binary .lt (.method (.var "buf") "len") (.pathOf headerSizePath))
                            (.mk [.expr (.return_ (some (RustExpr.err (.pathOf statusInvalidArgs)))) true] none)
                            none)
                          false,
                        .let_ (.ident "n" false) none
                          (.binary .mul
                            (.binary .add (.lit (.int 1 none)) (.lit (.int 2 none)))
                            (.lit (.int 8 none))),
                        .expr
                          (.call (.pathOf writeHeaderPath)
                            [.var "buf", .var "txid", .var "ECHO_ECHO_STRING_ORDINAL"])
                          true,
                        .let_ (.ident "_view" false) none
                          (.unsafeBlock (.mk [] (some
                            (.call (.pathOf fromRawPartsPath)
                              [.method (.var "buf") "as_ptr", .var "n"])))),
                        .let_ (.ident "_st" false) none (.pathOf statusOk) ]
                      (some (RustExpr.ok (.var "n"))) } ] } ] }

private def expectedEchoRust : String :=
  String.intercalate "\n"
    [ "//! Unified `#![no_std]` FIDL v2 bindings for `fidl.examples.routing.echo`.",
      "//!",
      "//! GENERATED by `//tools/fidl/fidlgen_curry`. DO NOT EDIT.",
      "#![no_std]",
      "#![allow(unused_crate_dependencies)]",
      "",
      "pub use vx_fidl::AlignedBuf;",
      "pub use vx_zx::Status;",
      "pub use echo_fidl as wire;",
      "use vx_fidl::Responder;",
      "use vx_fidl::endpoints::{ClientEnd, DiscoverableProtocolMarker, ProtocolMarker, ServerEnd};",
      "use vx_fidl_wire::{FIDL_HEADER_SIZE, write_header};",
      "use vx_zx::Channel;",
      "",
      "/// Method ordinal for `Echo.EchoString`.",
      "pub const ECHO_ECHO_STRING_ORDINAL: u64 = 0x563963c81749b218;",
      "",
      "/// Compact validation coding table for `Echo`.",
      "pub static CODING_TABLE: [u32; 4] = [0x1, 0x2, 0x3, 0x4];",
      "",
      "/// Protocol marker for `fidl.examples.routing.echo/Echo`.",
      "#[derive(Copy, Clone)]",
      "pub struct EchoMarker;",
      "",
      "impl ProtocolMarker for EchoMarker {",
      "    type Client = ClientEnd<EchoMarker>;",
      "",
      "    type Server = ServerEnd<EchoMarker>;",
      "}",
      "",
      "impl DiscoverableProtocolMarker for EchoMarker {",
      "    const PROTOCOL_NAME: &'static str = \"fidl.examples.routing.echo.Echo\";",
      "}",
      "",
      "/// Decoded server requests for `Echo`.",
      "pub enum EchoRequest<'a> {",
      "    EchoString {",
      "        value: Option<&'a str>,",
      "        responder: Responder,",
      "    },",
      "}",
      "",
      "/// Non-blocking async proxy for `Echo`.",
      "#[repr(C)]",
      "pub struct EchoAsyncProxy {",
      "    channel: Channel,",
      "}",
      "",
      "impl EchoAsyncProxy {",
      "    /// Encode an `EchoString` header into `buf`.",
      "    #[curry::verified]",
      "    pub fn encode_header(&self, txid: u32, buf: &mut [u8]) -> Result<usize, Status> {",
      "        if buf.len() < FIDL_HEADER_SIZE {",
      "            return Err(Status::INVALID_ARGS);",
      "        }",
      "        let n = (1 + 2) * 8;",
      "        write_header(buf, txid, ECHO_ECHO_STRING_ORDINAL);",
      "        let _view = unsafe {",
      "            core::slice::from_raw_parts(buf.as_ptr(), n)",
      "        };",
      "        let _st = Status::OK;",
      "        Ok(n)",
      "    }",
      "}" ] ++ "\n"

private def testRustGoldenAndImports : IO Unit := do
  -- Verify derived import plan directly.
  let plan := deriveImportPlan sampleEchoModule
  assertEq "rust.imports.use_count" plan.uses.length 4
  assertTrue "rust.imports.status_reused_not_duplicated"
    (!plan.uses.any (fun u => u.modulePath == ["vx_zx"] && u.items.any (fun i => i.name == "Status")))
  assertTrue "rust.imports.status_in_scope"
    (plan.isImported (RustPath.ext ["vx_zx"] "Status"))
  assertTrue "rust.imports.core_not_imported"
    (!plan.uses.any (fun u => u.modulePath == ["core", "slice"]))

  -- Verify exact golden Rust output.
  let rendered := renderModule sampleEchoModule 100
  assertStrEq "rust.golden.echo" rendered expectedEchoRust

  -- Collision test: `foo::Error` and `bar::Error` collide → neither auto-imported, both qualified.
  let collisionMod : RustModule :=
    { items :=
        [ .fn_
            { vis := .pub
              name := "convert"
              params := [{ name := "e", ty := RustTy.named (RustPath.ext ["foo"] "Error") }]
              retTy := some (RustTy.named (RustPath.ext ["bar"] "Error"))
              body := .mk [] (some (.call (.pathOf (RustPath.extAssoc ["bar"] "Error" ["from"])) [.var "e"])) } ] }
  let cPlan := deriveImportPlan collisionMod
  assertEq "rust.imports.collision_no_uses" cPlan.uses []
  let cRendered := renderModule collisionMod 100
  assertTrue "rust.collision.foo_qualified" (containsSubstr cRendered "e: foo::Error")
  assertTrue "rust.collision.bar_qualified" (containsSubstr cRendered "-> bar::Error")
  assertTrue "rust.collision.bar_assoc_qualified" (containsSubstr cRendered "bar::Error::from(e)")

  -- Local shadowing test: local `struct Status` prevents auto-importing `vx_zx::Status`.
  let shadowMod : RustModule :=
    { items :=
        [ .struct_ { vis := .pub, name := "Status", kind := .unit },
          .fn_
            { vis := .pub
              name := "raw"
              params := [{ name := "s", ty := RustTy.named (RustPath.ext ["vx_zx"] "Status") }]
              retTy := some (RustTy.named (RustPath.plain "Status"))
              body := .mk [.expr (.var "s") true] (some (.pathOf (RustPath.plain "Status"))) } ] }
  let sPlan := deriveImportPlan shadowMod
  assertEq "rust.imports.shadow_no_uses" sPlan.uses []
  assertTrue "rust.shadow.ext_qualified" (containsSubstr (renderModule shadowMod 100) "s: vx_zx::Status")

  -- Nested `mod` isolation: inner `mod` imports don't leak to outer module.
  let nestedMod : RustModule :=
    { items :=
        [ .mod_ [] [] .pub "inner"
            [ .typeAlias { vis := .pub, name := "Ch", ty := RustTy.named (RustPath.ext ["vx_zx"] "Channel") } ] ] }
  assertEq "rust.imports.nested_mod_outer_empty" (deriveImportPlan nestedMod).uses []
  let nestedRendered := renderModule nestedMod 100
  assertStrEq "rust.nested_mod.golden" nestedRendered
    (String.intercalate "\n"
      [ "pub mod inner {",
        "    use vx_zx::Channel;",
        "",
        "    pub type Ch = Channel;",
        "}" ] ++ "\n")

  -- Narrow-width wrapping test (rustfmt-style multi-line parameter list with trailing comma).
  let wideFn : RustItem :=
    .fn_
      { vis := .pub
        name := "encode_request_into"
        params :=
          [ { name := "txid", ty := RustTy.u32 },
            { name := "out_buf", ty := RustTy.byteSlice none true },
            { name := "handles", ty := .ref none true (.slice RustTy.u32) } ]
        retTy := some RustTy.usize
        body := .mk [] (some (.lit (.int 16 none))) }
  let narrowRendered := renderItem wideFn 48
  assertStrEq "rust.narrow_wrap" narrowRendered
    (String.intercalate "\n"
      [ "pub fn encode_request_into(",
        "    txid: u32,",
        "    out_buf: &mut [u8],",
        "    handles: &mut [u32],",
        ") -> usize {",
        "    16",
        "}" ])

  -- Review #1: cast as left operand of `<`, `<=`, `<<` must be parenthesized for rustc.
  let castShl := RustExpr.binary .shl (.cast (.var "b") RustTy.u32) (.lit (.int 8 none))
  let castLt := RustExpr.binary .lt (.cast (.var "x") RustTy.u32) (.var "y")
  let castAddLe := RustExpr.binary .le
    (.binary .add (.var "a") (.cast (.var "b") RustTy.u32)) (.var "c")
  assertStrEq "rust.cast_shl"
    (Doc.render (docExpr { uses := [], imported := [] } 0 castShl) 100) "(b as u32) << 8"
  assertStrEq "rust.cast_lt"
    (Doc.render (docExpr { uses := [], imported := [] } 0 castLt) 100) "(x as u32) < y"
  assertStrEq "rust.cast_add_le"
    (Doc.render (docExpr { uses := [], imported := [] } 0 castAddLe) 100) "(a + b as u32) <= c"

  -- Negative signed integer literals parenthesize under postfix `.methodCall` / `.field`.
  let negSignedMethod := RustExpr.methodCall (.lit (.signedInt (-5) (some "i32"))) "abs" [] []
  let posSignedMethod := RustExpr.methodCall (.lit (.signedInt 5 (some "i32"))) "abs" [] []
  let negSignedField := RustExpr.field (.lit (.signedInt (-1) none)) "0"
  let negSignedCast := RustExpr.cast (.lit (.signedInt (-5) (some "i32"))) RustTy.i64
  assertStrEq "rust.neg_signed_method"
    (Doc.render (docExpr { uses := [], imported := [] } 0 negSignedMethod) 100) "(-5i32).abs()"
  assertStrEq "rust.pos_signed_method"
    (Doc.render (docExpr { uses := [], imported := [] } 0 posSignedMethod) 100) "5i32.abs()"
  assertStrEq "rust.neg_signed_field"
    (Doc.render (docExpr { uses := [], imported := [] } 0 negSignedField) 100) "(-1).0"
  assertStrEq "rust.neg_signed_cast"
    (Doc.render (docExpr { uses := [], imported := [] } 0 negSignedCast) 100) "-5i32 as i64"

  -- Review #2: prelude (`Result`) and generic param (`T`) names never shadowed by auto-import.
  let preludeCollisionMod : RustModule :=
    { items :=
        [ .fn_
            { vis := .pub
              name := "check"
              generics := [.type "T" [RustTraitBound.ofPath (RustPath.ext ["core", "convert"] "From") [.ty RustTy.u32]]]
              params :=
                [ { name := "x", ty := RustTy.named (RustPath.ext ["vx_fidl_wire"] "Result") },
                  { name := "y", ty := RustTy.named (RustPath.ext ["foo"] "T") } ]
              retTy := some (RustTy.result RustTy.unit (RustTy.named (RustPath.plain "T")))
              whereClause :=
                [{ ty := RustTy.named (RustPath.plain "T"),
                   bounds := [RustTraitBound.ofPath (RustPath.plain "Copy")] }]
              body := .mk [] (some (RustExpr.ok RustExpr.unit)) } ] }
  let pPlan := deriveImportPlan preludeCollisionMod
  assertTrue "rust.imports.prelude_result_not_imported"
    (!pPlan.uses.any (fun u => u.items.any (fun i => i.name == "Result")))
  assertTrue "rust.imports.generic_t_not_imported"
    (!pPlan.uses.any (fun u => u.items.any (fun i => i.name == "T")))
  let pRendered := renderModule preludeCollisionMod 100
  assertTrue "rust.prelude.result_qualified" (containsSubstr pRendered "x: vx_fidl_wire::Result")
  assertTrue "rust.generic.t_qualified" (containsSubstr pRendered "y: foo::T")
  assertTrue "rust.generic.bound_args" (containsSubstr pRendered "T: core::convert::From<u32>")
  -- Nit: `{` after `where` clause lands on its own line.
  assertTrue "rust.where_brace_newline" (containsSubstr pRendered "where\n    T: Copy,\n{\n")

  -- Review #7: `byteStr` escapes NUL and non-ASCII UTF-8 bytes as `\0` and `\xNN`.
  let bsExpr := RustExpr.lit (.byteStr ("hi\x00é"))
  assertStrEq "rust.byteStr_escape"
    (Doc.render (docExpr { uses := [], imported := [] } 0 bsExpr) 100)
    "b\"hi\\0\\xc3\\xa9\""

  -- Nit: struct literal in `if` / `match` head position is wrapped in parens.
  let ifStruct := RustExpr.if_
    (.field (.structLit (RustPath.plain "Cfg") [("flag", some (.lit (.bool true)))] none) "flag")
    (.mk [] none) none
  assertStrEq "rust.if_struct_lit_parens"
    (Doc.render (docExpr { uses := [], imported := [] } 0 ifStruct) 100)
    "if (Cfg { flag: true }.flag) {}"
  let matchStruct := RustExpr.match_
    (.structLit (RustPath.plain "Cfg") [("flag", some (.lit (.bool true)))] none)
    [.mk .wild none (.lit (.int 0 none))]
  assertStrEq "rust.match_struct_lit_parens"
    (Doc.render (docExpr { uses := [], imported := [] } 0 matchStruct) 100)
    "match (Cfg { flag: true }) {\n    _ => 0,\n}"

  -- First-class `const { ... }` blocks: printing (flat, narrow wrap, multi-stmt, empty)
  -- and automatic `use` collection + shadowing safety.
  let emptyConst := RustExpr.constBlock (.mk [] none)
  assertStrEq "rust.constBlock.empty"
    (Doc.render (docExpr { uses := [], imported := [] } 0 emptyConst) 100)
    "const {}"
  let singleConst := RustExpr.constExpr
    (.call (.pathOf (RustPath.plainAssoc "HandleInfo" ["invalid"])) [])
  assertStrEq "rust.constBlock.inline_array_repeat"
    (Doc.render (docExpr { uses := [], imported := [] } 0
      (.arrayRepeat singleConst (.lit (.int 4 none)))) 100)
    "[const { HandleInfo::invalid() }; 4]"
  assertStrEq "rust.constBlock.narrow_wrap"
    (Doc.render (docExpr { uses := [], imported := [] } 0 singleConst) 20)
    "const {\n    HandleInfo::invalid()\n}"
  let constBlockMod : RustModule :=
    { items :=
        [ .fn_
            { vis := .pub
              name := "init_handles"
              retTy := some (.array (RustTy.named (RustPath.ext ["vx_zx"] "HandleInfo")) "4")
              body := .mk
                [ .let_ (.ident "_sz" false) (some RustTy.usize)
                    (.constBlock (.mk
                      [ .let_ (.ident "base" false) none
                          (.pathOf (RustPath.ext ["vx_fidl_wire"] "FIDL_HEADER_SIZE")) ]
                      (some (.binary .add (.var "base") (.lit (.int 8 none)))))) ]
                (some (.arrayRepeat
                  (RustExpr.constExpr (.call (.pathOf (RustPath.extAssoc ["vx_zx"] "HandleInfo" ["invalid"])) []))
                  (.lit (.int 4 none)))) } ] }
  let cbPlan := deriveImportPlan constBlockMod
  assertTrue "rust.constBlock.imports_tail_path"
    (cbPlan.isImported (RustPath.ext ["vx_zx"] "HandleInfo"))
  assertTrue "rust.constBlock.imports_stmt_path"
    (cbPlan.isImported (RustPath.ext ["vx_fidl_wire"] "FIDL_HEADER_SIZE"))
  let cbRendered := renderModule constBlockMod 100
  assertStrEq "rust.constBlock.golden" cbRendered
    (String.intercalate "\n"
      [ "use vx_fidl_wire::FIDL_HEADER_SIZE;",
        "use vx_zx::HandleInfo;",
        "",
        "pub fn init_handles() -> [HandleInfo; 4] {",
        "    let _sz: usize = const {",
        "        let base = FIDL_HEADER_SIZE;",
        "        base + 8",
        "    };",
        "    [const { HandleInfo::invalid() }; 4]",
        "}" ] ++ "\n")
  let constShadowMod : RustModule :=
    { items :=
        [ .struct_ { vis := .pub, name := "HandleInfo", kind := .unit },
          .fn_
            { vis := .pub
              name := "init"
              retTy := some (.array (RustTy.named (RustPath.ext ["vx_zx"] "HandleInfo")) "2")
              body := .mk [] (some (.arrayRepeat
                (RustExpr.constExpr (.call (.pathOf (RustPath.extAssoc ["vx_zx"] "HandleInfo" ["invalid"])) []))
                (.lit (.int 2 none)))) } ] }
  assertEq "rust.constBlock.shadow_no_uses" (deriveImportPlan constShadowMod).uses []
  assertTrue "rust.constBlock.shadow_qualified"
    (containsSubstr (renderModule constShadowMod 100) "[const { vx_zx::HandleInfo::invalid() }; 2]")

/-! ### 4. Lean 4 `Ast` → `Print` Golden Tests -/

private def sampleLeanFile : LeanFile :=
  { headerComment :=
      [ "Generated CodingTable & ProtocolContract for `fidl.examples.routing.echo`.",
        "DO NOT EDIT." ]
    imports :=
      [ { moduleName := "sdk.vx.tcb.fidl.Schema" },
        { moduleName := "sdk.vx.specs.fidl.CodingTable" } ]
    namespaceName := some "FidlGen.Echo"
    decls :=
      [ LeanDecl.mkOpen ["Sdk.Vx.Tcb.Fidl.Schema"],
        .sectionDoc "### Coding Table",
        LeanDecl.mkDef "codingTable"
          (.array [.hex 1, .hex 2, .hex 3, .hex 4])
          (doc := ["Compact coding table words matching `CODING_TABLE`."])
          (ty := some (.app (.ident "Array") [.ident "UInt32"])),
        LeanDecl.mkTheorem "table_denote"
          (LeanTerm.eq
            (.app (.ident "CodingTable.denote") [.ident "codingTable"])
            (.ident "allMethods"))
          LeanTerm.byDecide
          (doc := ["Denotation of `codingTable` matches the trusted FIDL schema."]),
        .sectionDoc "### Declarative Protocol Contract",
        LeanDecl.mkStructure "EchoProtocolContract"
          [ { doc := ["Request validator contract."], name := "validateReq", ty := .ident "Prop" },
            { doc := ["Response validator contract."], name := "validateResp", ty := .ident "Prop" } ]
          (doc := ["Architecture-neutral FIDL contract bundle for `Echo`."])
          (ty := some LeanTerm.prop),
        LeanDecl.mkDef "echoPost"
          (.forall_ [LeanBinder.explicit "n" (.ident "Nat")]
            (.arrow (.binOp "≤" (.ident "n") (.nat 16))
              (LeanTerm.andAll
                [ LeanTerm.eq (.ident "n") (.ident "n"),
                  (.binOp "∗" (.ident "P") (.ident "Q")) ])))
          (binders := [LeanBinder.explicitMany ["P", "Q"] (.ident "Prop")])
          (ty := some LeanTerm.prop),
        LeanDecl.mkTheorem "echo_clean_ok"
          (LeanTerm.eq (.nat 1) (.nat 1))
          (.byTactic ["simp", "rfl"])
          (doc := ["Sample multi-line tactic proof script."]),
        LeanDecl.mkInductive "EchoTag"
          [ { name := "echoString", binders := [LeanBinder.explicit "len" (.ident "Nat")] },
            { name := "unknown" } ]
          (deriving_ := ["BEq", "DecidableEq"]) ] }

private def expectedLean : String :=
  String.intercalate "\n"
    [ "/-",
      "Generated CodingTable & ProtocolContract for `fidl.examples.routing.echo`.",
      "DO NOT EDIT.",
      "-/",
      "import sdk.vx.tcb.fidl.Schema",
      "import sdk.vx.specs.fidl.CodingTable",
      "",
      "namespace FidlGen.Echo",
      "",
      "open Sdk.Vx.Tcb.Fidl.Schema",
      "",
      "/-! ### Coding Table -/",
      "",
      "/-- Compact coding table words matching `CODING_TABLE`. -/",
      "def codingTable : Array UInt32 := #[0x1, 0x2, 0x3, 0x4]",
      "",
      "/-- Denotation of `codingTable` matches the trusted FIDL schema. -/",
      "theorem table_denote : CodingTable.denote codingTable = allMethods := by decide",
      "",
      "/-! ### Declarative Protocol Contract -/",
      "",
      "/-- Architecture-neutral FIDL contract bundle for `Echo`. -/",
      "structure EchoProtocolContract : Prop where",
      "  /-- Request validator contract. -/",
      "  validateReq : Prop",
      "  /-- Response validator contract. -/",
      "  validateResp : Prop",
      "",
      "def echoPost (P Q : Prop) : Prop := ∀ (n : Nat), n ≤ 16 → n = n ∧ P ∗ Q",
      "",
      "/-- Sample multi-line tactic proof script. -/",
      "theorem echo_clean_ok : 1 = 1 := by",
      "  simp",
      "  rfl",
      "",
      "inductive EchoTag where",
      "  | echoString (len : Nat)",
      "  | unknown",
      "  deriving BEq, DecidableEq",
      "",
      "end FidlGen.Echo" ] ++ "\n"

private def testLeanGolden : IO Unit := do
  let rendered := renderFile sampleLeanFile 100
  assertStrEq "lean.golden" rendered expectedLean

  -- Test `sanitizeIdent` including extended Lean 4 keyword set (Review #4).
  assertStrEq "lean.sanitize.keyword" (sanitizeIdent "theorem") "«theorem»"
  assertStrEq "lean.sanitize.extends" (sanitizeIdent "extends") "«extends»"
  assertStrEq "lean.sanitize.opaque" (sanitizeIdent "opaque") "«opaque»"
  assertStrEq "lean.sanitize.calc" (sanitizeIdent "calc") "«calc»"
  assertStrEq "lean.sanitize.axiom" (sanitizeIdent "axiom") "«axiom»"
  assertStrEq "lean.sanitize.suffices" (sanitizeIdent "suffices") "«suffices»"
  assertStrEq "lean.sanitize.nomatch" (sanitizeIdent "nomatch") "«nomatch»"
  assertStrEq "lean.sanitize.nofun" (sanitizeIdent "nofun") "«nofun»"
  assertStrEq "lean.sanitize.omit" (sanitizeIdent "omit") "«omit»"
  assertStrEq "lean.sanitize.include" (sanitizeIdent "include") "«include»"
  assertStrEq "lean.sanitize.digit" (sanitizeIdent "1foo") "«1foo»"
  assertStrEq "lean.sanitize.clean" (sanitizeIdent "echo_msg") "echo_msg"
  assertStrEq "lean.sanitize.empty" (sanitizeIdent "") "«_»"
  assertStrEq "lean.sanitize.underscore" (sanitizeIdent "_") "«_»"
  assertStrEq "lean.sanitize.single_punct" (sanitizeIdent "-") "«_»"

  -- Review #5 & Opus #3074: operator associativity (`=` nonAssoc, `∧` right, `++` left).
  let eqLeft := LeanTerm.binOp "=" (LeanTerm.binOp "=" (.ident "a") (.ident "b")) (.ident "c")
  let eqRight := LeanTerm.binOp "=" (.ident "a") (LeanTerm.binOp "=" (.ident "b") (.ident "c"))
  let andRight := LeanTerm.binOp "∧" (.ident "a") (LeanTerm.binOp "∧" (.ident "b") (.ident "c"))
  let andLeft := LeanTerm.binOp "∧" (LeanTerm.binOp "∧" (.ident "a") (.ident "b")) (.ident "c")
  let appLeft := LeanTerm.binOp "++" (LeanTerm.binOp "++" (.ident "a") (.ident "b")) (.ident "c")
  let appRight := LeanTerm.binOp "++" (.ident "a") (LeanTerm.binOp "++" (.ident "b") (.ident "c"))
  assertStrEq "lean.nonassoc.eq_left" (Doc.render (docTerm defaultOpSpec 0 eqLeft) 100) "(a = b) = c"
  assertStrEq "lean.nonassoc.eq_right" (Doc.render (docTerm defaultOpSpec 0 eqRight) 100) "a = (b = c)"
  assertStrEq "lean.rightassoc.and_right" (Doc.render (docTerm defaultOpSpec 0 andRight) 100) "a ∧ b ∧ c"
  assertStrEq "lean.rightassoc.and_left" (Doc.render (docTerm defaultOpSpec 0 andLeft) 100) "(a ∧ b) ∧ c"
  assertStrEq "lean.leftassoc.append_left" (Doc.render (docTerm defaultOpSpec 0 appLeft) 100) "a ++ b ++ c"
  assertStrEq "lean.leftassoc.append_right" (Doc.render (docTerm defaultOpSpec 0 appRight) 100) "a ++ (b ++ c)"

  -- Review #6: Lean doc comments split embedded `\n` and escape `-/`.
  let docDeclWithNl := LeanDecl.mkDef "d" (.nat 0) (doc := ["first\nsecond -/ third"])
  assertStrEq "lean.doc.multiline_escape" (renderDecl docDeclWithNl 100)
    "/-- first\n    second - / third\n    -/\ndef d := 0"

  -- Custom operator table parameter works cleanly without hardcoding domain notations.
  let customOps (op : String) : OpSpec :=
    if op == "⊕" then { prec := 60, assoc := .left } else defaultOpSpec op
  let customTerm := LeanTerm.binOp "⊕" (LeanTerm.binOp "⊕" (.ident "x") (.ident "y")) (.ident "z")
  assertStrEq "lean.custom_op_table"
    (Doc.render (docTerm customOps 0 customTerm) 100) "x ⊕ y ⊕ z"

  let matchDecl := LeanDecl.mkDef "decodeTag"
    (.match_ (.ident "tag")
      [ .mk "0#32" (.bool true),
        .mk "_" (.bool false) ])
    (binders := [LeanBinder.explicit "tag" (.app (.ident "BitVec") [.nat 32])])
    (ty := some (.ident "Bool"))
  assertStrEq "lean.match" (renderDecl matchDecl 100)
    (String.intercalate "\n"
      [ "def decodeTag (tag : BitVec 32) : Bool :=",
        "  match tag with",
        "  | 0#32 => true",
        "  | _ => false" ])

/-! ### 5. `TargetAbi` Tests -/

private def testTargetAbi : IO Unit := do
  assertTrue "arch.all_wellFormed" (TargetAbi.all.all TargetAbi.isWellFormed)
  assertEq "arch.arm64.ptr" TargetAbi.arm64.ptrBytes 8
  assertEq "arch.arm64.maxRegReturn" TargetAbi.arm64.maxRegReturnBytes 16
  assertEq "arch.arm64.localBudget" TargetAbi.arm64.codegenBudget.maxLocalInsts 80
  assertEq "arch.x86_64.maxRegReturn" TargetAbi.x86_64.maxRegReturnBytes 16
  assertEq "arch.x86_64.regArgs" TargetAbi.x86_64.maxRegArgCount 6
  assertEq "arch.riscv64.maxRegReturn" TargetAbi.riscv64.maxRegReturnBytes 16
  assertEq "arch.riscv64.regArgs" TargetAbi.riscv64.maxRegArgCount 8

  -- Lookup (canonical names, aliases, mixed case, unknown).
  assertEq "arch.ofName.arm64" (TargetAbi.ofName? "arm64") (some TargetAbi.arm64)
  assertEq "arch.ofName.aarch64" (TargetAbi.ofName? "aarch64") (some TargetAbi.arm64)
  assertEq "arch.ofName.ARM64" (TargetAbi.ofName? "ARM64") (some TargetAbi.arm64)
  assertEq "arch.ofName.x86_64" (TargetAbi.ofName? "x86_64") (some TargetAbi.x86_64)
  assertEq "arch.ofName.amd64" (TargetAbi.ofName? "AMD64") (some TargetAbi.x86_64)
  assertEq "arch.ofName.riscv64" (TargetAbi.ofName? "riscv64") (some TargetAbi.riscv64)
  assertEq "arch.ofName.unknown" (TargetAbi.ofName? "mips64") none

  -- Parameterized SRET check via `maxRegReturnBytes`.
  assertEq "arch.usesSret.16_fits" (TargetAbi.arm64.usesSret 16) false
  assertEq "arch.usesSret.17_sret" (TargetAbi.arm64.usesSret 17) true
  let narrowAbi : TargetAbi := { TargetAbi.arm64 with maxRegReturnBytes := 8 }
  assertEq "arch.usesSret.custom_8_fits" (narrowAbi.usesSret 8) false
  assertEq "arch.usesSret.custom_12_sret" (narrowAbi.usesSret 12) true

  -- Parameterized instruction & stack-send budgets.
  assertEq "arch.budget.80_ok" (TargetAbi.arm64.exceedsLocalBudget 80) false
  assertEq "arch.budget.81_over" (TargetAbi.arm64.exceedsLocalBudget 81) true
  assertEq "arch.stackSend.192_ok" (TargetAbi.arm64.fitsStackSend 192) true
  assertEq "arch.stackSend.193_over" (TargetAbi.arm64.fitsStackSend 193) false

end FidlgenCurry.Codegen.Tests

def main : IO Unit := do
  FidlgenCurry.Codegen.Tests.testDoc
  FidlgenCurry.Codegen.Tests.testRustNames
  FidlgenCurry.Codegen.Tests.testRustGoldenAndImports
  FidlgenCurry.Codegen.Tests.testLeanGolden
  FidlgenCurry.Codegen.Tests.testTargetAbi
  IO.println "PASS: fidlgen_curry codegen + TargetAbi unit & golden tests"
