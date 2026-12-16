// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Compact ~20-rule proof certificate representation for `bv-smt`.
//!
//! Every `ProofStep` proves a disjunction of `Lit`s (`clause`); the final step proves the empty
//! clause `[]` (`False`). Rules match 1-to-1 to the hybrid Lean 4 importer (`ProofLib/BV/BvSmt.lean`)
//! and verified small-scale reflective leaf checkers (`CertCheck.lean`, `BitSliceCert.lean`).

use crate::ast::{Lit, Sort, TermDb, TermId, TermKind};
use crate::bigint::BigInt;
use serde::{Deserialize, Serialize};

/// Unique proof step index inside a `ProofLog` / `ProofCert`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug, Serialize, Deserialize)]
pub struct StepId(pub u32);

/// Atomic Tseitin / Boolean / `ite` tautology kinds.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
pub enum BoolAxiomKind {
    BoolTrue,
    BoolFalse,
    NotElim,
    NotIntro,
    AndElim { idx: usize },
    AndIntro,
    OrElim,
    OrIntro { idx: usize },
    ImpliesElim,
    ImpliesIntro1,
    ImpliesIntro2,
    XorAxiom,
    EqBoolAxiom,
    IteThen,
    IteElse,
    /// `(= t t)` reflexivity tautology.
    EqRefl,
    /// `(= a b) -> (= b a)` symmetry tautology.
    EqSymm,
}

/// Curated word-level BV rewrite / bridge axiom kinds.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
pub enum BvRewriteRule {
    /// Ground constant evaluation `[+(= lhs rhs)]` or `[+p]` / `[-p]`.
    EvalConst,
    /// `(bvadd (bvand x y) (bvor x y)) = (bvadd x y)`.
    AndAddOr,
    /// `0 <= bv2nat(x)` or `bv2nat(x) <= 2^w - 1`.
    Bv2NatRange,
    /// `bv2nat((_ bvC w)) = C`.
    Bv2NatConst,
    /// `bv2nat(a + b) = bv2nat(a) + bv2nat(b)` or `bv2nat(a) + bv2nat(b) - 2^w` (wrap split).
    Bv2NatAddSplit,
    /// `bv2nat(a - b) = bv2nat(a) - bv2nat(b)` or `bv2nat(a) + 2^w - bv2nat(b)` (borrow split).
    Bv2NatSubSplit,
    /// `bv2nat((_ zero_extend k) x) = bv2nat(x)`.
    Bv2NatZeroExt,
    /// `bv2nat((_ extract (k-1) 0) x) = mod (bv2nat x) 2^k`.
    Bv2NatExtractLo,
    /// `bv2nat((_ extract hi lo) x) = mod (div (bv2nat x) 2^lo) 2^(hi - lo + 1)`.
    Bv2NatExtract,
    /// `bv2nat(concat a b) = bv2nat(a) * 2^wb + bv2nat(b)`.
    Bv2NatConcat,
    /// `bv2nat(bvlshr x k) = div (bv2nat x) 2^k` for constant `k`.
    Bv2NatLShrConst,
    /// `bv2nat(bvshl x k) = mod (bv2nat x * 2^k) 2^w` for constant `k`.
    Bv2NatShlConst,
    /// `bv2nat(bvand x (2^k - 1)) = mod (bv2nat x) 2^k`.
    Bv2NatMaskPow2,
    /// `bv2nat(bvand x ~(2^k - 1)) = (div (bv2nat x) 2^k) * 2^k`.
    Bv2NatAlignPow2,
    /// `bv2nat(bvnot x) = (2^w - 1) - bv2nat(x)`.
    Bv2NatNot,
    /// `bv2nat(bvneg x) = 0` (when `x = 0`) or `2^w - bv2nat(x)` (when `x != 0`).
    Bv2NatNegSplit,
    /// `bv2nat(bvmul a c) = mod (bv2nat(a) * c) 2^w` (or bounded exact product).
    Bv2NatMulConst,
    /// `bv2nat((_ int2bv w) x) = mod x 2^w`.
    Int2BvMod,
    /// `(= a b) <-> (= (bv2nat a) (bv2nat b))`.
    BvEqBridge,
    /// `bvult`/`bvule`/`bvslt`/`bvsle` bridged to `Int` comparison on `bv2nat`.
    BvCmpBridge,
    /// `bv2nat((_ sign_extend k) x)` split on MSB (`bv2nat x < 2^(w-1)`).
    Bv2NatSignExtSplit,
    /// `bvor x (2^k)` split on bit `k` of `x`.
    BvOrPow2Split,
}

/// Proof-forest justification step inside an EUF conflict clause.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
pub enum EufStep {
    Refl(TermId),
    AssumedEq { lhs: TermId, rhs: TermId },
    Symm(usize),
    Trans(usize, usize),
    Cong { lhs: TermId, rhs: TermId, arg_steps: Vec<usize> },
}

