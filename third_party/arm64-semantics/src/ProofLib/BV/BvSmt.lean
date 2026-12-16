/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.BvSmtLeaves
public meta import Lean
public meta import ProofLib.BV.BvSmtLeaves
meta import ProofLib.BV.Flags

/-!
# Proof-Producing BitVector SMT Tactic (`ProofLib.BV.BvSmt`)

- **Layer / Role**: Untrusted proof-automation tactic (`ProofLib:Proof`, zero TCB edits,
  zero `Lean.ofReduceBool`, strictly `[propext, Classical.choice, Quot.sound]`).
- **Purpose**: Invokes the custom Rust `QF_UFBVLIA` solver (`tools/bv-smt --proof
  --proof-format json`) on a Lean goal and reconstructs the resulting ~20-rule proof DAG into
  a direct, linear-size, kernel-checked Lean proof term:
  - Outer Boolean/RUP DAG & EUF/BV-bridge steps: direct CPS `Expr.letE` proof terms (`O(1)` refs).
  - Arithmetic / KnownBits / Bitwise / BitSlice leaves: verified small-scale reflective checkers
    (`CertCheck.lean`, `BitSliceCert.lean`) checked via `rfl` in `Kernel.whnf`.
  - Localized nonlinear/SWAR `QF_BV` leaves: delegated to `ProofLib.BV.KernelSat.Meta.bvKernelGoal`.
-/

set_option autoImplicit false

public meta section

namespace ProofLib.BV.BvSmt

open Lean Meta Elab Tactic
open ProofLib.BV.BvSmtLemmas

/-! ## 1. Options & `bv-smt` Process Runner -/

register_option proofLib.bv.smtPath : String := {
  defValue := ""
  descr := "Explicit path to the `bv-smt` proof-producing SMT solver binary."
}

register_option proofLib.bv.smtTrace : Bool := {
  defValue := false
  descr := "Log `bv_smt` SMT-LIB2 queries, certificate stats, and reconstruction diagnostics."
}

register_option proofLib.bv.smtTimeoutMs : Nat := {
  defValue := 5000
  descr := "Wall-clock timeout in milliseconds for `bv-smt`."
}

register_option proofLib.bv.smtMaxConflicts : Nat := {
  defValue := 20000
  descr := "Maximum CDCL conflicts allowed in `bv-smt` before returning `unknown`."
}

/-- Locate the `bv-smt` executable (respecting `proofLib.bv.smtPath` and `LEAN_BV_SMT`). -/
def findBvSmt : CoreM System.FilePath := do
  let explicit := proofLib.bv.smtPath.get (← getOptions)
  if !explicit.isEmpty then
    let p : System.FilePath := explicit
    if ← p.pathExists then
      return p
    throwError "bv_smt: configured `proofLib.bv.smtPath` does not exist: `{explicit}`"
  if let some envPath ← IO.getEnv "LEAN_BV_SMT" then
    if !envPath.isEmpty then
      let p : System.FilePath := envPath
      if ← p.pathExists then
        return p
  let candidates : Array System.FilePath := #[
    ".lake/build/bin/bv-smt",
    "tools/target/release/bv-smt",
    "tools/target/debug/bv-smt",
    "../.lake/build/bin/bv-smt",
    "../../.lake/build/bin/bv-smt"
  ]
  for c in candidates do
    if ← c.pathExists then
      return c
  -- Fallback: check `bv-smt` on PATH.
  let probe ← IO.Process.output { cmd := "which", args := #["bv-smt"] }
  if probe.exitCode == 0 then
    let trimmed := probe.stdout.trimAscii.toString
    if !trimmed.isEmpty then
      return trimmed
  throwError "bv_smt: could not find `bv-smt` binary (build via `cargo build --release --manifest-path tools/Cargo.toml --bin bv-smt` or set `proofLib.bv.smtPath`)"

/-- Run `bv-smt --proof --proof-format json` on `smtScript` via stdin/stdout. -/
def runBvSmt (smtScript : String) (hasAbstractedTerms : Bool := false)
    (timeoutMsOverride? : Option Nat := none) : CoreM ProofCert := do
  let bin ← findBvSmt
  let opts ← getOptions
  let optTimeout := proofLib.bv.smtTimeoutMs.get opts
  let timeoutMs :=
    if opts.contains proofLib.bv.smtTimeoutMs.name then optTimeout
    else timeoutMsOverride?.getD optTimeout
  let maxConflicts := proofLib.bv.smtMaxConflicts.get opts
  let child ← IO.Process.spawn {
    cmd := bin.toString
    args := #[
      "--proof", "--proof-format", "json",
      "--timeout-ms", toString timeoutMs,
      "--max-conflicts", toString maxConflicts
    ]
    stdin := .piped
    stdout := .piped
    stderr := .piped
  }
  let child ← do
    let (stdin, child) ← child.takeStdin
    stdin.putStr smtScript
    stdin.flush
    pure child
  let stdout ← child.stdout.readToEnd
  let stderr ← child.stderr.readToEnd
  let exitCode ← child.wait
  if exitCode != 0 then
    throwError "bv_smt: solver exited with code {exitCode}: {stderr.trimAscii.toString}"
  let lines := stdout.splitOn "\n"
  let status := (lines.headD "").trimAscii.toString
  match status with
  | "unsat" =>
    let rest := "\n".intercalate lines.tail! |>.trimAscii.toString
    match parseProofCert rest with
    | .ok cert => return cert
    | .error err => throwError "bv_smt: failed to parse JSON proof certificate: {err}"
  | "sat" =>
    if hasAbstractedTerms then
      throwError "bv_smt: unknown (goal contains abstracted terms; SAT model may be spurious)"
    let model := "\n".intercalate lines.tail! |>.trimAscii.toString
    throwError "bv_smt: goal is falsifiable (SAT counterexample):\n{model}"
  | other =>
    throwError "bv_smt: solver returned `{other}`{if stderr.isEmpty then "" else s!"\n{stderr.trimAscii.toString}"}"

