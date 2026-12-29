-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

/-!
# Canonical FIDL Word-Splitting, Case Conversion & Rust/Lean Escaping (`Names`)

Single architecture-neutral source of truth for:
* FIDL identifier word-splitting (`splitWords`, matching `fidlc` / `fidlgen` rules on
  `UpperCamelCase`, acronyms like `HTTPServer` / `IOBuffer` / `GetVMO`, `UPPER_SNAKE_CASE`,
  `dotted.name`, and `kebab-case`),
* Case conversions (`toSnakeCase`, `toPascalCase`, `toLowerCamelCase`, `toScreamingSnakeCase`),
* Rust 2024 keyword escaping (`r#...` and `_`-suffixing for `self`/`Self`/`crate`/`super`),
* Lean 4 keyword & leading-digit guillemet escaping (`escapeLeanIdent`, `leanKeywords`), and
* Canonical crate-prefixed FIDL symbol naming.
-/

namespace FidlgenCurry.Codegen.Rust.Names

/-- Strict and reserved Rust 2024 keywords that are valid as raw identifiers (`r#kw`). -/
def rustKeywords : List String :=
  [ "as", "async", "await", "break", "const", "continue", "dyn", "else", "enum",
    "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match",
    "mod", "move", "mut", "pub", "ref", "return", "static", "struct", "trait",
    "true", "type", "unsafe", "use", "where", "while",
    -- Reserved keywords (including Rust 2024 `gen`)
    "abstract", "become", "box", "do", "final", "macro", "override", "priv",
    "typeof", "unsized", "virtual", "yield", "try", "gen" ]

/-- Rust keywords that CANNOT be escaped with `r#` and must instead be suffixed with `_`. -/
def nonRawRustKeywords : List String :=
  [ "self", "Self", "super", "crate", "_" ]

/-- Unified Lean 4 reserved words, command/tactic keywords, and generated-module reserved
    names that require guillemet escaping (`«...»`) when emitted as Lean identifiers. -/
def leanKeywords : List String :=
  [ "BitVec", "Bool", "Byte", "Detail", "Except", "List", "Nat", "Option", "Prop",
    "Sort", "Type", "Unit", "abbrev", "at", "attribute", "axiom", "begin",
    "builtin_initialize", "by", "calc", "catch", "class", "coinductive",
    "declare_syntax_cat", "decreasing_by", "def", "deriving", "do", "elab",
    "elab_rules", "else", "end", "example", "export", "extending", "extends",
    "false", "finally", "for", "from", "fun", "have", "hide", "hiding", "if",
    "import", "in", "include", "inductive", "infix", "infixl", "infixr",
    "initialize", "instance", "let", "let_fun", "let_rec", "local", "macro",
    "macro_rules", "match", "meta", "mk", "mut", "mutual", "namespace", "nofun",
    "nomatch", "noncomputable", "notation", "omit", "opaque", "open", "partial",
    "postfix", "prefix", "private", "protected", "protocols", "rec",
    "register_simp_attr", "renaming", "repeat", "return", "scoped", "section",
    "set_option", "show", "structure", "suffices", "syntax", "termination_by",
    "then", "theorem", "true", "try", "types", "unless", "unsafe", "universe",
    "universes", "variable", "variables", "where", "with" ]

/-- Extract the unqualified declaration name from a FIDL qualified identifier
    (e.g. `"fidl.examples.routing.echo/Echo"` ↦ `"Echo"`).
    Defined over `List Char` so it reduces definitionally in Lean's kernel (`by decide`). -/
def shortName (qualified : String) : String :=
  String.ofList ((qualified.toList.reverse.takeWhile (· != '/')).reverse)

private inductive PrevKind where
  | sep
  | lowerOrDigit
  | upper
  deriving BEq

/-- Split an arbitrary FIDL/Rust/Lean identifier into canonical lowercase alphanumeric words:
    * non-alphanumeric characters act as word separators,
    * `lowerOrDigit → upper` starts a new word (`EchoString` ↦ `["echo", "string"]`),
    * `upper → upper + lower` splits acronyms cleanly (`HTTPServer` ↦ `["http", "server"]`,
      `IOBuffer` ↦ `["io", "buffer"]`, `GetVMO` ↦ `["get", "vmo"]`). -/
def splitWords (s : String) : List String :=
  let finish (cur : List Char) : List String :=
    if cur.isEmpty then [] else [String.ofList cur.reverse]
  let rec go : List Char → PrevKind → List Char → List String
    | [], _, cur => finish cur
    | c :: rest, prev, cur =>
      if c.isUpper then
        let nextIsLower := match rest with
          | n :: _ => n.isLower
          | [] => false
        let needSplit := prev == .lowerOrDigit || (prev == .upper && nextIsLower)
        if needSplit then
          finish cur ++ go rest .upper [c.toLower]
        else
          go rest .upper (c.toLower :: cur)
      else if c.isAlphanum then
        go rest .lowerOrDigit (c :: cur)
      else
        finish cur ++ go rest .sep []
  go s.toList .sep []

