-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

/-!
# Wadler-Lindig Pretty-Printer (`Doc`)

Total, pure-kernel Wadler-Lindig document algebra for structured code generation
(both Rust and Lean 4 emitters).

Key properties:
* **100% total** (well-founded termination on document tree size -- zero `partial`).
* **`hardline` breaks enclosing `group`s** cleanly (standard Lindig strictness).
* **`flatAlt broken flat`** supports idiomatic `rustfmt`-style trailing commas
  when broken and empty separators when flat.
* **No trailing spaces on blank lines**: indentation is deferred until the first
  non-empty text chunk on a line.
-/

namespace FidlgenCurry.Codegen

/-- Structured pretty-printing document. -/
inductive Doc where
  | empty
  | text (s : String)
  /-- Space `" "` when flattened, newline + current indent when broken. -/
  | line
  /-- Empty `""` when flattened, newline + current indent when broken. -/
  | softline
  /-- Always a newline + current indent; forces any enclosing `group` to break. -/
  | hardline
  /-- Renders `broken` in break mode and `flat` in flat mode. -/
  | flatAlt (broken flat : Doc)
  /-- Increases the indentation level for nested line breaks by `indent` spaces. -/
  | nest (indent : Nat) (d : Doc)
  /-- Concatenation of two documents. -/
  | concat (a b : Doc)
  /-- Attempts to render `d` flat on a single line if it fits within the remaining
      column budget (and contains no `hardline`); otherwise breaks. -/
  | group (d : Doc)
  deriving Repr, BEq, Inhabited

namespace Doc

/-- Smart concatenation eliminating identity `Doc.empty` nodes. -/
def append (a b : Doc) : Doc :=
  match a, b with
  | .empty, d => d
  | d, .empty => d
  | a, b => .concat a b

instance : Append Doc := ⟨Doc.append⟩

/-- Strictly positive structural size measure used to prove total termination
    of `fits` and `best` without `partial` or fuel hacks. -/
def size : Doc → Nat
  | .empty => 1
  | .text _ => 1
  | .line => 1
  | .softline => 1
  | .hardline => 1
  | .flatAlt a b => max a.size b.size + 1
  | .nest _ d => d.size + 1
  | .concat a b => a.size + b.size + 1
  | .group d => d.size + 1

private theorem size_pos (d : Doc) : 0 < d.size := by
  cases d <;> simp [size]

/-- Layout mode for an entry on the Wadler-Lindig rendering stack. -/
private inductive Mode where
  | flat
  | break_
  deriving BEq

private abbrev StackItem := Nat × Mode × Doc

private def stackSize : List StackItem → Nat
  | [] => 0
  | (_, _, d) :: rest => d.size + stackSize rest

/-- Checks whether the remaining stack fits within `avail` columns when the
    current group is flattened (stopping at the first newline or column overflow). -/
private def fits (avail : Int) (stack : List StackItem) : Bool :=
  if avail < 0 then
    false
  else
    match stack with
    | [] => true
    | (_, _, .empty) :: rest => fits avail rest
    | (_, _, .text s) :: rest => fits (avail - Int.ofNat s.length) rest
    | (_, .flat, .line) :: rest => fits (avail - 1) rest
    | (_, .break_, .line) :: _ => true
    | (_, .flat, .softline) :: rest => fits avail rest
    | (_, .break_, .softline) :: _ => true
    | (_, .flat, .hardline) :: _ => false
    | (_, .break_, .hardline) :: _ => true
    | (i, .flat, .flatAlt _ f) :: rest => fits avail ((i, .flat, f) :: rest)
    | (i, .break_, .flatAlt b _) :: rest => fits avail ((i, .break_, b) :: rest)
    | (i, m, .nest j d) :: rest => fits avail ((i + j, m, d) :: rest)
    | (i, m, .concat a b) :: rest => fits avail ((i, m, a) :: (i, m, b) :: rest)
    | (i, m, .group d) :: rest => fits avail ((i, m, d) :: rest)
termination_by stackSize stack
decreasing_by
  all_goals simp [stackSize, size]
  all_goals omega

/-- Repeat `n` ASCII spaces. -/
private def spaces (n : Nat) : String :=
  String.ofList (List.replicate n ' ')

/-- Linear-time Wadler-Lindig layout engine.
    `pendingIndent` defers emitting leading spaces after a newline until non-empty
    text is emitted, ensuring blank lines never contain trailing whitespace. -/
private def best (width : Nat) (col : Nat) (pendingIndent : Option Nat)
    (acc : Array String) (stack : List StackItem) : Array String :=
  match stack with
  | [] => acc
  | (_, _, .empty) :: rest =>
    best width col pendingIndent acc rest
  | (_, _, .text s) :: rest =>
    if s.isEmpty then
      best width col pendingIndent acc rest
    else
      match pendingIndent with
      | some ind =>
        let acc := if ind == 0 then acc.push s else (acc.push (spaces ind)).push s
        best width (ind + s.length) none acc rest
      | none =>
        best width (col + s.length) none (acc.push s) rest
  | (_, .flat, .line) :: rest =>
    match pendingIndent with
    | some ind =>
      let acc := if ind == 0 then acc.push " " else (acc.push (spaces ind)).push " "
      best width (ind + 1) none acc rest
    | none =>
      best width (col + 1) none (acc.push " ") rest
  | (i, .break_, .line) :: rest =>
    best width i (some i) (acc.push "\n") rest
  | (_, .flat, .softline) :: rest =>
    best width col pendingIndent acc rest
  | (i, .break_, .softline) :: rest =>
    best width i (some i) (acc.push "\n") rest
  | (i, _, .hardline) :: rest =>
    best width i (some i) (acc.push "\n") rest
  | (i, .flat, .flatAlt _ f) :: rest =>
    best width col pendingIndent acc ((i, .flat, f) :: rest)
  | (i, .break_, .flatAlt b _) :: rest =>
    best width col pendingIndent acc ((i, .break_, b) :: rest)
  | (i, m, .nest j d) :: rest =>
    best width col pendingIndent acc ((i + j, m, d) :: rest)
  | (i, m, .concat a b) :: rest =>
    best width col pendingIndent acc ((i, m, a) :: (i, m, b) :: rest)
  | (i, _, .group d) :: rest =>
    let effectiveCol := match pendingIndent with | some ind => ind | none => col
    let avail : Int := Int.ofNat width - Int.ofNat effectiveCol
    if fits avail ((i, .flat, d) :: rest) then
      best width col pendingIndent acc ((i, .flat, d) :: rest)
    else
      best width col pendingIndent acc ((i, .break_, d) :: rest)
