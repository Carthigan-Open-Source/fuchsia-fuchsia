/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Emitter for build-time kernel-checked FIDL IR-conformance proof modules
(`role = "proof"` tooling).

For a generated declarative schema module `NS` (emitted by `EmitSchema`), the
emitted companion module `NS.IrConformance` embeds the parsed
`Sdk.Vx.Tcb.Fidl.Ir.IrLibraryDecl` (whose byte-for-byte agreement with the raw
vendored `*.fidl.json` + `--dep-ir` inputs is independently checked by
`verify_ir_literal.py` using Python's stdlib `json` parser) and proves with pure
term-mode kernel definitional equality (`rfl`, zero tactics, pure kernel axioms)
that EVERY generated `FidlProtocol`, `FidlType`, and recursive `FidlTypeEnv`
in `NS` matches `irLibrary` under `Sdk.Vx.Tcb.Fidl.Ir`:

* `proto_<P>_matches_ir : FidlProtocolMatchesIr irLibrary irProto_<P> <NS>.<P>`
* `type_<T>_matches_ir : FidlNamedTypeMatchesIr irLibrary "<qual>" <NS>.<T>`
* `library_matches_ir : FidlLibraryMatchesIr irLibrary <NS>.protocols <NS>.types <typeEnv>`
* `ir_conformance_ok` : fixed-name conjunction audited by `lean_proof_axiom_test`.

Fail-closed: returns `Except String String` with zero silent defaults on unknown
primitive subtypes, invalid enum/bits literals, or unsupported openness values.
-/
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.schema.Common
import tools.fidl.fidlgen_curry.schema.Schema
import tools.fidl.fidlgen_curry.schema.IrConformanceHelpers
import sdk.vx.tcb.fidl.Schema
import sdk.vx.tcb.fidl.Ir

namespace FidlgenCurry.EmitIrConformance

open FidlgenCurry.Ir
open FidlgenCurry.Arch
open FidlgenCurry.EmitCommon
open FidlgenCurry.EmitSchema
open Sdk.Vx.Tcb.Fidl.Schema

/-! ### Fail-Closed Rendering of `FidlgenCurry.Ir` into `Sdk.Vx.Tcb.Fidl.Ir` Literals -/

private def irPrimLit (subtype : String) : Except String String := do
  let p ← FidlgenCurry.Lower.lowerPrim subtype
  pure (primLit p)

private def irOpennessLit (s : String) : Except String String :=
  (FidlgenCurry.Lower.lowerOpenness s).map opennessLit

private def irTypeLit (lib : IrLibrary) : Nat → FidlgenCurry.Ir.IrType → Except String String
  | 0, _ => .error "IR type nesting exceeded emitFuel"
  | fuel + 1, t =>
    match t with
    | .primitive s _ => do
      let p ← irPrimLit s
      pure s!"(.prim {p})"
    | .string maxLen nullable _ =>
      pure s!"(.string {leanOptNat maxLen} {leanBool nullable})"
    | .vector elem maxLen nullable _ => do
      let e ← irTypeLit lib fuel elem
      pure s!"(.vector {e} {leanOptNat maxLen} {leanBool nullable})"
    | .array elem count _ => do
      let e ← irTypeLit lib fuel elem
      pure s!"(.array {e} {count})"
    | .identifier name nullable _ =>
      pure s!"(.identifier {leanStr name} {leanBool nullable})"
    | .handle _ objType rights nullable _ =>
      pure s!"(.handle \{ objType := {objType}#32, rights := {leanBv 32 rights}, nullable := {leanBool nullable} })"
    | .endpoint role proto nullable _ =>
      let tr := lib.endpointTransport proto
      if tr == "Channel" then
        pure s!"(.endpoint {leanStr role} {leanStr proto} {leanBool nullable})"
      else
        pure s!"(.endpoint {leanStr role} {leanStr proto} {leanBool nullable} {leanStr tr})"
    | .internal s _ =>
      pure s!"(.internal {leanStr s})"

private def optIrTypeLit (lib : IrLibrary) : Option FidlgenCurry.Ir.IrType → Except String String
  | none => .ok "none"
  | some t => do
    let s ← irTypeLit lib emitFuel t
    pure s!"(some {s})"

private def irStructLit (lib : IrLibrary) (s : IrStruct) : Except String String := do
  let ms ← FidlgenCurry.Lower.mapE (fun m => do
    let ty ← irTypeLit lib emitFuel m.type
    pure s!"\{ name := {leanStr m.name}, ty := {ty}, offset := {m.fieldShape.offset} }") s.members
  pure s!"\{ name := {leanStr s.name}, size := {s.shape.inlineSize}, members := {listLit (some 2) ms}, isResource := {leanBool s.resource} }"

private def irTableLit (lib : IrLibrary) (t : IrTable) : Except String String := do
  let ms ← FidlgenCurry.Lower.mapE (fun m => do
    let ty ← irTypeLit lib emitFuel m.type
    pure s!"\{ ordinal := {m.ordinal}, name := {leanStr m.name}, ty := {ty} }") t.members
  pure s!"\{ name := {leanStr t.name}, members := {listLit (some 2) ms}, isResource := {leanBool t.resource} }"

private def irUnionLit (lib : IrLibrary) (u : IrUnion) : Except String String := do
  let ms ← FidlgenCurry.Lower.mapE (fun m => do
    let ty ← irTypeLit lib emitFuel m.type
    pure s!"\{ ordinal := {m.ordinal}#64, name := {leanStr m.name}, ty := {ty} }") u.members
  pure s!"\{ name := {leanStr u.name}, members := {listLit (some 2) ms}, strict := {leanBool u.strict}, isResource := {leanBool u.resource} }"

private def irEnumLit (e : IrEnum) : Except String String := do
  let p ← FidlgenCurry.Lower.lowerPrim e.subtype
  let _ ← FidlgenCurry.Lower.enumMemberRawVals p e.members
  let ms ← FidlgenCurry.Lower.mapE (fun m => do
    let raw ← FidlgenCurry.Lower.parseEnumRaw p m.value
    pure s!"({leanStr m.name}, {raw})") e.members
  pure s!"\{ name := {leanStr e.name}, subtype := {primLit p}, strict := {leanBool e.strict}, members := [{String.intercalate ", " ms}] }"

private def irBitsLit (b : IrBits) : Except String String := do
  let p ← FidlgenCurry.Lower.lowerPrim b.subtype
  let _ ← FidlgenCurry.Lower.validateBitsMembers p b.mask b.members
  let ms ← FidlgenCurry.Lower.mapE (fun m => do
    let raw ← FidlgenCurry.Lower.parseBitsRaw p m.value
    pure s!"({leanStr m.name}, {raw})") b.members
  pure s!"\{ name := {leanStr b.name}, subtype := {primLit p}, strict := {leanBool b.strict}, mask := {hex b.mask}, members := [{String.intercalate ", " ms}] }"

private def irMethodLit (lib : IrLibrary) (m : IrMethod) : Except String String := do
  let req ← optIrTypeLit lib m.requestPayload
  let resp ← optIrTypeLit lib m.responsePayload
  pure (
    s!"\{\n" ++
    s!"    name := {leanStr m.name}\n" ++
    s!"    ordinal := {leanBv 64 m.ordinal}\n" ++
    s!"    strict := {leanBool m.strict}\n" ++
    s!"    hasRequest := {leanBool m.hasRequest}\n" ++
    s!"    hasResponse := {leanBool m.hasResponse}\n" ++
    s!"    requestPayload := {req}\n" ++
    s!"    responsePayload := {resp}\n" ++
    "  }"
  )

private def irProtoLit (lib : IrLibrary) (p : IrProtocol) : Except String String := do
  let openLit ← irOpennessLit p.openness
  let ms ← FidlgenCurry.Lower.mapE (irMethodLit lib) p.methods
  let trLine :=
    if p.protocolTransport == "Channel" then ""
    else s!"  protocolTransport := {leanStr p.protocolTransport}\n"
  pure (
    s!"\{\n" ++
    s!"  name := {leanStr p.name}\n" ++
    s!"  openness := {openLit}\n" ++
    trLine ++
    s!"  methods := {listLit (some 1) ms}\n" ++
    "}"
  )

/-! ### Transitive External Dependency Collection -/

private def typeIdentRefs : Nat → FidlgenCurry.Ir.IrType → List String
  | 0, _ => []
  | fuel + 1, t =>
    match t with
    | .identifier name _ _ => [name]
    | .vector elem _ _ _ => typeIdentRefs fuel elem
    | .array elem _ _ => typeIdentRefs fuel elem
    | _ => []

private def dedupStrs : List String → List String → List String
  | [], _ => []
  | x :: xs, seen =>
    if seen.contains x then dedupStrs xs seen
    else x :: dedupStrs xs (x :: seen)

structure ExternalDeps where
  depStructs : List IrStruct := []
  depTables : List IrTable := []
  depUnions : List IrUnion := []
  depEnums : List IrEnum := []
  depBits : List IrBits := []
  externalProtocols : List String := []

/-- Collect transitively reachable external dependency declarations for `lib`,
    failing closed with `Except.error` if the dependency closure exhausts `fuel`. -/
def collectExternalDeps (lib : IrLibrary) (fuel : Nat := emitFuel) :
    Except String ExternalDeps := do
  let seedTypes : List FidlgenCurry.Ir.IrType :=
    lib.structs.flatMap (fun s => s.members.map (·.type)) ++
    lib.tables.flatMap (fun t => t.members.map (·.type)) ++
    lib.unions.flatMap (fun u => u.members.map (·.type)) ++
    lib.protocols.flatMap (fun p => p.methods.flatMap (fun m =>
      m.requestPayload.toList ++ m.responsePayload.toList))
  let seeds := dedupStrs (seedTypes.flatMap (typeIdentRefs emitFuel)) []
  let stepOnce (names : List String) : List String :=
    names.flatMap fun n =>
      match lib.lookup n with
      | some (.struct s) => s.members.flatMap (fun m => typeIdentRefs emitFuel m.type)
      | some (.table t) => t.members.flatMap (fun m => typeIdentRefs emitFuel m.type)
      | some (.union u) => u.members.flatMap (fun m => typeIdentRefs emitFuel m.type)
      | _ => []
  let rec closure : Nat → List String → Except String (List String)
    | 0, _ => .error s!"library '{lib.name}': external dependency closure exceeded fuel"
    | rem + 1, acc =>
      let fresh := (stepOnce acc).filter (fun n => !acc.contains n)
      if fresh.isEmpty then .ok acc
      else closure rem (acc ++ dedupStrs fresh [])
  let reachable ←
    if seeds.isEmpty then .ok []
    else closure fuel seeds
  return reachable.foldl (fun acc n =>
    match lib.lookupLocal n with
    | some _ => acc
    | none =>
      match lib.lookup n with
      | some (.struct s) => { acc with depStructs := acc.depStructs ++ [s] }
      | some (.table t) => { acc with depTables := acc.depTables ++ [t] }
      | some (.union u) => { acc with depUnions := acc.depUnions ++ [u] }
      | some (.enum e) => { acc with depEnums := acc.depEnums ++ [e] }
      | some (.bits b) => { acc with depBits := acc.depBits ++ [b] }
      | some (.protocol _) => { acc with externalProtocols := acc.externalProtocols ++ [n] }
      | none => acc) {}

/-! ### Module Emission -/

private def irProtoDefName (qualified : String) : String :=
  leanIdent ("irProto_" ++ short qualified)

private def protoThmName (qualified : String) : String :=
  leanIdent ("proto_" ++ short qualified ++ "_matches_ir")

private def typeThmName (qualified : String) : String :=
  leanIdent ("type_" ++ short qualified ++ "_matches_ir")

/-- Split a list into contiguous chunks of at most `n` elements (`n ≥ 1`). -/
private def chunksOf (n : Nat) (xs : List α) : List (List α) :=
  let k := Nat.max 1 n
  let rec go : Nat → List α → List (List α)
    | 0, _ => []
    | _, [] => []
    | fuel + 1, ys => ys.take k :: go fuel (ys.drop k)
  go xs.length xs

/-- Exported Lean symbol names declared in the emitted `IrConformance.lean` module. -/
def exportedSymbols (ns : String) (protos : List FidlProtocol)
    (types : List (String × FidlType)) : List String :=
  let irNs := ns ++ ".IrConformance"
  [s!"{irNs}.irLibrary", s!"{irNs}.library_matches_ir", s!"{irNs}.ir_conformance_ok"] ++
  protos.map (fun p => s!"{irNs}.{protoThmName p.name}") ++
  types.map (fun (n, _) => s!"{irNs}.{typeThmName n}")

/-- Declaration-count threshold above which `emitIrConformanceModule` switches
    from direct `rfl` to the proof-side segment-tree and stepwise lowering path. -/
def fastProofThreshold : Nat := 48

/-! ### Total Helpers for the Fast Proof Path -/

private def bltBytesStr : List UInt8 → List UInt8 → Bool
  | [], [] => false
  | [], _ :: _ => true
  | _ :: _, [] => false
  | a :: as, b :: bs =>
    if a.toNat == b.toNat then bltBytesStr as bs else a.toNat < b.toNat

private def bltStr (a b : String) : Bool :=
  bltBytesStr a.toByteArray.data.toList b.toByteArray.data.toList

private def mergeSortedStr : Nat → List String → List String → List String
  | 0, xs, ys => xs ++ ys
  | _, [], ys => ys
  | _, xs, [] => xs
  | fuel + 1, x :: xs, y :: ys =>
    if bltStr x y then x :: mergeSortedStr fuel xs (y :: ys)
    else if x == y then x :: mergeSortedStr fuel xs ys
    else y :: mergeSortedStr fuel (x :: xs) ys

private def splitHalfStr : List String → List String × List String
  | [] => ([], [])
  | [x] => ([x], [])
  | x :: y :: rest =>
    let (l, r) := splitHalfStr rest
    (x :: l, y :: r)

private def sortDedupStrAux : Nat → List String → List String
  | 0, xs => xs
  | _, [] => []
  | _, [x] => [x]
  | fuel + 1, xs =>
    let (l, r) := splitHalfStr xs
    let sl := sortDedupStrAux fuel l
    let sr := sortDedupStrAux fuel r
    mergeSortedStr (sl.length + sr.length) sl sr

private def sortDedupStr (xs : List String) : List String :=
  sortDedupStrAux xs.length xs

private def isStrictlySortedStr : List String → Bool
  | [] => true
  | [_] => true
  | a :: b :: rest => bltStr a b && isStrictlySortedStr (b :: rest)

private def allDistinctStr (xs : List String) : Bool :=
  let s := sortDedupStr xs
  s.length == xs.length && isStrictlySortedStr s

private def maximalAscRunsAux (start : Nat) (prev : String) (idx : Nat) :
    List String → List (Nat × Nat)
  | [] => [(start, idx)]
  | x :: xs =>
    if bltStr prev x then maximalAscRunsAux start x (idx + 1) xs
    else (start, idx) :: maximalAscRunsAux idx x (idx + 1) xs

private def maximalAscRuns : List String → List (Nat × Nat)
  | [] => []
  | first :: rest => maximalAscRunsAux 0 first 1 rest

private def rankOfAux (arr : Array String) (target : String) : Nat → Nat → Nat → Option Nat
  | 0, _, _ => none
  | fuel + 1, lo, hi =>
    if lo ≥ hi then none
    else
      let mid := (lo + hi) / 2
      match arr[mid]? with
      | none => none
      | some v =>
        if v == target then some mid
        else if bltStr target v then rankOfAux arr target fuel lo mid
        else rankOfAux arr target fuel (mid + 1) hi

private def rankOf (arr : Array String) (target : String) : Option Nat :=
  rankOfAux arr target (arr.size + 1) 0 arr.size

private def mapOptE (f : α → Option β) : List α → Option (List β)
  | [] => some []
  | x :: xs =>
    match f x with
    | none => none
    | some y =>
      match mapOptE f xs with
      | none => none
      | some ys => some (y :: ys)

private def typeEndpointTargets : Nat → FidlgenCurry.Ir.IrType → List String
  | 0, _ => []
  | fuel + 1, t =>
    match t with
    | .endpoint _ proto _ _ => [proto]
    | .vector elem _ _ _ => typeEndpointTargets fuel elem
    | .array elem _ _ => typeEndpointTargets fuel elem
    | _ => []

private def sltProj (i : Nat) : String :=
  let c := i / 16
  let k := i % 16
  s!"_irc_sltc_{c}" ++ String.intercalate "" (List.replicate k ".2") ++ ".1"

private def emitOSegTree (allNames : Array String) :
    Nat → Nat → Nat → Array String → Array String
  | 0, _, _, acc => acc
  | fuel + 1, l, r, acc =>
    if r ≤ l + 1 then acc
    else
      let m := (l + r) / 2
      let acc := emitOSegTree allNames fuel l m acc
      let acc := emitOSegTree allNames fuel m r acc
      let leftExpr :=
        if m == l + 1 then s!"(_irc_OSeg.edge {sltProj l})" else s!"_irc_os_{l}_{m}"
      let rightExpr :=
        if r == m + 1 then s!"(_irc_OSeg.edge {sltProj m})" else s!"_irc_os_{m}_{r}"
      let lo := allNames.getD l ""
      let hi := allNames.getD r ""
      acc.push (
        s!"private theorem _irc_os_{l}_{r} : _irc_OSeg {leanStr lo} {leanStr hi} :=\n" ++
        s!"  _irc_OSeg.trans {leftExpr} {rightExpr}"
      )

private def queryOSeg : Nat → Nat → Nat → Nat → Nat → Option (List String)
  | 0, _, _, _, _ => none
  | fuel + 1, l, r, ql, qr =>
    if ql ≥ qr then some []
    else if ql == l && qr == r then
      if r == l + 1 then some [s!"(_irc_OSeg.edge {sltProj l})"]
      else some [s!"_irc_os_{l}_{r}"]
    else
      let m := (l + r) / 2
      do
        let left ← if ql < m then queryOSeg fuel l m ql (Nat.min qr m) else some []
        let right ← if qr > m then queryOSeg fuel m r (Nat.max ql m) qr else some []
        some (left ++ right)

private def proveSlt (numNames : Nat) (i j : Nat) : Option String :=
  if !(i < j && j < numNames) then none
  else do
    let parts ← queryOSeg (numNames + 1) 0 (numNames - 1) i j
    match parts with
    | [] => none
    | p :: ps =>
      let chain := ps.foldl (fun acc x => s!"(_irc_OSeg.trans {acc} {x})") p
      some s!"(_irc_OSeg.toSlt {chain})"

private structure SecInfo where
  pfx : String
  tailPfx : String
  elemTy : String
  listExpr : String
  keyExpr : String
  names : Array String
  ranks : Array Nat
  runs : Array (Nat × Nat)

private def dsegNode (sec : SecInfo) (l r : Nat) : String :=
  if r == l + 1 then
    s!"(@_irc_DSeg.one _ ({sec.keyExpr}) (_irc_{sec.tailPfx}t_{l}.head (List.cons_ne_nil _ _)) _irc_{sec.tailPfx}t_{l + 1})"
  else
    s!"_irc_{sec.pfx}d_{l}_{r}"

private def emitDSegRun (numNames : Nat) (sec : SecInfo) :
    Nat → Nat → Nat → Array String → Option (Array String)
  | 0, _, _, _ => none
  | fuel + 1, l, r, acc =>
    if r ≤ l + 1 then some acc
    else
      let m := (l + r) / 2
      do
        let acc ← emitDSegRun numNames sec fuel l m acc
        let acc ← emitDSegRun numNames sec fuel m r acc
        let rPrev ← sec.ranks[m - 1]?
        let rMid ← sec.ranks[m]?
        let hlt ← proveSlt numNames rPrev rMid
        let loName ← sec.names[l]?
        let hiName ← sec.names[r - 1]?
        some (acc.push (
          s!"private theorem _irc_{sec.pfx}d_{l}_{r} :\n" ++
          s!"    _irc_DSeg ({sec.keyExpr}) _irc_{sec.tailPfx}t_{l} _irc_{sec.tailPfx}t_{r} {leanStr loName} {leanStr hiName} :=\n" ++
          s!"  _irc_DSeg.cat {dsegNode sec l m} {dsegNode sec m r} {hlt}"
        ))

private def chainEqTrans : List String → Option String
  | [] => none
  | s :: ss => some (ss.foldl (fun acc x => s!"(Eq.trans {acc} {x})") s)

private def queryDSegSkip (numNames : Nat) (sec : SecInfo) :
    Nat → Nat → Nat → Nat → Option (List String)
  | 0, _, _, _ => none
  | fuel + 1, l, r, qk =>
    if l ≥ r then some []
    else do
      let rLo ← sec.ranks[l]?
      let rHi ← sec.ranks[r - 1]?
      if qk < rLo then do
        let h ← proveSlt numNames qk rLo
        some [s!"(_irc_DSeg.skip_lt {dsegNode sec l r} {h})"]
      else if rHi < qk then do
        let h ← proveSlt numNames rHi qk
        some [s!"(_irc_DSeg.skip_gt {dsegNode sec l r} {h})"]
      else if r ≤ l + 1 then
        none
      else
        let m := (l + r) / 2
        let left ← queryDSegSkip numNames sec fuel l m qk
        let right ← queryDSegSkip numNames sec fuel m r qk
        some (left ++ right)

private def queryDSegSkipPrefix (numNames : Nat) (sec : SecInfo) :
    Nat → Nat → Nat → Nat → Nat → Nat → Option (List String)
  | 0, _, _, _, _, _ => none
  | fuel + 1, l, r, ql, qr, qk =>
    if ql ≥ qr then some []
    else if ql == l && qr == r then do
      let rHi ← sec.ranks[r - 1]?
      let h ← proveSlt numNames rHi qk
      some [s!"(_irc_DSeg.skip_gt {dsegNode sec l r} {h})"]
    else
      let m := (l + r) / 2
      do
        let left ←
          if ql < m then queryDSegSkipPrefix numNames sec fuel l m ql (Nat.min qr m) qk
          else some []
        let right ←
          if qr > m then queryDSegSkipPrefix numNames sec fuel m r (Nat.max ql m) qr qk
          else some []
        some (left ++ right)

private def proveFindNone (numNames : Nat) (sec : SecInfo) (qk : Nat) : Option String := do
  if sec.names.isEmpty then
    return "rfl"
  let mut steps : Array String := #[]
  for (rl, rr) in sec.runs do
    let s ← queryDSegSkip numNames sec (rr - rl + 1) rl rr qk
    steps := steps ++ s.toArray
  steps := steps.push "rfl"
  chainEqTrans steps.toList

private def proveFindSome (numNames : Nat) (sec : SecInfo) (idx qk : Nat) : Option String := do
  let mut steps : Array String := #[]
  let mut foundRun := false
  for (rl, rr) in sec.runs do
    if rr ≤ idx then
      let s ← queryDSegSkip numNames sec (rr - rl + 1) rl rr qk
      steps := steps ++ s.toArray
    else if rl ≤ idx && idx < rr then
      if rl < idx then
        let s ← queryDSegSkipPrefix numNames sec (rr - rl + 1) rl rr rl idx qk
        steps := steps ++ s.toArray
      steps := steps.push
        s!"(@_irc_find_hit _ ({sec.keyExpr}) (_irc_{sec.tailPfx}t_{idx}.head (List.cons_ne_nil _ _)) _irc_{sec.tailPfx}t_{idx + 1})"
      foundRun := true
  if !foundRun then none
  else chainEqTrans steps.toList

private def buildSecInfo (allNames : Array String)
    (pfx tailPfx elemTy listExpr keyExpr : String) (names : List String)
    (requireSingleRun : Bool) : Option SecInfo := do
  let arr := names.toArray
  let ranksList ← mapOptE (rankOf allNames) names
  let runs := maximalAscRuns names
  if requireSingleRun && runs.length > 1 then
    none
  else
    some {
      pfx, tailPfx, elemTy, listExpr, keyExpr,
      names := arr,
      ranks := ranksList.toArray,
      runs := runs.toArray,
    }

private def proveContainsFalse (allNames : Array String) : List String → String → Option String
  | [], _ => some "(_irc_contains_nil _)"
  | a :: as, x => do
    let ra ← rankOf allNames a
    let rx ← rankOf allNames x
    let hne ←
      if rx < ra then do
        let h ← proveSlt allNames.size rx ra
        some s!"(_irc_beq_false_of_slt {h})"
      else if ra < rx then do
        let h ← proveSlt allNames.size ra rx
        some s!"(_irc_beq_false_of_sgt {h})"
      else
        none
    let htail ← proveContainsFalse allNames as x
    some s!"(_irc_contains_cons_miss {hne} {htail})"

private def proveContainsTrue : List String → String → Option String
  | [], _ => none
  | a :: as, x =>
    if a == x then some "(_irc_contains_cons_hit _ _)"
    else do
      let htail ← proveContainsTrue as x
      some s!"(_irc_contains_cons_tail {htail})"

private def buildMapOk : List String → String
  | [] => "_irc_MapOk.nil"
  | h :: hs => s!"(_irc_MapOk.cons {h} {buildMapOk hs})"

private def strListLit (xs : List String) : String :=
  "[" ++ String.intercalate ", " (xs.map leanStr) ++ "]"

private structure FastCtx where
  lib : IrLibrary
  allNames : Array String
  secProtos : SecInfo
  secUo : SecInfo
  secDuo : SecInfo
  declAt : Array (Option (Nat × Nat))
  localTypeThmAt : Array (Option String)
  uoIdxAt : Array (Option (Bool × Nat))
  structs : Array IrStruct
  tables : Array IrTable
  unions : Array IrUnion
  protos : Array IrProtocol
  depStructs : Array IrStruct
  depTables : Array IrTable
  depUnions : Array IrUnion

private def proveIrTypeStep (ctx : FastCtx)
    (onIdentInline onIdentOol : String → Bool → Option String) :
    Nat → FidlgenCurry.Ir.IrType → Option String
  | 0, _ => none
  | fuel + 1, t =>
    match t with
    | .primitive _ _ => some "rfl"
    | .string _ _ _ => some "rfl"
    | .handle _ _ _ _ _ => some "rfl"
    | .internal s _ => if s == "framework_error" then some "rfl" else none
    | .vector elem _ _ _ => do
      let he ← proveIrTypeStep ctx onIdentOol onIdentOol fuel elem
      some s!"(_irc_step_vector {he})"
    | .array elem count _ =>
      if count == 0 then none
      else do
        let he ← proveIrTypeStep ctx onIdentInline onIdentOol fuel elem
        some s!"(_irc_step_array rfl {he})"
    | .endpoint role proto _ _ =>
      if !(role == "client" || role == "server") || ctx.lib.endpointTransport proto != "Channel" then
        none
      else do
        let rk ← rankOf ctx.allNames proto
        match ctx.declAt.getD rk none with
        | some (5, pIdx) =>
          let p ← ctx.protos[pIdx]?
          if p.protocolTransport != "Channel" then none
          else do
            let hp ← proveFindSome ctx.allNames.size ctx.secProtos pIdx rk
            some s!"(_irc_step_endpoint_local {hp} rfl)"
        | _ =>
          let hp ← proveFindNone ctx.allNames.size ctx.secProtos rk
          some s!"(_irc_step_endpoint_ext {hp} rfl)"
    | .identifier name nullable _ => do
      let hi ← onIdentInline name nullable
      some s!"(_irc_step_ident {hi})"

private def proveIdent (ctx : FastCtx) :
    Nat → List String → List String → String → Bool → Option String
  | 0, _, _, _, _ => none
  | k + 1, vis, inl, name, nullable => do
    let rk ← rankOf ctx.allNames name
    let (secIdx, idx) ← ctx.declAt.getD rk none
    let lk := s!"_irc_lk_{rk}"
    let proveStruct (s : IrStruct) : Option String :=
      if vis.contains name then do
        let hvis ← proveContainsTrue vis name
        if nullable then
          some s!"(_irc_step_struct_rec_box {lk} {hvis})"
        else do
          let hinl ← proveContainsFalse ctx.allNames inl name
          some s!"(_irc_step_struct_rec_nonnull {lk} {hvis} {hinl})"
      else do
        let hvis ← proveContainsFalse ctx.allNames vis name
        let vis' := name :: vis
        let inl' := if nullable then [name] else name :: inl
        let ms ← mapOptE (fun m => do
          let hm ← proveIrTypeStep ctx
            (proveIdent ctx k vis' inl')
            (proveIdent ctx k vis' [])
            emitFuel m.type
          some s!"(_irc_opt_map_some {hm})") s.members
        some s!"(_irc_step_struct {lk} {hvis} {buildMapOk ms} rfl rfl)"
    let proveTable (tb : IrTable) : Option String :=
      if nullable then none
      else if vis.contains name then do
        let hvis ← proveContainsTrue vis name
        some s!"(_irc_step_table_rec {lk} {hvis})"
      else do
        let hvis ← proveContainsFalse ctx.allNames vis name
        let onOol := proveIdent ctx k (name :: vis) []
        let ms ← mapOptE (fun m => do
          let hm ← proveIrTypeStep ctx onOol onOol emitFuel m.type
          some s!"(_irc_opt_map_some {hm})") tb.members
        some s!"(_irc_step_table {lk} {hvis} {buildMapOk ms} rfl rfl)"
    let proveUnion (u : IrUnion) : Option String :=
      if vis.contains name then do
        let hvis ← proveContainsTrue vis name
        some s!"(_irc_step_union_rec {lk} {hvis})"
      else do
        let hvis ← proveContainsFalse ctx.allNames vis name
        let onOol := proveIdent ctx k (name :: vis) []
        let ms ← mapOptE (fun m => do
          let hm ← proveIrTypeStep ctx onOol onOol emitFuel m.type
          some s!"(_irc_opt_map_some {hm})") u.members
        some s!"(_irc_step_union {lk} {hvis} {buildMapOk ms} rfl rfl)"
    match secIdx with
    | 0 => proveStruct (← ctx.structs[idx]?)
    | 6 => proveStruct (← ctx.depStructs[idx]?)
    | 1 => proveTable (← ctx.tables[idx]?)
    | 7 => proveTable (← ctx.depTables[idx]?)
    | 2 => proveUnion (← ctx.unions[idx]?)
    | 8 => proveUnion (← ctx.depUnions[idx]?)
    | 3 | 9 =>
      if nullable then none else some s!"(_irc_step_enum {lk} rfl)"
    | 4 | 10 =>
      if nullable then none else some s!"(_irc_step_bits {lk} rfl)"
    | 5 =>
      let p ← ctx.protos[idx]?
      if p.protocolTransport != "Channel" then none
      else some s!"(_irc_step_protocol {lk} rfl)"
    | 11 =>
      some s!"(_irc_step_ext_protocol {lk})"
    | _ => none

private def provePayload (ctx : FastCtx) (bound : Nat) :
    Option FidlgenCurry.Ir.IrType → Option String
  | none => some "_irc_step_payload_none"
  | some (.identifier name false _) => do
    let rk ← rankOf ctx.allNames name
    match ctx.localTypeThmAt.getD rk none with
    | some thm => some s!"(_irc_step_payload_some {thm})"
    | none =>
      let hi ← proveIdent ctx bound [] [] name false
      some s!"(_irc_step_payload_some (_irc_lower_type_of _irc_bound_val (_irc_step_ident {hi})))"
  | some t => do
    let onId := proveIdent ctx bound [] []
    let ht ← proveIrTypeStep ctx onId onId emitFuel t
    some s!"(_irc_step_payload_some (_irc_lower_type_of _irc_bound_val {ht}))"

private def proveMethod (ctx : FastCtx) (bound : Nat) (m : IrMethod) : Option String :=
  if m.ordinal == 0 then none
  else
    match m.hasRequest, m.hasResponse, m.requestPayload, m.responsePayload with
    | true, false, req, none => do
      let hr ← provePayload ctx bound req
      some s!"(_irc_step_method_oneWay rfl rfl rfl rfl {hr})"
    | true, true, req, resp => do
      let hr ← provePayload ctx bound req
      let hs ← provePayload ctx bound resp
      some s!"(_irc_step_method_twoWay rfl rfl rfl {hr} {hs})"
    | false, true, none, resp => do
      let hs ← provePayload ctx bound resp
      some s!"(_irc_step_method_event rfl rfl rfl rfl {hs})"
    | _, _, _, _ => none

private structure TypeEnvStep where
  rname : String
  queue : List String
  rsClean : List String
  fresh : List String

private def simulateTypeEnvAux (envArr : Array (String × FidlType)) :
    Nat → Nat → List String → List String → Array TypeEnvStep → Option (Array TypeEnvStep)
  | _, idx, [], _, steps =>
    if idx == envArr.size then some steps else none
  | 0, _, _ :: _, _, _ => none
  | fuel + 1, idx, r :: rs, accNames, steps =>
    let rsClean := rs.filter (fun x => x != r && !accNames.contains x)
    if accNames.contains r then
      none
    else
      match envArr[idx]? with
      | none => none
      | some (en, ty) =>
        if en != r then none
        else
          let more := Sdk.Vx.Tcb.Fidl.Ir.dedupStrings (Sdk.Vx.Tcb.Fidl.Ir.collectFidlRefNames ty)
          let fresh := more.filter (fun m =>
            m != r && !rsClean.contains m && !accNames.contains m)
          let step : TypeEnvStep := { rname := r, queue := r :: rs, rsClean, fresh }
          simulateTypeEnvAux envArr fuel (idx + 1) (rsClean ++ fresh) (accNames ++ [r])
            (steps.push step)

private def emitChunkedListProof (kindPfx : String) (elemTy resTy : String)
    (lhsInit rhsInit : String) (mapFn consLemma : String)
    (thmNames : List String) (finalName finalStmt : String) : Array String :=
  if thmNames.isEmpty then
    #[s!"private theorem {finalName} : {finalStmt} := rfl"]
  else Id.run do
    let chunks := (chunksOf 24 thmNames).toArray
    let numChunks := chunks.size
    let mut out : Array String := #[]
    out := out.push s!"private def _irc_{kindPfx}l_0 : List {elemTy} := {lhsInit}"
    out := out.push s!"private def _irc_{kindPfx}r_0 : List {resTy} := {rhsInit}"
    for c in List.range numChunks do
      let ch := chunks.getD c []
      out := out.push s!"private def _irc_{kindPfx}l_{c + 1} : List {elemTy} := _irc_{kindPfx}l_{c}.drop {ch.length}"
      out := out.push s!"private def _irc_{kindPfx}r_{c + 1} : List {resTy} := _irc_{kindPfx}r_{c}.drop {ch.length}"
    out := out.push (
      s!"private theorem _irc_{kindPfx}_ok_{numChunks} :\n" ++
      s!"    mapOpt ({mapFn}) _irc_{kindPfx}l_{numChunks} = some _irc_{kindPfx}r_{numChunks} := rfl"
    )
    for step in List.range numChunks do
      let c := numChunks - 1 - step
      let ch := chunks.getD c []
      let body := ch.foldr (fun thm acc => s!"({consLemma} {thm} {acc})") s!"_irc_{kindPfx}_ok_{c + 1}"
      out := out.push (
        s!"private theorem _irc_{kindPfx}_ok_{c} :\n" ++
        s!"    mapOpt ({mapFn}) _irc_{kindPfx}l_{c} = some _irc_{kindPfx}r_{c} :=\n" ++
        s!"  {body}"
      )
    out.push s!"private theorem {finalName} : {finalStmt} := _irc_{kindPfx}_ok_0"

private def tryBuildFastProof (ns : String) (lib : IrLibrary) (ext : ExternalDeps)
    (protos : List FidlProtocol) (types : List (String × FidlType))
    (env : FidlTypeEnv) (libStmt : String) : Option (String × List (String × String)) := do
  let sNames := lib.structs.map (·.name)
  let tNames := lib.tables.map (·.name)
  let uNames := lib.unions.map (·.name)
  let eNames := lib.enums.map (·.name)
  let bNames := lib.bits.map (·.name)
  let pNames := lib.protocols.map (·.name)
  let dsNames := ext.depStructs.map (·.name)
  let dtNames := ext.depTables.map (·.name)
  let duNames := ext.depUnions.map (·.name)
  let deNames := ext.depEnums.map (·.name)
  let dbNames := ext.depBits.map (·.name)
  let epNames := ext.externalProtocols
  let all12Lists : List (List String) :=
    [sNames, tNames, uNames, eNames, bNames, pNames,
     dsNames, dtNames, duNames, deNames, dbNames, epNames]
  if !all12Lists.all isStrictlySortedStr then
    none
  let all12Flat := all12Lists.flatMap id
  if !allDistinctStr all12Flat then
    none
  if types.map (·.1) != sNames ++ tNames ++ uNames then
    none
  if protos.map (·.name) != pNames then
    none
  if !lib.protocols.all (fun p => p.protocolTransport == "Channel") then
    none
  let uoNames := if env.isEmpty then [] else uNames.map (· ++ ":optional")
  let duoNames := if env.isEmpty then [] else duNames.map (· ++ ":optional")
  let allIrTypes : List FidlgenCurry.Ir.IrType :=
    lib.structs.flatMap (fun s => s.members.map (·.type)) ++
    lib.tables.flatMap (fun t => t.members.map (·.type)) ++
    lib.unions.flatMap (fun u => u.members.map (·.type)) ++
    ext.depStructs.flatMap (fun s => s.members.map (·.type)) ++
    ext.depTables.flatMap (fun t => t.members.map (·.type)) ++
    ext.depUnions.flatMap (fun u => u.members.map (·.type)) ++
    lib.protocols.flatMap (fun p => p.methods.flatMap (fun m =>
      m.requestPayload.toList ++ m.responsePayload.toList))
  let epTargets := allIrTypes.flatMap (typeEndpointTargets emitFuel)
  let allNamesList := sortDedupStr (all12Flat ++ uoNames ++ duoNames ++ epTargets ++ env.map (·.1))
  let allNames := allNamesList.toArray
  if allNames.isEmpty || !isStrictlySortedStr allNamesList then
    none
  let numNames := allNames.size
  let sec0 ← buildSecInfo allNames "st" "st" "IrStructDecl" "irLibrary.structs" "fun x : IrStructDecl => x.name" sNames true
  let sec1 ← buildSecInfo allNames "tb" "tb" "IrTableDecl" "irLibrary.tables" "fun x : IrTableDecl => x.name" tNames true
  let sec2 ← buildSecInfo allNames "un" "un" "IrUnionDecl" "irLibrary.unions" "fun x : IrUnionDecl => x.name" uNames true
  let sec3 ← buildSecInfo allNames "en" "en" "IrEnumDecl" "irLibrary.enums" "fun x : IrEnumDecl => x.name" eNames true
  let sec4 ← buildSecInfo allNames "bt" "bt" "IrBitsDecl" "irLibrary.bits" "fun x : IrBitsDecl => x.name" bNames true
  let sec5 ← buildSecInfo allNames "pr" "pr" "IrProtocolDecl" "irLibrary.protocols" "fun x : IrProtocolDecl => x.name" pNames true
  let sec6 ← buildSecInfo allNames "ds" "ds" "IrStructDecl" "irLibrary.depStructs" "fun x : IrStructDecl => x.name" dsNames true
  let sec7 ← buildSecInfo allNames "dt" "dt" "IrTableDecl" "irLibrary.depTables" "fun x : IrTableDecl => x.name" dtNames true
  let sec8 ← buildSecInfo allNames "du" "du" "IrUnionDecl" "irLibrary.depUnions" "fun x : IrUnionDecl => x.name" duNames true
  let sec9 ← buildSecInfo allNames "de" "de" "IrEnumDecl" "irLibrary.depEnums" "fun x : IrEnumDecl => x.name" deNames true
  let sec10 ← buildSecInfo allNames "db" "db" "IrBitsDecl" "irLibrary.depBits" "fun x : IrBitsDecl => x.name" dbNames true
  let sec11 ← buildSecInfo allNames "ep" "ep" "String" "irLibrary.externalProtocols" "fun x : String => x" epNames true
  -- Appending `":optional"` can invert prefix pairs such as `"Foo"` vs `"Foo2"`
  -- (ASCII `':'` = 58 > `'2'` = 50), so partition `uo`/`duo` into ascending runs.
  let secUo ← buildSecInfo allNames "uo" "un" "IrUnionDecl" "irLibrary.unions" "fun x : IrUnionDecl => x.name ++ \":optional\"" uoNames false
  let secDuo ← buildSecInfo allNames "duo" "du" "IrUnionDecl" "irLibrary.depUnions" "fun x : IrUnionDecl => x.name ++ \":optional\"" duoNames false
  let secs12 : Array SecInfo :=
    #[sec0, sec1, sec2, sec3, sec4, sec5, sec6, sec7, sec8, sec9, sec10, sec11]
  let mut declAt : Array (Option (Nat × Nat)) := Array.replicate numNames none
  for secIdx in List.range 12 do
    let sec ← secs12[secIdx]?
    for idx in List.range sec.ranks.size do
      let rk ← sec.ranks[idx]?
      declAt := declAt.set! rk (some (secIdx, idx))
  let mut localTypeThmAt : Array (Option String) := Array.replicate numNames none
  for (tn, _) in types do
    let rk ← rankOf allNames tn
    localTypeThmAt := localTypeThmAt.set! rk (some (typeThmName tn))
  let mut uoIdxAt : Array (Option (Bool × Nat)) := Array.replicate numNames none
  for idx in List.range secUo.ranks.size do
    let rk ← secUo.ranks[idx]?
    uoIdxAt := uoIdxAt.set! rk (some (false, idx))
  for idx in List.range secDuo.ranks.size do
    let rk ← secDuo.ranks[idx]?
    if (uoIdxAt.getD rk none).isNone then
      uoIdxAt := uoIdxAt.set! rk (some (true, idx))
  let ctx : FastCtx := {
    lib, allNames,
    secProtos := sec5,
    secUo, secDuo,
    declAt, localTypeThmAt, uoIdxAt,
    structs := lib.structs.toArray,
    tables := lib.tables.toArray,
    unions := lib.unions.toArray,
    protos := lib.protocols.toArray,
    depStructs := ext.depStructs.toArray,
    depTables := ext.depTables.toArray,
    depUnions := ext.depUnions.toArray,
  }
  let mut out : Array String := #[fastProofHelpersText]
  -- 1. Chunked adjacent UTF-8 ordering checks and balanced `_irc_OSeg` tree.
  if numNames ≥ 2 then
    let numEdges := numNames - 1
    let edgeIndices := List.range numEdges
    for (ch, c) in (chunksOf 16 edgeIndices).zipIdx do
      let props := ch.map fun i =>
        s!"_irc_slt {leanStr (allNames.getD i "")} {leanStr (allNames.getD (i + 1) "")}"
      let rfls := List.replicate ch.length "rfl"
      out := out.push (
        s!"private theorem _irc_sltc_{c} :\n" ++
        s!"    {String.intercalate " ∧\n    " (props ++ ["True"])} :=\n" ++
        s!"  ⟨{String.intercalate ", " (rfls ++ ["trivial"])}⟩"
      )
    out := emitOSegTree allNames (numNames + 1) 0 numEdges out
  -- 2. Section tail projections and balanced `_irc_DSeg` trees.
  for sec in secs12 do
    if !sec.names.isEmpty then
      out := out.push s!"private def _irc_{sec.tailPfx}t_0 : List {sec.elemTy} := {sec.listExpr}"
      for i in List.range sec.names.size do
        out := out.push s!"private def _irc_{sec.tailPfx}t_{i + 1} : List {sec.elemTy} := _irc_{sec.tailPfx}t_{i}.tail"
      for (rl, rr) in sec.runs do
        out ← emitDSegRun numNames sec (rr - rl + 1) rl rr out
  for sec in #[secUo, secDuo] do
    if !sec.names.isEmpty then
      for (rl, rr) in sec.runs do
        out ← emitDSegRun numNames sec (rr - rl + 1) rl rr out
  -- 3. Memoized `lookupDecl` lemmas for every declaration in `irLibrary`.
  let ctors : Array String :=
    #[".struct", ".table", ".union", ".enum", ".bits", ".protocol",
      ".struct", ".table", ".union", ".enum", ".bits", ".externalProtocol"]
  for secIdx in List.range 12 do
    let sec ← secs12[secIdx]?
    let ctor ← ctors[secIdx]?
    for idx in List.range sec.names.size do
      let name ← sec.names[idx]?
      let rk ← sec.ranks[idx]?
      let mut missArgs : Array String := #[]
      for j in List.range secIdx do
        let prev ← secs12[j]?
        missArgs := missArgs.push (← proveFindNone numNames prev rk)
      let hitArg ← proveFindSome numNames sec idx rk
      let missesStr :=
        if missArgs.isEmpty then "" else " " ++ String.intercalate " " missArgs.toList
      if secIdx == 11 then
        out := out.push (
          s!"private theorem _irc_lk_{rk} : irLibrary.lookupDecl {leanStr name} = some .externalProtocol :=\n" ++
          s!"  _irc_lookup_11 irLibrary {leanStr name}{missesStr} (_irc_contains_of_find_some {hitArg})"
        )
      else
        out := out.push (
          s!"private theorem _irc_lk_{rk} :\n" ++
          s!"    irLibrary.lookupDecl {leanStr name} = some ({ctor} (_irc_{sec.tailPfx}t_{idx}.head (List.cons_ne_nil _ _))) :=\n" ++
          s!"  _irc_lookup_{secIdx} irLibrary {leanStr name} _{missesStr} {hitArg}"
        )
  -- 4. Cardinality bound projections.
  let bound :=
    lib.structs.length + lib.tables.length + lib.unions.length +
    ext.depStructs.length + ext.depTables.length + ext.depUnions.length + 1
  out := out.push s!"private theorem _irc_bound_val : irLibrary.compositeDeclBound = {bound} := rfl"
  out := out.push s!"private theorem _irc_bound_eq : irLibrary.compositeDeclBound = {bound - 1} + 1 := rfl"
  -- 5. Per-type conformance theorems (emitted before protocols so payload proofs can reuse them).
  let mut typeSummary : Array (String × String) := #[]
  for (n, _) in types do
    let thm := typeThmName n
    let stmt := s!"FidlNamedTypeMatchesIr irLibrary {leanStr n} {ns}.{typeDefName n}"
    let prf ← proveIdent ctx bound [] [] n false
    out := out.push (
      s!"/-- Generated `FidlType` `{ns}.{typeDefName n}` matches `.fidl.json` IR `{n}`. -/\n" ++
      s!"theorem {thm} :\n" ++
      s!"    {stmt} :=\n" ++
      s!"  _irc_lower_named_of _irc_bound_eq {prf}"
    )
    typeSummary := typeSummary.push (thm, stmt)
  -- 6. Per-protocol conformance theorems.
  let mut protoSummary : Array (String × String) := #[]
  for irp in lib.protocols do
    let thm := protoThmName irp.name
    let stmt := s!"FidlProtocolMatchesIr irLibrary {irProtoDefName irp.name} {ns}.{protoDefName irp.name}"
    let ms ← mapOptE (proveMethod ctx bound) irp.methods
    out := out.push (
      s!"/-- Generated `FidlProtocol` `{ns}.{protoDefName irp.name}` matches `.fidl.json` IR `{irp.name}`. -/\n" ++
      s!"theorem {thm} :\n" ++
      s!"    {stmt} :=\n" ++
      s!"  _irc_step_protocol_decl rfl {buildMapOk ms}"
    )
    protoSummary := protoSummary.push (thm, stmt)
  -- 7. Whole-library protocol-list and named-type-list proofs.
  let protoListLines := emitChunkedListProof "lp" "IrProtocolDecl" "FidlProtocol"
    "irLibrary.protocols" s!"{ns}.protocols"
    "lowerIrProtocol irLibrary" "_irc_protos_cons"
    (lib.protocols.map (fun p => protoThmName p.name))
    "_irc_lower_protos_ok" s!"lowerIrProtocols irLibrary = some {ns}.protocols"
  out := out ++ protoListLines
  if types.isEmpty then
    out := out.push s!"private theorem _irc_lower_named_types_ok : lowerIrNamedTypes irLibrary = some {ns}.types := rfl"
  else
    let typeNamesLit := strListLit (types.map (·.1))
    let typeListLines := emitChunkedListProof "nt" "String" "(String × FidlType)"
      typeNamesLit s!"{ns}.types"
      "fun x => match lowerIrNamedType irLibrary x with | some t => some (x, t) | none => none"
      "_irc_named_types_cons"
      (types.map (fun (n, _) => typeThmName n))
      "_irc_lower_named_types_map_ok"
      s!"mapOpt (fun x => match lowerIrNamedType irLibrary x with | some t => some (x, t) | none => none) _irc_ntl_0 = some {ns}.types"
    out := out ++ typeListLines
    out := out.push (
      s!"private theorem _irc_lower_named_types_ok : lowerIrNamedTypes irLibrary = some {ns}.types :=\n" ++
      "  _irc_lower_named_types_of rfl _irc_lower_named_types_map_ok"
    )
  -- 8. Recursive `typeEnv` BFS closure proof.
  let roots : List FidlType :=
    types.map (·.2) ++
    protos.flatMap (fun p => p.methods.flatMap (fun m =>
      m.requestType.toList ++ m.responseType.toList))
  let initRefs := Sdk.Vx.Tcb.Fidl.Ir.dedupStrings
    (roots.flatMap Sdk.Vx.Tcb.Fidl.Ir.collectFidlRefNames)
  if env.isEmpty then
    if !initRefs.isEmpty then none
    else
      out := out.push (
        s!"private theorem _irc_lower_type_env_ok : lowerIrTypeEnv irLibrary {ns}.protocols {ns}.types = some [] :=\n" ++
        "  _irc_typeEnv_empty rfl"
      )
  else
    if initRefs.isEmpty then none
    let bound2 := 2 * bound
    if env.length > bound2 then none
    let envArr := env.toArray
    let steps ← simulateTypeEnvAux envArr (bound2 + 1) 0 initRefs [] #[]
    let m := envArr.size
    out := out.push s!"private theorem _irc_bound_2 : 2 * irLibrary.compositeDeclBound = {bound2} := rfl"
    out := out.push s!"private def _irc_tet_0 : FidlTypeEnv := {ns}.typeEnv"
    for i in List.range m do
      out := out.push s!"private abbrev _irc_te_e_{i} : FidlType := (_irc_tet_{i}.head (List.cons_ne_nil _ _)).2"
      out := out.push s!"private def _irc_tet_{i + 1} : FidlTypeEnv := _irc_tet_{i}.tail"
    for i in List.range m do
      let step ← steps[i]?
      let rk ← rankOf allNames step.rname
      let entryPrf ←
        match uoIdxAt.getD rk none with
        | some (false, uIdx) =>
          let u ← ctx.unions[uIdx]?
          let hu ← proveFindSome numNames secUo uIdx rk
          let ht ← proveIdent ctx bound [] [] u.name true
          some s!"_irc_typeEnvEntry_opt (_irc_find_append_left {hu}) (_irc_lower_opt_of _irc_bound_eq {ht})"
        | some (true, uIdx) =>
          let u ← ctx.depUnions[uIdx]?
          let hNone ← proveFindNone numNames secUo rk
          let hu ← proveFindSome numNames secDuo uIdx rk
          let ht ← proveIdent ctx bound [] [] u.name true
          some s!"_irc_typeEnvEntry_opt (_irc_find_append_right {hNone} {hu}) (_irc_lower_opt_of _irc_bound_eq {ht})"
        | none =>
          let hNone1 ← proveFindNone numNames secUo rk
          let hNone2 ← proveFindNone numNames secDuo rk
          let ht ←
            match localTypeThmAt.getD rk none with
            | some thm => some thm
            | none =>
              let hi ← proveIdent ctx bound [] [] step.rname false
              some s!"(_irc_lower_named_of _irc_bound_eq {hi})"
          some s!"_irc_typeEnvEntry_named (_irc_find_append_right {hNone1} {hNone2}) {ht}"
      out := out.push (
        s!"private theorem _irc_tee_{i} : lowerIrTypeEnvEntry irLibrary {leanStr step.rname} = some _irc_te_e_{i} :=\n" ++
        s!"  {entryPrf}"
      )
    out := out.push "private def _irc_te_acc_0 : FidlTypeEnv := []"
    for i in List.range m do
      let step ← steps[i]?
      out := out.push s!"private def _irc_te_acc_{i + 1} : FidlTypeEnv := _irc_te_acc_{i} ++ [({leanStr step.rname}, _irc_te_e_{i})]"
    out := out.push (
      s!"private theorem _irc_te_aux_{m} :\n" ++
      s!"    lowerIrTypeEnvAux irLibrary {bound2 - m} [] _irc_te_acc_{m} = some {ns}.typeEnv := rfl"
    )
    for k in List.range m do
      let i := m - 1 - k
      let step ← steps[i]?
      out := out.push (
        s!"private theorem _irc_te_aux_{i} :\n" ++
        s!"    lowerIrTypeEnvAux irLibrary {bound2 - i} {strListLit step.queue} _irc_te_acc_{i} = some {ns}.typeEnv :=\n" ++
        s!"  _irc_typeEnvAux_cons (rsClean := {strListLit step.rsClean}) (fresh := {strListLit step.fresh}) rfl rfl _irc_tee_{i} rfl _irc_te_aux_{i + 1}"
      )
    out := out.push (
      s!"private theorem _irc_lower_type_env_ok : lowerIrTypeEnv irLibrary {ns}.protocols {ns}.types = some {ns}.typeEnv :=\n" ++
      s!"  _irc_typeEnv_of (initRefs := {strListLit initRefs}) rfl rfl _irc_bound_2 _irc_te_aux_0"
    )
  -- 9. Top-level library theorem.
  out := out.push (
    s!"/-- All generated protocols, named types, and recursive `typeEnv` of `{lib.name}` match `irLibrary`. -/\n" ++
    s!"theorem library_matches_ir :\n" ++
    s!"    {libStmt} :=\n" ++
    "  ⟨_irc_lower_protos_ok, _irc_lower_named_types_ok, _irc_lower_type_env_ok⟩\n"
  )
  let summary := [("library_matches_ir", libStmt)] ++ protoSummary.toList ++ typeSummary.toList
  some (String.intercalate "\n\n" out.toList, summary)

private def renderConjBlock (entries : List (String × String)) : String :=
  if entries.length ≤ 48 then
    let stmt := String.intercalate " ∧\n    " (entries.map (·.2) ++ ["True"])
    let prf := "⟨" ++ String.intercalate ",\n   " (entries.map (·.1) ++ ["trivial"]) ++ "⟩"
    "/-- Conjunction of every IR-conformance theorem in this module (audited by `lean_proof_axiom_test`). -/\n" ++
    s!"theorem ir_conformance_ok :\n    {stmt} :=\n  {prf}\n"
  else
    let chunks := (chunksOf 24 entries).zipIdx
    let chunkDecls := chunks.map fun (ch, i) =>
      let propBody := String.intercalate " ∧\n    " (ch.map (·.2) ++ ["True"])
      let proofBody := "⟨" ++ String.intercalate ",\n   " (ch.map (·.1) ++ ["trivial"]) ++ "⟩"
      s!"private def ir_conformance_chunk_{i} : Prop :=\n    {propBody}\n\n" ++
      s!"private theorem ir_conformance_chunk_{i}_ok : ir_conformance_chunk_{i} :=\n  {proofBody}\n"
    let topStmt := String.intercalate " ∧\n    "
      (chunks.map (fun (_, i) => s!"ir_conformance_chunk_{i}") ++ ["True"])
    let topProof := "⟨" ++ String.intercalate ",\n   "
      (chunks.map (fun (_, i) => s!"ir_conformance_chunk_{i}_ok") ++ ["trivial"]) ++ "⟩"
    String.intercalate "\n" chunkDecls ++ "\n" ++
    "/-- Conjunction of every IR-conformance theorem in this module (chunked for parallel elaboration). -/\n" ++
    s!"theorem ir_conformance_ok :\n    {topStmt} :=\n  {topProof}\n"

/-- Emit the complete kernel-checked IR-conformance proof module for `lib` (fail-closed),
    using the proof-side segment-tree and stepwise lowering path whenever the total
    declaration count strictly exceeds `threshold` (and all 12 declaration lists are
    strictly sorted and pairwise distinct), falling back cleanly to plain `rfl` otherwise. -/
def emitIrConformanceModuleWithThreshold (threshold : Nat) (ns : String) (schemaModule : String)
    (lib : IrLibrary) (protos : List FidlProtocol) (types : List (String × FidlType)) :
    Except String String := do
  if lib.protocols.length != protos.length then
    throw s!"library '{lib.name}': IR protocol count {lib.protocols.length} != lowered {protos.length}"
  let ext ← collectExternalDeps lib
  let irProtoDefs ← FidlgenCurry.Lower.mapE (fun p => do
    let body ← irProtoLit lib p
    pure (
      s!"/-- Parsed FIDL JSON IR declaration for protocol `{p.name}`. -/\n" ++
      s!"def {irProtoDefName p.name} : IrProtocolDecl :=\n  {body}\n"
    )) lib.protocols
  let structsLits ← FidlgenCurry.Lower.mapE (irStructLit lib) lib.structs
  let tablesLits ← FidlgenCurry.Lower.mapE (irTableLit lib) lib.tables
  let unionsLits ← FidlgenCurry.Lower.mapE (irUnionLit lib) lib.unions
  let enumsLits ← FidlgenCurry.Lower.mapE irEnumLit lib.enums
  let bitsLits ← FidlgenCurry.Lower.mapE irBitsLit lib.bits
  let depStructsLits ← FidlgenCurry.Lower.mapE (irStructLit lib) ext.depStructs
  let depTablesLits ← FidlgenCurry.Lower.mapE (irTableLit lib) ext.depTables
  let depUnionsLits ← FidlgenCurry.Lower.mapE (irUnionLit lib) ext.depUnions
  let depEnumsLits ← FidlgenCurry.Lower.mapE irEnumLit ext.depEnums
  let depBitsLits ← FidlgenCurry.Lower.mapE irBitsLit ext.depBits
  let optField (label : String) (items : List String) : List String :=
    if items.isEmpty then []
    else [s!"  {label} := {listLit (some 1) items}"]
  let libFields : List String :=
    [s!"  name := {leanStr lib.name}"] ++
    optField "protocols" (lib.protocols.map (fun p => irProtoDefName p.name)) ++
    optField "structs" structsLits ++
    optField "tables" tablesLits ++
    optField "unions" unionsLits ++
    optField "enums" enumsLits ++
    optField "bits" bitsLits ++
    optField "depStructs" depStructsLits ++
    optField "depTables" depTablesLits ++
    optField "depUnions" depUnionsLits ++
    optField "depEnums" depEnumsLits ++
    optField "depBits" depBitsLits ++
    optField "externalProtocols" (ext.externalProtocols.map leanStr)
  let irLibDef :=
    s!"/-- Parsed FIDL JSON IR library declaration for `{lib.name}`. -/\n" ++
    "def irLibrary : IrLibraryDecl := {\n" ++
    String.intercalate "\n" libFields ++ "\n" ++
    "}\n"
  let env ← FidlgenCurry.Lower.collectTypeEnvChecked lib protos types
  let envArg := if env.isEmpty then "[]" else s!"{ns}.typeEnv"
  let libStmt := s!"FidlLibraryMatchesIr irLibrary {ns}.protocols {ns}.types {envArg}"
  let irSection :=
    (if irProtoDefs.isEmpty then "" else String.intercalate "\n" irProtoDefs ++ "\n") ++
    irLibDef ++ "\n"
  let totalDecls :=
    lib.protocols.length + lib.structs.length + lib.tables.length +
    lib.unions.length + lib.enums.length + lib.bits.length +
    ext.depStructs.length + ext.depTables.length + ext.depUnions.length +
    ext.depEnums.length + ext.depBits.length + ext.externalProtocols.length
  let fastOpt :=
    if totalDecls > threshold then
      tryBuildFastProof ns lib ext protos types env libStmt
    else
      none
  match fastOpt with
  | some (proofBody, summary) =>
    let conjBlock := renderConjBlock summary
    pure (
      "/-\n" ++
      s!"Build-time kernel-checked FIDL JSON IR conformance proofs for `{lib.name}`.\n\n" ++
      "GENERATED by `//tools/fidl/fidlgen_curry` at Bazel build time. DO NOT EDIT.\n" ++
      "Kernel-checked segment-tree and stepwise lowering proofs -- standard kernel axioms only.\n" ++
      "Independent raw-JSON parity of `irLibrary` against `*.fidl.json` is verified by `verify_ir_literal.py`.\n" ++
      "-/\n" ++
      s!"import {TcbPaths.fidlSchemaModule}\n" ++
      s!"import {TcbPaths.fidlIrModule}\n" ++
      s!"import {schemaModule}\n\n" ++
      s!"namespace {ns}.IrConformance\n\n" ++
      "set_option maxRecDepth 8192\n\n" ++
      s!"open {TcbPaths.fidlSchemaNs}\n" ++
      s!"open {TcbPaths.fidlIrNs}\n\n" ++
      irSection ++
      proofBody ++ "\n" ++
      conjBlock ++ "\n" ++
      s!"end {ns}.IrConformance\n"
    )
  | none =>
    let typeEntries : List (String × String × String) :=
      types.map fun (n, _) =>
        let thm := typeThmName n
        let stmt := s!"FidlNamedTypeMatchesIr irLibrary {leanStr n} {ns}.{typeDefName n}"
        (thm, s!"/-- Generated `FidlType` `{ns}.{typeDefName n}` matches `.fidl.json` IR `{n}`. -/\ntheorem {thm} :\n    {stmt} :=\n  rfl\n", stmt)
    let protoEntries : List (String × String × String) :=
      protos.map fun p =>
        let thm := protoThmName p.name
        let stmt := s!"FidlProtocolMatchesIr irLibrary {irProtoDefName p.name} {ns}.{protoDefName p.name}"
        (thm, s!"/-- Generated `FidlProtocol` `{ns}.{protoDefName p.name}` matches `.fidl.json` IR `{p.name}`. -/\ntheorem {thm} :\n    {stmt} :=\n  rfl\n", stmt)
    let libThm :=
      s!"/-- All generated protocols, named types, and recursive `typeEnv` of `{lib.name}` match `irLibrary`. -/\n" ++
      s!"theorem library_matches_ir :\n    {libStmt} :=\n  ⟨rfl, rfl, rfl⟩\n"
    let allEntries := [("library_matches_ir", libThm, libStmt)] ++ protoEntries ++ typeEntries
    let conjBlock := renderConjBlock (allEntries.map (fun (n, _, s) => (n, s)))
    pure (
      "/-\n" ++
      s!"Build-time kernel-checked FIDL JSON IR conformance proofs for `{lib.name}`.\n\n" ++
      "GENERATED by `//tools/fidl/fidlgen_curry` at Bazel build time. DO NOT EDIT.\n" ++
      "Pure term-mode kernel definitional equality (`rfl`) only -- zero tactics, pure kernel axioms.\n" ++
      "Independent raw-JSON parity of `irLibrary` against `*.fidl.json` is verified by `verify_ir_literal.py`.\n" ++
      "-/\n" ++
      s!"import {TcbPaths.fidlSchemaModule}\n" ++
      s!"import {TcbPaths.fidlIrModule}\n" ++
      s!"import {schemaModule}\n\n" ++
      s!"namespace {ns}.IrConformance\n\n" ++
      (if env.isEmpty then "" else "set_option maxRecDepth 2048\n\n") ++
      s!"open {TcbPaths.fidlSchemaNs}\n" ++
      s!"open {TcbPaths.fidlIrNs}\n\n" ++
      irSection ++
      String.intercalate "\n" (allEntries.map (·.2.1)) ++ "\n" ++
      conjBlock ++ "\n" ++
      s!"end {ns}.IrConformance\n"
    )

/-- Emit the complete kernel-checked IR-conformance proof module for `lib` (fail-closed). -/
def emitIrConformanceModule (ns : String) (schemaModule : String) (lib : IrLibrary)
    (protos : List FidlProtocol) (types : List (String × FidlType)) : Except String String :=
  emitIrConformanceModuleWithThreshold fastProofThreshold ns schemaModule lib protos types

end FidlgenCurry.EmitIrConformance