/-- Capitalize the leading character of a single word. -/
private def capitalizeWord (w : String) : String :=
  match w.toList with
  | [] => ""
  | c :: rest => String.ofList (c.toUpper :: rest)

/-- Convert `UpperCamelCase`, acronyms (`HTTPServer`, `IOBuffer`), `UPPER_SNAKE_CASE`,
    `dotted.name`, or `kebab-case` into canonical `snake_case`. -/
def toSnakeCase (s : String) : String :=
  String.intercalate "_" (splitWords s)

/-- Convert `snake_case`, `UPPER_SNAKE_CASE`, `kebab-case`, `dotted.name`, acronyms, or
    `CamelCase` into canonical `PascalCase` (`UpperCamelCase`). -/
def toPascalCase (s : String) : String :=
  String.join ((splitWords s).map capitalizeWord)

/-- Convert an arbitrary identifier into canonical `lowerCamelCase`
    (`HTTPServer` ↦ `httpServer`, `IOBuffer` ↦ `ioBuffer`, `NOT_FOUND` ↦ `notFound`),
    using `fallback` when empty and prefixing `digitPrefix` on a leading digit. -/
def toLowerCamelCase (s : String) (fallback : String := "")
    (digitPrefix : String := "") : String :=
  let raw := match splitWords s with
    | [] => ""
    | w :: ws => w ++ String.join (ws.map capitalizeWord)
  let base := if raw.isEmpty then fallback else raw
  match base.toList.head? with
  | some c => if !digitPrefix.isEmpty && c.isDigit then digitPrefix ++ base else base
  | none => base

/-- Convert an arbitrary identifier to `SCREAMING_SNAKE_CASE`. -/
def toScreamingSnakeCase (s : String) : String :=
  (toSnakeCase s).toUpper

/-- Sanitize an arbitrary identifier into a legal Lean 4 identifier component,
    replacing non-`[A-Za-z0-9_]` characters with `'_'` and guillemet-escaping (`«...»`)
    leading digits and `leanKeywords`. -/
def escapeLeanIdent (s : String) (emptyFallback : String := "«_»") : String :=
  let cleaned := String.ofList (s.toList.map fun c =>
    if c.isAlphanum || c == '_' then c else '_')
  let startsOk := match cleaned.toList.head? with
    | some c => c.isAlpha || c == '_'
    | none => false
  if cleaned.isEmpty then emptyFallback
  else if !startsOk || leanKeywords.contains cleaned then "«" ++ cleaned ++ "»"
  else cleaned

/-- Sanitize a FIDL identifier into a legal Rust `snake_case` identifier:
    * empty inputs fall back to `fallback`,
    * leading digits are prefixed with `digitPrefix` (default `"f_"`),
    * names in `nonRawRustKeywords` or `reserved` get a trailing `"_"`,
    * strict/reserved Rust keywords are escaped with `"r#"`. -/
def escapeIdent (s : String) (reserved : List String := [])
    (fallback : String := "ident") (digitPrefix : String := "f_") : String :=
  let base := toSnakeCase s
  let base := if base.isEmpty then fallback else base
  let base := match base.toList.head? with
    | some c => if c.isDigit then digitPrefix ++ base else base
    | none => base
  if nonRawRustKeywords.contains base || reserved.contains base then
    base ++ "_"
  else if rustKeywords.contains base then
    "r#" ++ base
  else
    base

/-- Sanitize a FIDL struct/table member name into a Rust field identifier. -/
def fieldIdent (name : String) : String :=
  escapeIdent name [] "field"

/-- Sanitize a FIDL server request-variant field name (avoiding `txid`/`responder` clashes). -/
def serverFieldIdent (name : String) : String :=
  escapeIdent name ["txid", "responder"] "field"

/-- Sanitize a FIDL method parameter name for responders, events, and client proxies. -/
def paramIdent (name : String) : String :=
  escapeIdent name ["req_buf", "resp_buf", "scratch", "handles", "txid"] "arg"

/-- Sanitize a FIDL declaration name into a legal Rust `PascalCase` type identifier. -/
def typeIdent (name : String) (fallback : String := "T") : String :=
  let p := toPascalCase (shortName name)
  let p := if p.isEmpty then fallback else p
  let p := match p.toList.head? with
    | some c => if c.isDigit then "T" ++ p else p
    | none => p
  if nonRawRustKeywords.contains p then p ++ "_"
  else if rustKeywords.contains p then "r#" ++ p
  else p