/-! ## 2. `Assume` Hypothesis Bridge (Orig Lean Prop → Canonical `bv-smt` Prop) -/

private def bridgeSimpLemmas : Array Name := #[
  ``BitVec.zeroExtend_eq_setWidth,
  ``BitVec.truncate_eq_setWidth,
  ``bv_extractLsb'_zero_eq_setWidth,
  ``bv_ofNatLT_eq_ofNat,
  ``bv_cast_self,
  ``bv_allOnes_eq_ofNat,
  ``bv_msb_eq_extract,
  ``bv_getLsbD_eq_decide_extract,
  ``bv_getMsbD_eq_extract,
  ``bv_extractLsb_eq_extractLsb',
  ``BitVec.shiftLeft_eq,
  ``BitVec.ushiftRight_eq,
  ``BitVec.sshiftRight'_ofNat_eq_sshiftRight,
  ``BitVec.shiftLeft_ofNat_eq,
  ``BitVec.ushiftRight_ofNat_eq,
  ``BitVec.toNat_setWidth_of_le,
  ``bv_toInt_eq_ite,
  ``BitVec.ofInt_natCast,
  ``BitVec.toNat_ofNat,
  ``int_emod_eq_mod,
  ``int_ediv_eq_div,
  ``beq_iff_eq,
  ``bne_iff_ne,
  ``decide_eq_true_eq,
  ``decide_eq_false_iff_not,
  ``decide_eq_true_self,
  ``bvsmt_cond_eq_ite,
  ``dite_eq_ite,
  ``eq_iff_iff,
  ``Bool.not_eq_true,
  ``Bool.not_eq_false,
  ``Bool.and_eq_true,
  ``Bool.or_eq_true,
  ``Bool.eq_false_iff,
  ``Bool.true_eq,
  ``Bool.false_eq,
  ``bool_beq_eq_beq_iff,
  ``decide_eq_decide,
  ``ne_eq,
  ``ge_iff_le,
  ``gt_iff_lt,
  ``not_true_eq_false,
  ``not_false_eq_true,
  ``Nat.succ_eq_add_one,
  ``Int.ofNat_eq_coe,
  ``Int.natCast_add,
  ``Int.natCast_mul,
  ``Int.natCast_ediv,
  ``Int.natCast_emod,
  ``Int.ofNat_le,
  ``Int.ofNat_lt,
  ``Int.ofNat_inj,
  ``Int.ofNat_zero,
  ``Int.ofNat_one,
  ``Int.toNat_natCast,
  ``Int.toNat_add,
  ``int_ofNat_natAbs,
  ``int_ofNat_toNat,
  ``bool_toNat_eq_ite,
  ``int_ofNat_ite,
  ``int_natCast_ite,
  ``nat_sub_eq_int_ite,
  ``Nat.max_def,
  ``Int.max_def,
  ``nat_min_eq_ite,
  ``int_min_eq_ite,
  -- `UInt8` / `UInt16` / `UInt32` / `UInt64` bridges
  ``uint8_eq_iff, ``uint16_eq_iff, ``uint32_eq_iff, ``uint64_eq_iff,
  ``UInt8.lt_iff_toBitVec_lt, ``UInt16.lt_iff_toBitVec_lt,
  ``UInt32.lt_iff_toBitVec_lt, ``UInt64.lt_iff_toBitVec_lt,
  ``UInt8.le_iff_toBitVec_le, ``UInt16.le_iff_toBitVec_le,
  ``UInt32.le_iff_toBitVec_le, ``UInt64.le_iff_toBitVec_le,
  ``uint8_toNat_eq, ``uint16_toNat_eq, ``uint32_toNat_eq, ``uint64_toNat_eq,
  ``UInt8.toBitVec_add, ``UInt16.toBitVec_add, ``UInt32.toBitVec_add, ``UInt64.toBitVec_add,
  ``UInt8.toBitVec_sub, ``UInt16.toBitVec_sub, ``UInt32.toBitVec_sub, ``UInt64.toBitVec_sub,
  ``UInt8.toBitVec_mul, ``UInt16.toBitVec_mul, ``UInt32.toBitVec_mul, ``UInt64.toBitVec_mul,
  ``UInt8.toBitVec_neg, ``UInt16.toBitVec_neg, ``UInt32.toBitVec_neg, ``UInt64.toBitVec_neg,
  ``UInt8.toBitVec_and, ``UInt16.toBitVec_and, ``UInt32.toBitVec_and, ``UInt64.toBitVec_and,
  ``UInt8.toBitVec_or, ``UInt16.toBitVec_or, ``UInt32.toBitVec_or, ``UInt64.toBitVec_or,
  ``UInt8.toBitVec_xor, ``UInt16.toBitVec_xor, ``UInt32.toBitVec_xor, ``UInt64.toBitVec_xor,
  ``UInt8.toBitVec_not, ``UInt16.toBitVec_not, ``UInt32.toBitVec_not, ``UInt64.toBitVec_not,
  ``UInt8.toBitVec_ofNat, ``UInt16.toBitVec_ofNat, ``UInt32.toBitVec_ofNat, ``UInt64.toBitVec_ofNat,
  ``UInt8.toBitVec_ofNat', ``UInt16.toBitVec_ofNat', ``UInt32.toBitVec_ofNat', ``UInt64.toBitVec_ofNat',
  ``UInt8.toBitVec_ofBitVec, ``UInt16.toBitVec_ofBitVec,
  ``UInt32.toBitVec_ofBitVec, ``UInt64.toBitVec_ofBitVec,
  ``UInt8.toBitVec_ofNatLT, ``UInt16.toBitVec_ofNatLT,
  ``UInt32.toBitVec_ofNatLT, ``UInt64.toBitVec_ofNatLT,
  ``UInt8.toBitVec_zero, ``UInt16.toBitVec_zero, ``UInt32.toBitVec_zero, ``UInt64.toBitVec_zero,
  ``UInt8.toBitVec_one, ``UInt16.toBitVec_one, ``UInt32.toBitVec_one, ``UInt64.toBitVec_one,
  ``uint8_toBitVec_shiftLeft, ``uint16_toBitVec_shiftLeft,
  ``uint32_toBitVec_shiftLeft, ``uint64_toBitVec_shiftLeft,
  ``uint8_toBitVec_shiftRight, ``uint16_toBitVec_shiftRight,
  ``uint32_toBitVec_shiftRight, ``uint64_toBitVec_shiftRight,
  ``uint8_toBitVec_ite, ``uint16_toBitVec_ite, ``uint32_toBitVec_ite, ``uint64_toBitVec_ite,
  ``uint8_toBitVec_cond, ``uint16_toBitVec_cond, ``uint32_toBitVec_cond, ``uint64_toBitVec_cond,
  ``uint8_toBitVec_ofNatClamp, ``uint16_toBitVec_ofNatClamp,
  ``uint32_toBitVec_ofNatClamp, ``uint64_toBitVec_ofNatClamp,
  ``UInt8.toBitVec_toUInt16, ``UInt8.toBitVec_toUInt32, ``UInt8.toBitVec_toUInt64,
  ``UInt16.toBitVec_toUInt8, ``UInt16.toBitVec_toUInt32, ``UInt16.toBitVec_toUInt64,
  ``UInt32.toBitVec_toUInt8, ``UInt32.toBitVec_toUInt16, ``UInt32.toBitVec_toUInt64,
  ``UInt64.toBitVec_toUInt8, ``UInt64.toBitVec_toUInt16, ``UInt64.toBitVec_toUInt32
]