/// A single step in the ~20-rule proof calculus.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
pub enum ProofRule {
    /// Original input assertion `asserts[idx]`.
    Assume { assert_idx: u32 },
    /// Reverse Unit Propagation (binary/chain resolution) from earlier clauses.
    Rup { hints: Vec<StepId> },
    /// Tseitin / Boolean / `ite` tautology clause.
    BoolAxiom { kind: BoolAxiomKind, term: TermId },
    /// EUF congruence/equality conflict clause (`[-eq_1, ..., -eq_k, +concl]` or `[-eq_1, ..., -P(a), +P(b)]`).
    EufConflict { steps: Vec<EufStep> },
    /// Modular `2^w` linear identity `[+(= lhs rhs)]` (checked by `CertCheck.checkModLin_sound`).
    ModLin { lhs: TermId, rhs: TermId, width: u32 },
    /// Width-parametric uniform bitwise identity `[+(= lhs rhs)]` (`BitSliceCert.checkBitwiseEq_sound`).
    BitwiseEq { lhs: TermId, rhs: TermId, width: u32 },
    /// Fixed-width bit-slice identity `[+(= lhs rhs)]` (`BitSliceCert.checkSliceEq_sound`).
    BitSlice { lhs: TermId, rhs: TermId, width: u32 },
    /// Known-bits disjoint-OR: `[...align_hyps_neg, +(= (bvor a b) (bvadd a b))]` (`CertCheck.checkKbDisjoint_or_eq_add`).
    KnownBitsDisjoint {
        or_term: TermId,
        add_term: TermId,
        width: u32,
        /// `(bv_var, align_pow2_k, hyp_lit)` entries giving `bv2nat(var) mod 2^k = 0`.
        align_hyps: Vec<(TermId, u32, Lit)>,
    },
    /// Known-bits constant determination or contradiction (`CertCheck.checkKbConst_sound` / `checkKbContra_sound`).
    KnownBitsLeaf {
        term: TermId,
        width: u32,
        align_hyps: Vec<(TermId, u32, Lit)>,
    },
    /// Word-level BV algebraic / bridge axiom.
    BvRewrite { rule: BvRewriteRule, term: TermId },
    /// Exact nonnegative integer Farkas refutation (`CertCheck.checkFarkas_sound`).
    /// For clause `[-L_0, ..., -L_{m-1}]`, `mults[i] >= 0` certifies `sum mults[i] * ineq(L_i) => 0 < c`.
    LiaFarkas { mults: Vec<BigInt> },
    /// Euclidean division/modulo axiom for constant divisor `k > 0`:
    /// `a = k * (div a k) + (mod a k)`, `0 <= mod a k`, `mod a k <= k - 1`.
    IntDivModEuclid { dividend: TermId, divisor: BigInt },
    /// Integer branch-and-bound split tautology `[+(x <= bound), +(bound + 1 <= x)]`.
    IntSplit { expr: TermId, bound: BigInt },
    /// Integer trichotomy tautology `[+(= lhs rhs), +(< lhs rhs), +(< rhs lhs)]`.
    IntTrichotomy { lhs: TermId, rhs: TermId },
    /// Localized fixed-width `QF_BV` leaf delegated to `ProofLib.BV.KernelSat` direct-CPS replay.
    BvBitblastLeaf,
}

/// One recorded step in the proof DAG.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
pub struct ProofStep {
    pub id: StepId,
    pub clause: Vec<Lit>,
    pub rule: ProofRule,
}

/// Complete self-contained proof certificate (terms + assertions + trimmed proof DAG).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProofCert {
    pub terms: Vec<(TermId, Sort, TermKind)>,
    pub asserts: Vec<TermId>,
    pub steps: Vec<ProofStep>,
}

/// Append-only proof builder used during CDCL(T) search.
#[derive(Default, Clone, Debug)]
pub struct ProofLog {
    pub steps: Vec<ProofStep>,
}

impl ProofLog {
    pub fn new() -> Self {
        Self { steps: Vec::new() }
    }

    pub fn add(&mut self, clause: Vec<Lit>, rule: ProofRule) -> StepId {
        let id = StepId(self.steps.len() as u32);
        self.steps.push(ProofStep { id, clause, rule });
        id
    }

    pub fn get(&self, id: StepId) -> &ProofStep {
        &self.steps[id.0 as usize]
    }
}

impl ProofCert {
    /// Render a compact human-readable S-expression representation for debugging.
    pub fn fmt_sexpr(&self, db: &TermDb) -> String {
        let mut out = String::new();
        for s in &self.steps {
            let lits: Vec<String> = s
                .clause
                .iter()
                .map(|l| {
                    let t = db.fmt_smt(l.term);
                    if l.pos { t } else { format!("(not {t})") }
                })
                .collect();
            out.push_str(&format!(
                "(step p{} (cl {}) :rule {:?})\n",
                s.id.0,
                lits.join(" "),
                s.rule
            ));
        }
        out
    }
}