/-- Sanitize a FIDL enum/union/request variant name into a legal Rust `PascalCase` variant identifier. -/
def variantIdent (name : String) : String :=
  let p := toPascalCase name
  let p := if p.isEmpty then "Variant" else p
  let p := match p.toList.head? with
    | some c => if c.isDigit then "V" ++ p else p
    | none => p
  if nonRawRustKeywords.contains p then p ++ "_"
  else if rustKeywords.contains p then "r#" ++ p
  else p

/-- Sanitize a FIDL constant declaration name into a legal Rust `const` identifier,
    preserving valid `UPPER_SNAKE_CASE` names while escaping Rust keywords (`r#...` / `..._`),
    leading digits (`C_...`), and non-identifier characters. -/
def constIdent (name : String) (fallback : String := "CONST") : String :=
  let cleaned := String.ofList ((shortName name).toList.map fun c =>
    if c.isAlphanum || c == '_' then c else '_')
  let base := if cleaned.isEmpty then fallback else cleaned
  let base := match base.toList.head? with
    | some c => if c.isDigit then "C_" ++ base else base
    | none => base
  if nonRawRustKeywords.contains base then base ++ "_"
  else if rustKeywords.contains base then "r#" ++ base
  else base

/-- Crate-prefixed C/Rust symbol name (e.g. `cratePrefixSym "echo_fidl" "validateRequest"`). -/
def cratePrefixSym (crate stem : String) : String :=
  s!"{toSnakeCase crate}_{toSnakeCase stem}"

/-- Canonical method symbol stem `<crate>_<protocol>_<method>`. -/
def methodStem (crate proto method : String) : String :=
  s!"{toSnakeCase crate}_{toSnakeCase (shortName proto)}_{toSnakeCase method}"

/-- Canonical ordinal constant name `<PROTOCOL>_<METHOD>_ORDINAL`. -/
def ordinalConstName (proto method : String) : String :=
  s!"{toScreamingSnakeCase (shortName proto)}_{toScreamingSnakeCase method}_ORDINAL"

/-- Canonical request inline wire-size constant name `<PROTOCOL>_<METHOD>_REQUEST_INLINE_BYTES`. -/
def requestInlineBytesConstName (proto method : String) : String :=
  s!"{toScreamingSnakeCase (shortName proto)}_{toScreamingSnakeCase method}_REQUEST_INLINE_BYTES"

/-- Canonical response inline wire-size constant name `<PROTOCOL>_<METHOD>_RESPONSE_INLINE_BYTES`. -/
def responseInlineBytesConstName (proto method : String) : String :=
  s!"{toScreamingSnakeCase (shortName proto)}_{toScreamingSnakeCase method}_RESPONSE_INLINE_BYTES"

/-- Canonical event inline wire-size constant name `<PROTOCOL>_<METHOD>_EVENT_INLINE_BYTES`. -/
def eventInlineBytesConstName (proto method : String) : String :=
  s!"{toScreamingSnakeCase (shortName proto)}_{toScreamingSnakeCase method}_EVENT_INLINE_BYTES"

/-- Canonical bounded request max wire-size constant name `<PROTOCOL>_<METHOD>_REQUEST_MAX_BYTES`. -/
def requestMaxBytesConstName (proto method : String) : String :=
  s!"{toScreamingSnakeCase (shortName proto)}_{toScreamingSnakeCase method}_REQUEST_MAX_BYTES"

/-- Canonical bounded response max wire-size constant name `<PROTOCOL>_<METHOD>_RESPONSE_MAX_BYTES`. -/
def responseMaxBytesConstName (proto method : String) : String :=
  s!"{toScreamingSnakeCase (shortName proto)}_{toScreamingSnakeCase method}_RESPONSE_MAX_BYTES"

/-- Canonical bounded event max wire-size constant name `<PROTOCOL>_<METHOD>_EVENT_MAX_BYTES`. -/
def eventMaxBytesConstName (proto method : String) : String :=
  s!"{toScreamingSnakeCase (shortName proto)}_{toScreamingSnakeCase method}_EVENT_MAX_BYTES"

/-- Canonical bounded request max known wire-size constant name
    `<PROTOCOL>_<METHOD>_REQUEST_MAX_KNOWN_BYTES` (for payloads with flexible envelopes). -/
def requestMaxKnownBytesConstName (proto method : String) : String :=
  s!"{toScreamingSnakeCase (shortName proto)}_{toScreamingSnakeCase method}_REQUEST_MAX_KNOWN_BYTES"

/-- Canonical bounded response max known wire-size constant name
    `<PROTOCOL>_<METHOD>_RESPONSE_MAX_KNOWN_BYTES` (for payloads with flexible envelopes). -/
def responseMaxKnownBytesConstName (proto method : String) : String :=
  s!"{toScreamingSnakeCase (shortName proto)}_{toScreamingSnakeCase method}_RESPONSE_MAX_KNOWN_BYTES"