/-- Build a proof of `dstTy` from `srcProof : srcTy` (used once per input assertion). -/
private def bridgeAssume (srcTy srcProof dstTy : Expr) : MetaM Expr := do
  if ← isDefEq srcTy dstTy then
    return srcProof
  -- Try a fast curated `simp only` + `exact` / `omega` / `split` bridge inside a fresh local goal.
  let mvar ← mkFreshExprMVar dstTy
  let g := mvar.mvarId!
  let (_, g) ← g.note `_hOrig srcProof
  -- Build a `Simp.Context` from `bridgeSimpLemmas`.
  let mut s : SimpTheorems := {}
  for nm in bridgeSimpLemmas do
    if (← getEnv).contains nm then
      s ← s.addConst nm
  let ctx ← Simp.mkContext (simpTheorems := #[s]) (congrTheorems := ← getSimpCongrTheorems)
  let (g?, _) ← simpTarget g ctx
  let some g := g? | return ← instantiateMVars mvar
  -- Also simplify the local `_hOrig` hypothesis.
  let hFVar := (← g.withContext getLCtx).lastDecl.get!.fvarId
  let (res?, _) ← simpLocalDecl g hFVar ctx
  let some (hFVar', g) := res? | return ← instantiateMVars mvar
  -- Check direct match (`exact hFVar'`).
  let closed ← g.withContext do
    let hTy ← hFVar'.getType
    let gTy ← g.getType
    if ← isDefEq hTy gTy then
      g.assign (Expr.fvar hFVar')
      return true
    return false
  if closed then
    return ← instantiateMVars mvar
  -- Try `omega` / `grind` directly, or `split` on `ite`s + `simp only [*, ↓reduceIte]` + `omega` / `grind`.
  try
    let gs ← Term.TermElabM.run' (Tactic.run g (do
      evalTactic (← `(tactic| first
        | omega
        | grind
        | (try (first | split at * | split); try (first | split at * | split);
           all_goals (try simp only [↓reduceIte]);
           all_goals (first | assumption | omega | grind | rfl))))))
    if gs.isEmpty then
      return ← instantiateMVars mvar
  catch _ =>
    pure ()
  -- Final fallback: `bvKernelGoal` on `srcTy → dstTy`.
  try
    let impMvar ← mkFreshExprMVar (mkForall `_ .default srcTy dstTy)
    ProofLib.BV.KernelSat.Meta.bvKernelGoal impMvar.mvarId! (useNormalize := true)
    return mkApp (← instantiateMVars impMvar) srcProof
  catch _ =>
    throwError "bv_smt: failed to bridge hypothesis\n  from: {srcTy}\n  to:   {dstTy}"

/-! ## 3. `BoolAxiom` Reconstructor -/

private def reconstructBoolAxiom (tt : TermTable) (cl : Array CertLit)
    (kind : String) (idx? : Option Nat) (term : Nat) : MetaM Expr := do
  match kind with
  | "BoolTrue" => return mkConst ``cl_bool_true
  | "BoolFalse" => return mkConst ``cl_bool_false
  | "NotElim" =>
    let .not a := tt.kinds[term]! | throwError "bv_smt: NotElim on non-Not"
    return mkApp (mkConst ``cl_not_elim) tt.exprs[a]!
  | "NotIntro" =>
    let .not a := tt.kinds[term]! | throwError "bv_smt: NotIntro on non-Not"
    return mkApp (mkConst ``cl_not_intro) tt.exprs[a]!
  | "AndElim" =>
    let .and xs := tt.kinds[term]! | throwError "bv_smt: AndElim on non-And"
    let some idx := idx? | throwError "bv_smt: AndElim missing idx"
    withClauseLam tt cl fun hyps => do
      let mut cur := hyps[0]!
      for _ in [0 : idx] do
        cur ← mkAppM ``And.right #[cur]
      if idx + 1 < xs.size then
        cur ← mkAppM ``And.left #[cur]
      return mkApp hyps[1]! cur
  | "AndIntro" =>
    let .and xs := tt.kinds[term]! | throwError "bv_smt: AndIntro on non-And"
    withClauseLam tt cl fun hyps => do
      let mut acc ←
        if xs.isEmpty then pure (mkConst ``True.intro)
        else pure hyps[xs.size]!
      for i in [0 : xs.size - 1] do
        let k := xs.size - 1 - i
        acc ← mkAppM ``And.intro #[hyps[k]!, acc]
      return mkApp hyps[0]! acc
  | "OrElim" =>
    let .or xs := tt.kinds[term]! | throwError "bv_smt: OrElim on non-Or"
    withClauseLam tt cl fun hyps => do
      if xs.isEmpty then
        return hyps[0]!
      let rec go (i : Nat) (hCur : Expr) : MetaM Expr := do
        if i + 1 ≥ xs.size then
          return mkApp hyps[i + 1]! hCur
        else
          let restTy := (← inferType hCur).getArg! 1
          withLocalDeclD ((`_or).appendIndexAfter i) restTy fun hRest => do
            let rBody ← go (i + 1) hRest
            let rLam ← mkLambdaFVars #[hRest] rBody
            mkAppM ``Or.elim #[hCur, hyps[i + 1]!, rLam]
      go 0 hyps[0]!
  | "OrIntro" =>
    let .or xs := tt.kinds[term]! | throwError "bv_smt: OrIntro on non-Or"
    let some idx := idx? | throwError "bv_smt: OrIntro missing idx"
    withClauseLam tt cl fun hyps => do
      -- Build suffix types `suf[j] = xs[j] ∨ (xs[j+1] ∨ ...)`
      let mut suf : Array Expr := Array.replicate xs.size (mkConst ``False)
      suf := suf.set! (xs.size - 1) tt.exprs[xs[xs.size - 1]!]!
      for i in [0 : xs.size - 1] do
        let j := xs.size - 2 - i
        suf := suf.set! j (mkApp2 (mkConst ``Or) tt.exprs[xs[j]!]! suf[j + 1]!)
      let mut cur := hyps[1]!
      if idx + 1 < xs.size then
        cur := mkApp3 (mkConst ``Or.inl) tt.exprs[xs[idx]!]! suf[idx + 1]! cur
      for i in [0 : idx] do
        let j := idx - 1 - i
        cur := mkApp3 (mkConst ``Or.inr) tt.exprs[xs[j]!]! suf[j + 1]! cur
      return mkApp hyps[0]! cur
  | "ImpliesElim" =>
    let .implies a b := tt.kinds[term]! | throwError "bv_smt: ImpliesElim"
    return mkApp2 (mkConst ``cl_imp_elim) tt.exprs[a]! tt.exprs[b]!
  | "ImpliesIntro1" =>
    let .implies a b := tt.kinds[term]! | throwError "bv_smt: ImpliesIntro1"
    return mkApp2 (mkConst ``cl_imp_intro1) tt.exprs[a]! tt.exprs[b]!
  | "ImpliesIntro2" =>
    let .implies a b := tt.kinds[term]! | throwError "bv_smt: ImpliesIntro2"
    return mkApp2 (mkConst ``cl_imp_intro2) tt.exprs[a]! tt.exprs[b]!
  | "XorAxiom" =>
    let .xor a b := tt.kinds[term]! | throwError "bv_smt: XorAxiom"
    let ea := tt.exprs[a]!
    let eb := tt.exprs[b]!
    match cl[0]!.pos, cl[1]!.pos, cl[2]!.pos with
    | false, true, true => return mkApp2 (mkConst ``cl_xor_1) ea eb
    | false, false, false => return mkApp2 (mkConst ``cl_xor_2) ea eb
    | true, false, true => return mkApp2 (mkConst ``cl_xor_3) ea eb
    | true, true, false => return mkApp2 (mkConst ``cl_xor_4) ea eb
    | _, _, _ => throwError "bv_smt: unexpected XorAxiom polarity"
  | "EqBoolAxiom" =>
    let .eq a b := tt.kinds[term]! | throwError "bv_smt: EqBoolAxiom"
    let ea := tt.exprs[a]!
    let eb := tt.exprs[b]!
    match cl[0]!.pos, cl[1]!.pos, cl[2]!.pos with
    | false, false, true => return mkApp2 (mkConst ``cl_eq_prop_1) ea eb
    | false, true, false => return mkApp2 (mkConst ``cl_eq_prop_2) ea eb
    | true, true, true => return mkApp2 (mkConst ``cl_eq_prop_3) ea eb
    | true, false, false => return mkApp2 (mkConst ``cl_eq_prop_4) ea eb
    | _, _, _ => throwError "bv_smt: unexpected EqBoolAxiom polarity"
  | "IteThen" | "IteElse" =>
    let .ite c t f := tt.kinds[term]! | throwError "bv_smt: Ite axiom on non-Ite"
    let ec := tt.exprs[c]!
    let et := tt.exprs[t]!
    let ef := tt.exprs[f]!
    let dec := mkApp (mkConst ``Classical.propDecidable) ec
    if tt.sorts[term]! == .bool then
      match cl[0]!.pos, cl[1]!.pos, cl[2]!.pos with
      | false, false, true => return mkApp4 (mkConst ``cl_ite_prop_1) ec et ef dec
      | false, true, false => return mkApp4 (mkConst ``cl_ite_prop_2) ec et ef dec
      | true, false, true => return mkApp4 (mkConst ``cl_ite_prop_3) ec et ef dec
      | true, true, false => return mkApp4 (mkConst ``cl_ite_prop_4) ec et ef dec
      | _, _, _ => throwError "bv_smt: unexpected Bool Ite polarity"
    else
      let ty ← inferType et
      let u ← getLevel ty
      if kind == "IteThen" then
        return mkApp5 (mkConst ``cl_ite_then [u]) ty ec dec et ef
      else
        return mkApp5 (mkConst ``cl_ite_else [u]) ty ec dec et ef
  | "EqRefl" =>
    let .eq a _ := tt.kinds[term]! | throwError "bv_smt: EqRefl on non-Eq"
    let ea := tt.exprs[a]!
    let ty ← inferType ea
    let u ← getLevel ty
    return mkApp2 (mkConst ``cl_eq_refl [u]) ty ea
  | "EqSymm" =>
    let .eq a b := tt.kinds[term]! | throwError "bv_smt: EqSymm on non-Eq"
    let ea := tt.exprs[a]!
    let eb := tt.exprs[b]!
    let ty ← inferType ea
    let u ← getLevel ty
    return mkApp3 (mkConst ``cl_eq_symm [u]) ty ea eb
  | other => throwError "bv_smt: unsupported BoolAxiom `{other}`"

/-! ## 4. CPS RUP & Outer Proof DAG Reconstructor -/

private def applyContradiction (l : CertLit) (hPos hNeg : Expr) : Expr :=
  if l.pos then mkApp hNeg hPos else mkApp hPos hNeg

/-- Reconstruct a `Rup { hints }` step as a linear-size CPS `let`-chain. -/
private def reconstructRup (tt : TermTable) (steps : Array CertStep)
    (stepFVars : Array Expr) (target : Array CertLit) (hints : Array Nat) : MetaM Expr := do
  withClauseLam tt target fun hyps => do
    let mut initKnown : Std.HashMap CertLit Expr := {}
    for i in [0 : target.size] do
      let l := target[i]!
      let inv := l.invert
      if let some existing := initKnown.get? l then
        -- Tautology target clause (`l` and `l.invert` both appear).
        return applyContradiction inv hyps[i]! existing
      initKnown := initKnown.insert inv hyps[i]!
    let mut lctx ← getLCtx
    let localInsts ← getLocalInstances
    let mut known := initKnown
    let mut unitFVars : Array Expr := #[]
    for hi in [0 : hints.size] do
      let hid := hints[hi]!
      let hintStep := steps[hid]!
      let hcl := hintStep.clause
      let hfvar := stepFVars[hid]!
      -- Check whether `hcl` is satisfied, conflicting, or unit under `known`.
      let mut satisfied := false
      let mut unitLit? : Option CertLit := none
      let mut multi := false
      for l in hcl do
        if known.contains l then
          satisfied := true
          break
        else if !known.contains l.invert then
          match unitLit? with
          | none => unitLit? := some l
          | some u =>
            if u != l then
              multi := true
              break
      if satisfied then
        continue
      if multi then
        throwError "bv_smt: RUP hint p{hid} has multiple unassigned literals"
      match unitLit? with
      | none =>
        -- All literals falsified → direct contradiction!
        let args := hcl.map fun l => known.get! l.invert
        let finalPf := mkAppN hfvar args
        return ← withLCtx lctx localInsts do
          mkLetFVars unitFVars finalPf (usedLetOnly := true) (generalizeNondepLet := false)
      | some u =>
        -- Unit propagation on `u`!
        let uNegTy := litNegProp tt u
        let unitRefut ← withLCtx lctx localInsts do
          withLocalDeclD ((`_u).appendIndexAfter hi) uNegTy fun hU => do
            let args := hcl.map fun l =>
              if l == u then hU else known.get! l.invert
            mkLambdaFVars #[hU] (mkAppN hfvar args)
        let uVal :=
          if u.pos then
            mkApp2 (mkConst ``cl_by_contra) tt.exprs[u.term]! unitRefut
          else
            unitRefut
        let uPosTy := litPosProp tt u
        let fvarId ← mkFreshFVarId
        lctx := lctx.mkLetDecl fvarId ((`_p).appendIndexAfter hi) uPosTy uVal (nondep := true)
        let hUnit := Expr.fvar fvarId
        unitFVars := unitFVars.push hUnit
        known := known.insert u hUnit
    throwError "bv_smt: RUP hints did not derive contradiction"

/-- Reconstruct one proof step given `stepFVars` for all earlier steps `0..step.id-1`. -/
private def reconstructStep (tt : TermTable) (cert : ProofCert) (enc : EncodedGoal)
    (stepFVars : Array Expr) (step : CertStep) : MetaM Expr := do
  match step.rule with
  | .assume assertIdx =>
    let (origTy, origProof) := enc.asserts[assertIdx]!
    let canonProp := tt.exprs[cert.asserts[assertIdx]!]!
    let bridged ← bridgeAssume origTy origProof canonProp
    return mkApp2 (mkConst ``cl_unit_pos) canonProp bridged
  | .rup hints =>
    reconstructRup tt cert.steps stepFVars step.clause hints
  | .boolAxiom kind idx? term =>
    reconstructBoolAxiom tt step.clause kind idx? term
  | .eufConflict eufSteps =>
    reconstructEufConflict tt step.clause eufSteps
  | .modLin lhs rhs w =>
    reconstructModLin tt step.clause lhs rhs w
  | .bitwiseEq lhs rhs w =>
    reconstructBitwiseEq tt step.clause lhs rhs w
  | .bitSlice lhs rhs w =>
    reconstructBitSlice tt step.clause lhs rhs w
  | .knownBitsDisjoint orTerm addTerm w alignHyps =>
    reconstructKnownBitsDisjoint tt step.clause orTerm addTerm w alignHyps
  | .knownBitsLeaf term w alignHyps =>
    reconstructKnownBitsLeaf tt step.clause term w alignHyps
  | .bvRewrite rule term =>
    reconstructBvRewrite tt step.clause rule term
  | .liaFarkas mults =>
    reconstructLiaFarkas tt step.clause mults
  | .intDivModEuclid dividend divisor =>
    reconstructIntDivModEuclid tt step.clause dividend divisor
  | .intSplit expr bound =>
    reconstructIntSplit tt step.clause expr bound
  | .intTrichotomy lhs rhs =>
    reconstructIntTrichotomy tt step.clause lhs rhs
  | .bvBitblastLeaf =>
    reconstructBvBitblastLeaf tt step.clause

/-- Reconstruct the entire trimmed proof DAG into a closed `Expr : False`.
    Uses an iterative `LocalContext` loop (`O(1)` MetaM recursion depth) and `nonDep := true`
    (`have`-style) bindings so large 100+ step proofs never hit `maxRecDepth`. -/
def reconstructCert (cert : ProofCert) (enc : EncodedGoal) : MetaM Expr := do
  if cert.steps.isEmpty then
    throwError "bv_smt: empty proof certificate"
  let tt ← reconstructTerms cert enc
  let mut lctx ← getLCtx
  let localInsts ← getLocalInstances
  let mut stepFVars : Array Expr := #[]
  for i in [0 : cert.steps.size] do
    let step := cert.steps[i]!
    let pf ← withLCtx lctx localInsts do
      try
        reconstructStep tt cert enc stepFVars step
      catch e =>
        throwError "bv_smt: step p{i} failed: {e.toMessageData}"
    if i + 1 == cert.steps.size then
      if !step.clause.isEmpty then
        throwError "bv_smt: final proof step does not derive empty clause"
      return ← withLCtx lctx localInsts do
        mkLetFVars stepFVars pf (usedLetOnly := true) (generalizeNondepLet := false)
    let ty := clauseType tt step.clause
    let fvarId ← mkFreshFVarId
    lctx := lctx.mkLetDecl fvarId ((`_s).appendIndexAfter i) ty pf (nondep := true)
    stepFVars := stepFVars.push (Expr.fvar fvarId)
  throwError "bv_smt: proof DAG ended without empty clause"

/-! ## 5. Bounded `AddWithCarry` / `PState` / `ConditionHolds` Pre-Normalization -/

private def isFlagTriggerConst (nm : Name) : Bool :=
  nm == ``Carbon.AddWithCarry || nm == ``Carbon.addPState || nm == ``Carbon.subPState ||
  nm == ``Carbon.logicalPState || nm == ``Carbon.adcPState || nm == ``Carbon.sbcPState ||
  nm == ``Carbon.adcVal || nm == ``Carbon.sbcVal ||
  nm == ``Arm64.AddWithCarry64 || nm == ``Arm64.AddWithCarry32 ||
  nm == ``Arm64.ConditionHolds || nm == ``Arm64.PState ||
  nm == ``Arm64.PState.n || nm == ``Arm64.PState.z ||
  nm == ``Arm64.PState.c || nm == ``Arm64.PState.v ||
  nm == ``Arm64.PState.zero || nm == ``Arm64.PState.ofBits4

private def exprHasFlags (e : Expr) : Bool :=
  (e.find? fun sub =>
    match sub with
    | .const nm _ => isFlagTriggerConst nm
    | .proj structNm _ _ => structNm == ``Arm64.PState
    | _ => false).isSome

private def goalHasFlags (g : MVarId) : MetaM Bool := g.withContext do
  if exprHasFlags (← instantiateMVars (← g.getType)) then
    return true
  for ldecl in ← getLCtx do
    if ldecl.isAuxDecl then continue
    if exprHasFlags (← instantiateMVars ldecl.type) then
      return true
    if let some v := ldecl.value? then
      if exprHasFlags (← instantiateMVars v) then
        return true
  return false

private def flagStage1Lemmas : Array Name := #[
  ``Carbon.conditionHolds_AL, ``Carbon.conditionHolds_NV,
  ``Carbon.AddWithCarry_add_fst, ``Carbon.AddWithCarry64_add_fst, ``Carbon.AddWithCarry32_add_fst,
  ``Carbon.AddWithCarry_sub_fst, ``Carbon.AddWithCarry64_sub_fst, ``Carbon.AddWithCarry32_sub_fst,
  ``Carbon.adcVal_false, ``Carbon.adcVal_true, ``Carbon.adcVal_eq,
  ``Carbon.sbcVal_true, ``Carbon.sbcVal_false, ``Carbon.sbcVal_zero_left, ``Carbon.sbcVal_eq,
  ``Carbon.addPState_c, ``Carbon.adcPState_c, ``Carbon.sbcPState_c,
  -- `SUBS`/`CMP`
  ``Carbon.conditionHolds_EQ_sub, ``Carbon.conditionHolds_NE_sub,
  ``Carbon.conditionHolds_CS_sub, ``Carbon.conditionHolds_CC_sub,
  ``Carbon.conditionHolds_HI_sub, ``Carbon.conditionHolds_LS_sub,
  ``Carbon.conditionHolds_LT_sub, ``Carbon.conditionHolds_GE_sub,
  ``Carbon.conditionHolds_GT_sub, ``Carbon.conditionHolds_LE_sub,
  ``Carbon.conditionHolds_MI_sub, ``Carbon.conditionHolds_PL_sub,
  ``Carbon.conditionHolds_EQ_subPState, ``Carbon.conditionHolds_NE_subPState,
  ``Carbon.conditionHolds_CS_subPState, ``Carbon.conditionHolds_CC_subPState,
  ``Carbon.conditionHolds_HI_subPState, ``Carbon.conditionHolds_LS_subPState,
  ``Carbon.conditionHolds_LT_subPState, ``Carbon.conditionHolds_GE_subPState,
  ``Carbon.conditionHolds_GT_subPState, ``Carbon.conditionHolds_LE_subPState,
  ``Carbon.conditionHolds_MI_subPState, ``Carbon.conditionHolds_PL_subPState,
  ``Carbon.conditionHolds_EQ_sub64, ``Carbon.conditionHolds_NE_sub64,
  ``Carbon.conditionHolds_CS_sub64, ``Carbon.conditionHolds_CC_sub64,
  ``Carbon.conditionHolds_HI_sub64, ``Carbon.conditionHolds_LS_sub64,
  ``Carbon.conditionHolds_LT_sub64, ``Carbon.conditionHolds_GE_sub64,
  ``Carbon.conditionHolds_GT_sub64, ``Carbon.conditionHolds_LE_sub64,
  ``Carbon.conditionHolds_MI_sub64, ``Carbon.conditionHolds_PL_sub64,
  ``Carbon.conditionHolds_EQ_sub32, ``Carbon.conditionHolds_NE_sub32,
  ``Carbon.conditionHolds_CS_sub32, ``Carbon.conditionHolds_CC_sub32,
  ``Carbon.conditionHolds_HI_sub32, ``Carbon.conditionHolds_LS_sub32,
  ``Carbon.conditionHolds_LT_sub32, ``Carbon.conditionHolds_GE_sub32,
  ``Carbon.conditionHolds_GT_sub32, ``Carbon.conditionHolds_LE_sub32,
  ``Carbon.conditionHolds_MI_sub32, ``Carbon.conditionHolds_PL_sub32,
  -- `ADDS`/`CMN`
  ``Carbon.conditionHolds_EQ_add, ``Carbon.conditionHolds_NE_add,
  ``Carbon.conditionHolds_CS_add, ``Carbon.conditionHolds_CC_add,
  ``Carbon.conditionHolds_MI_add, ``Carbon.conditionHolds_PL_add,
  ``Carbon.conditionHolds_EQ_addPState, ``Carbon.conditionHolds_NE_addPState,
  ``Carbon.conditionHolds_CS_addPState, ``Carbon.conditionHolds_CC_addPState,
  ``Carbon.conditionHolds_MI_addPState, ``Carbon.conditionHolds_PL_addPState,
  ``Carbon.conditionHolds_EQ_add64, ``Carbon.conditionHolds_NE_add64,
  ``Carbon.conditionHolds_CS_add64, ``Carbon.conditionHolds_CC_add64,
  ``Carbon.conditionHolds_MI_add64, ``Carbon.conditionHolds_PL_add64,
  ``Carbon.conditionHolds_EQ_add32, ``Carbon.conditionHolds_NE_add32,
  ``Carbon.conditionHolds_CS_add32, ``Carbon.conditionHolds_CC_add32,
  ``Carbon.conditionHolds_MI_add32, ``Carbon.conditionHolds_PL_add32,
  -- Logical flags
  ``Carbon.conditionHolds_EQ_logical, ``Carbon.conditionHolds_NE_logical,
  ``Carbon.conditionHolds_MI_logical, ``Carbon.conditionHolds_PL_logical,
  ``Carbon.conditionHolds_CS_logical, ``Carbon.conditionHolds_CC_logical,
  ``Carbon.conditionHolds_VS_logical, ``Carbon.conditionHolds_VC_logical,
  ``Carbon.conditionHolds_HI_logical, ``Carbon.conditionHolds_LS_logical,
  ``Carbon.conditionHolds_GE_logical, ``Carbon.conditionHolds_LT_logical,
  ``Carbon.conditionHolds_EQ_logicalPState, ``Carbon.conditionHolds_NE_logicalPState,
  ``Carbon.conditionHolds_MI_logicalPState, ``Carbon.conditionHolds_PL_logicalPState,
  ``Carbon.conditionHolds_CS_logicalPState, ``Carbon.conditionHolds_CC_logicalPState,
  ``Carbon.conditionHolds_VS_logicalPState, ``Carbon.conditionHolds_VC_logicalPState,
  ``Carbon.conditionHolds_HI_logicalPState, ``Carbon.conditionHolds_LS_logicalPState,
  ``Carbon.conditionHolds_GE_logicalPState, ``Carbon.conditionHolds_LT_logicalPState
]