termination_by stackSize stack
decreasing_by
  all_goals simp [stackSize, size]
  all_goals omega

/-- Render a document to a `String` targeting maximum line width `width` (default `100`). -/
def render (d : Doc) (width : Nat := 100) : String :=
  String.join (best width 0 none #[] [(0, .break_, d)]).toList

/-! ### Common Punctuation & Combinators -/

def space : Doc := .text " "
def comma : Doc := .text ","
def semi : Doc := .text ";"
def colon : Doc := .text ":"
def equals : Doc := .text "="
def lparen : Doc := .text "("
def rparen : Doc := .text ")"
def lbrace : Doc := .text "{"
def rbrace : Doc := .text "}"
def lbracket : Doc := .text "["
def rbracket : Doc := .text "]"
def langle : Doc := .text "<"
def rangle : Doc := .text ">"

/-- Trailing comma emitted only when the enclosing `group` breaks across lines. -/
def trailingComma : Doc := .flatAlt comma .empty

/-- Concatenate a list of documents without any separator. -/
def concatAll (ds : List Doc) : Doc :=
  ds.foldr Doc.append .empty

/-- Concatenate a list of documents separated by `sep`. -/
def sepBy (sep : Doc) : List Doc → Doc
  | [] => .empty
  | [d] => d
  | d :: ds => d ++ sep ++ sepBy sep ds

/-- Separate documents with single spaces (`" "`). -/
def hsep (ds : List Doc) : Doc := sepBy space ds

/-- Separate documents with mandatory newlines (`hardline`). -/
def vsep (ds : List Doc) : Doc := sepBy .hardline ds

/-- Separate non-empty blocks with a blank line (`\n\n`). -/
def blankSep (ds : List Doc) : Doc :=
  sepBy (.hardline ++ .hardline) (ds.filter (fun d => d != .empty))

/-- Separate documents with soft-breaking spaces (`line`), wrapped in a `group`. -/
def sep (ds : List Doc) : Doc := .group (sepBy .line ds)

/-- Separate documents with greedily-filled line breaks (`group line`). -/
def fillSep (ds : List Doc) : Doc := sepBy (.group .line) ds

/-- Enclose `d` between `left` and `right`. -/
def enclose (left right d : Doc) : Doc := left ++ d ++ right

def parens (d : Doc) : Doc := enclose lparen rparen d
def braces (d : Doc) : Doc := enclose lbrace rbrace d
def brackets (d : Doc) : Doc := enclose lbracket rbracket d
def angles (d : Doc) : Doc := enclose langle rangle d

/-- Comma-separated sequence that fits on one line or wraps with indentation `indent`
    and an optional trailing comma when broken. -/
def commaSep (ds : List Doc) (indent : Nat := 4) (trailing : Bool := true) : Doc :=
  match ds with
  | [] => .empty
  | _ =>
    let body := sepBy (comma ++ .line) ds
    let tail := if trailing then trailingComma else .empty
    .group (.nest indent (.softline ++ body ++ tail) ++ .softline)

/-- Delimited comma-separated list (e.g. `(a, b, c)` or `[1, 2, 3]`) that stays flat
    when it fits and indents cleanly with a trailing comma when broken. -/
def encloseSep (left right : Doc) (ds : List Doc) (indent : Nat := 4)
    (trailing : Bool := true) : Doc :=
  match ds with
  | [] => left ++ right
  | _ => left ++ commaSep ds indent trailing ++ right

/-- Indented `{ ... }` block (empty blocks render as `{}`). -/
def braceBlock (body : List Doc) (indent : Nat := 4) : Doc :=
  match body with
  | [] => .text "{}"
  | _ => lbrace ++ .nest indent (.hardline ++ vsep body) ++ .hardline ++ rbrace

/-- Prefix each line of `lines` with `prefixStr` (splitting embedded newlines and
    omitting trailing space for empty lines). -/
def commentLines (prefixStr : String) (lines : List String) : List Doc :=
  (lines.flatMap (fun s => s.splitOn "\n")).map (fun l =>
    if l.isEmpty then .text prefixStr else .text (prefixStr ++ " " ++ l))

/-! ### Algebraic Laws -/

theorem append_empty_left (d : Doc) : Doc.append .empty d = d := by
  cases d <;> rfl

theorem append_empty_right (d : Doc) : Doc.append d .empty = d := by
  cases d <;> rfl

theorem render_empty (w : Nat) : render .empty w = "" := by
  simp [render, best]

theorem render_text (s : String) (w : Nat) : render (.text s) w = s := by
  unfold render best
  split
  · rename_i h
    have hs : s = "" := String.isEmpty_iff.mp h
    simp [best, hs]
  · simp [best]

end Doc

end FidlgenCurry.Codegen