/-- Canonical bounded event max known wire-size constant name
    `<PROTOCOL>_<METHOD>_EVENT_MAX_KNOWN_BYTES` (for payloads with flexible envelopes). -/
def eventMaxKnownBytesConstName (proto method : String) : String :=
  s!"{toScreamingSnakeCase (shortName proto)}_{toScreamingSnakeCase method}_EVENT_MAX_KNOWN_BYTES"

/-- Canonical unified Rust crate name for a FIDL library (`"fuchsia.io"` ↦ `"fidl_fuchsia_io"`). -/
def fidlCrateName (libName : String) : String :=
  "fidl_" ++ toSnakeCase libName

/-- Lowercase hexadecimal Rust literal with optional raw type suffix appended directly
    (e.g. `hexLit 42 (some "_u32") = "0x2a_u32"`, `hexLit 42 (some "u32") = "0x2au32"`,
    `hexLit 42 none = "0x2a"`). -/
def hexLit (n : Nat) (suffix : Option String := none) : String :=
  let body := "0x" ++ String.ofList (Nat.toDigits 16 n)
  match suffix with
  | none => body
  | some s => body ++ s

/-! ### Kernel-Checked Unit Tests (`by decide`) -/

theorem rustKeywords_contains_type : rustKeywords.contains "type" = true := by decide
theorem rustKeywords_contains_gen : rustKeywords.contains "gen" = true := by decide
theorem nonRawRustKeywords_contains_self : nonRawRustKeywords.contains "self" = true := by decide

theorem splitWords_acronym_http : splitWords "HTTPServer" = ["http", "server"] := by decide
theorem splitWords_acronym_io : splitWords "IOBuffer" = ["io", "buffer"] := by decide
theorem splitWords_acronym_suffix : splitWords "GetVMO" = ["get", "vmo"] := by decide

theorem toSnakeCase_acronym_http : toSnakeCase "HTTPServer" = "http_server" := by decide
theorem toSnakeCase_acronym_io : toSnakeCase "IOBuffer" = "io_buffer" := by decide
theorem toPascalCase_acronym_http : toPascalCase "HTTPServer" = "HttpServer" := by decide
theorem toPascalCase_acronym_io : toPascalCase "IOBuffer" = "IoBuffer" := by decide
theorem toLowerCamelCase_acronym_http :
    toLowerCamelCase "HTTPServer" "v" "v" = "httpServer" := by decide
theorem toLowerCamelCase_acronym_io :
    toLowerCamelCase "IOBuffer" "v" "v" = "ioBuffer" := by decide
theorem toLowerCamelCase_screaming :
    toLowerCamelCase "NOT_FOUND" "v" "v" = "notFound" := by decide

theorem shortName_qualified : shortName "fuchsia.io/NodeInfo" = "NodeInfo" := by decide
theorem shortName_unqualified : shortName "Echo" = "Echo" := by decide

theorem fieldIdent_leading_digit : fieldIdent "3d" = "f_3d" := by decide
theorem typeIdent_leading_digit : typeIdent "2d" = "T2d" := by decide
theorem variantIdent_leading_digit : variantIdent "2d" = "V2d" := by decide
theorem toLowerCamelCase_leading_digit :
    toLowerCamelCase "2d" "v" "v" = "v2d" := by decide
theorem escapeLeanIdent_leading_digit : escapeLeanIdent "3way" = "«3way»" := by decide
theorem escapeLeanIdent_empty : escapeLeanIdent "" = "«_»" := by decide

theorem fieldIdent_reserved_match : fieldIdent "match" = "r#match" := by decide
theorem fieldIdent_nonraw_self : fieldIdent "self" = "self_" := by decide
theorem constIdent_plain : constIdent "test/MAX_ITEMS" = "MAX_ITEMS" := by decide
theorem constIdent_keyword_type : constIdent "test/type" = "r#type" := by decide
theorem constIdent_nonraw_self : constIdent "test/Self" = "Self_" := by decide
theorem constIdent_underscore : constIdent "test/_" = "__" := by decide
theorem constIdent_leading_digit : constIdent "test/3D" = "C_3D" := by decide
theorem escapeLeanIdent_reserved_open : escapeLeanIdent "open" = "«open»" := by decide
theorem escapeLeanIdent_reserved_prefix : escapeLeanIdent "prefix" = "«prefix»" := by decide
theorem escapeLeanIdent_reserved_repeat : escapeLeanIdent "repeat" = "«repeat»" := by decide
theorem escapeLeanIdent_reserved_types : escapeLeanIdent "types" = "«types»" := by decide
theorem escapeLeanIdent_plain : escapeLeanIdent "echoString" = "echoString" := by decide

end FidlgenCurry.Codegen.Rust.Names