private def flagBoolSimpLemmas : Array Name := #[
  ``Bool.not_true, ``Bool.not_false,
  ``Bool.and_true, ``Bool.true_and, ``Bool.and_false, ``Bool.false_and,
  ``Bool.or_true, ``Bool.true_or, ``Bool.or_false, ``Bool.false_or,
  ``Bool.toNat_true, ``Bool.toNat_false,
  ``Bool.false_eq_true, ``ite_true, ``ite_false, ``eq_self
]

private def flagUnfoldDefs : Array Name := #[
  ``Arm64.ConditionHolds,
  ``Carbon.addPState, ``Carbon.subPState, ``Carbon.adcPState, ``Carbon.sbcPState,
  ``Carbon.logicalPState, ``Carbon.adcVal, ``Carbon.sbcVal,
  ``Carbon.AddWithCarry, ``Arm64.AddWithCarry64, ``Arm64.AddWithCarry32,
  ``Arm64.PState.zero, ``Arm64.PState.ofBits4
]

private def runBoundedSimpAll (g : MVarId) (lemmas : Array Name) (unfolds : Array Name := #[])
    (maxSteps : Nat := 10000) : MetaM (Option MVarId) := do
  let env ← getEnv
  let mut s : SimpTheorems := {}
  for nm in lemmas do
    if env.contains nm then
      try s ← s.addConst nm catch _ => pure ()
  for nm in unfolds do
    if env.contains nm then
      try s ← s.addDeclToUnfold nm catch _ => pure ()
  let cfg : Simp.Config := { maxSteps, failIfUnchanged := false }
  let ctx ← Simp.mkContext cfg (simpTheorems := #[s]) (congrTheorems := ← getSimpCongrTheorems)
  let propFVars ← g.withContext do
    let mut fvs : Array FVarId := #[]
    for ldecl in ← getLCtx do
      if ldecl.isAuxDecl || ldecl.isImplementationDetail then continue
      if ← isProp ldecl.type then
        fvs := fvs.push ldecl.fvarId
    pure fvs
  let (res?, _) ← simpGoal g ctx (fvarIdsToSimp := propFVars) (simplifyTarget := true)
  return res?.map (·.2)

/-- Fast, bounded pre-normalization for goals mentioning `AddWithCarry`, `PState`, or
    `ConditionHolds`. Zero overhead when the goal/hypotheses do not mention them. -/
private def preNormalizeFlags (g : MVarId) : MetaM (Option MVarId) := do
  if !(← goalHasFlags g) then
    return some g
  -- Pass 1: semantic `ProofLib.BV.Flags` lemmas (preserves compact `BitVec` comparisons).
  let some g ← runBoundedSimpAll g (flagStage1Lemmas ++ flagBoolSimpLemmas) #[] 10000 | return none
  if !(← goalHasFlags g) then
    return some g
  -- Pass 2: unfold `ConditionHolds` to `.n`/`.z`/`.c`/`.v` and re-apply semantic flag lemmas.
  let some g ← runBoundedSimpAll g (flagStage1Lemmas ++ flagBoolSimpLemmas)
    #[``Arm64.ConditionHolds] 12000 | return none
  if !(← goalHasFlags g) then
    return some g
  -- Pass 3: unfold remaining `AddWithCarry*` / `*PState` into pure `BitVec` / `Bool` expressions.
  runBoundedSimpAll g (flagBoolSimpLemmas ++ #[``Arm64.PState.ext_iff]) flagUnfoldDefs 20000

/-! ## 6. Top-Level `bv_smt` Tactic -/

/-- Close a single Lean goal `g` using `bv-smt` + kernel-checked proof reconstruction.
    When `timeoutMsOverride?` is provided and `proofLib.bv.smtTimeoutMs` is not explicitly set,
    `timeoutMsOverride?` overrides the default timeout. -/
def bvSmtGoal (g : MVarId) (timeoutMsOverride? : Option Nat := none) : MetaM Unit := do
  let (_, g) ← g.intros
  let some g ← preNormalizeFlags g | return
  let some gFalse ← g.falseOrByContra | return
  let enc ← encodeFalseGoal gFalse
  let trace := proofLib.bv.smtTrace.get (← getOptions)
  if trace then
    logInfo m!"bv_smt SMT-LIB2 ({enc.asserts.size} asserts, abstracted={enc.hasAbstractedTerms}):\n{enc.script}"
  let cert ← runBvSmt enc.script enc.hasAbstractedTerms timeoutMsOverride?
  if trace then
    logInfo m!"bv_smt UNSAT: {cert.terms.size} terms, {cert.steps.size} trimmed steps"
  let proofFalse ← gFalse.withContext (reconstructCert cert enc)
  gFalse.assign proofFalse

/-- Kernel-checked proof-producing BitVector + LIA + EUF SMT tactic
    (zero `Lean.ofReduceBool`, strictly `[propext, Classical.choice, Quot.sound]`). -/
syntax (name := bvSmtTac) "bv_smt" : tactic

@[tactic bvSmtTac]
def evalBvSmt : Tactic := fun _ => do
  let g ← getMainGoal
  bvSmtGoal g
  replaceMainGoal []

end ProofLib.BV.BvSmt
