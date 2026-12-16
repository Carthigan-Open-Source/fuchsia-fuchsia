// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! CDCL(T) SMT solver orchestrator combining SAT, EUF, Word-Level BV, LIA Simplex/Farkas,
//! and localized `BvBitblastLeaf` fallback.

use crate::ast::{Lit, Sort, TermDb, TermId, TermKind};
use crate::bigint::BigInt;
use crate::bitblast::{BitblastResult, check_qf_bv_leaf};
use crate::bv::{bv_word_lemmas, check_bit_slice, check_bitwise_eq, check_mod_lin};
use crate::euf::EufGraph;
use crate::lia::{LiaOutcome, check_lia};
use crate::parser::Problem;
use crate::proof::{BoolAxiomKind, ProofCert, ProofLog, ProofRule, StepId};
use crate::sat::{SatOutcome, SatSolver, TheoryResult};
use crate::verify::{trim_proof, verify_proof};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

#[inline]
fn is_timed_out(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

/// Configuration for the `bv-smt` solver.
#[derive(Clone, Debug)]
pub struct SolverConfig {
    pub max_conflicts: u64,
    pub max_splits: u32,
    pub timeout_ms: Option<u64>,
    pub cadical_path: Option<String>,
    pub enable_bitblast: bool,
    pub verify_output_proof: bool,
}

impl Default for SolverConfig {
    fn default() -> Self {
        Self {
            max_conflicts: 20_000,
            max_splits: 64,
            timeout_ms: None,
            cadical_path: None,
            enable_bitblast: true,
            verify_output_proof: false,
        }
    }
}

/// Top-level solver result.
#[derive(Clone, Debug)]
pub enum SolveResult {
    Unsat { cert: ProofCert },
    Sat { model: HashMap<String, String> },
    Unknown(String),
}

/// Tseitin-encode a Boolean term (and recursively its subterms, including `ite` axioms).
fn encode_term_axioms(
    db: &mut TermDb,
    root: TermId,
    encoded: &mut HashSet<TermId>,
    proof: &mut ProofLog,
    out: &mut Vec<(Vec<Lit>, StepId)>,
) {
    let mut stack = vec![root];
    while let Some(t) = stack.pop() {
        if !encoded.insert(t) {
            continue;
        }
        let kind = db.kind(t).clone();
        // Visit all children first so nested `ite` and Bool terms get encoded too.
        match &kind {
            TermKind::BoolConst(true) => {
                let sid = proof.add(
                    vec![Lit::pos(t)],
                    ProofRule::BoolAxiom { kind: BoolAxiomKind::BoolTrue, term: t },
                );
                out.push((vec![Lit::pos(t)], sid));
            }
            TermKind::BoolConst(false) => {
                let sid = proof.add(
                    vec![Lit::neg(t)],
                    ProofRule::BoolAxiom { kind: BoolAxiomKind::BoolFalse, term: t },
                );
                out.push((vec![Lit::neg(t)], sid));
            }
            TermKind::Not(a) => {
                let c1 = vec![Lit::neg(t), Lit::neg(*a)];
                let s1 = proof.add(
                    c1.clone(),
                    ProofRule::BoolAxiom { kind: BoolAxiomKind::NotElim, term: t },
                );
                let c2 = vec![Lit::pos(t), Lit::pos(*a)];
                let s2 = proof.add(
                    c2.clone(),
                    ProofRule::BoolAxiom { kind: BoolAxiomKind::NotIntro, term: t },
                );
                out.push((c1, s1));
                out.push((c2, s2));
                stack.push(*a);
            }
            TermKind::And(xs) => {
                for (idx, &x) in xs.iter().enumerate() {
                    let c = vec![Lit::neg(t), Lit::pos(x)];
                    let s = proof.add(
                        c.clone(),
                        ProofRule::BoolAxiom { kind: BoolAxiomKind::AndElim { idx }, term: t },
                    );
                    out.push((c, s));
                    stack.push(x);
                }
                let mut intro = Vec::with_capacity(xs.len() + 1);
                intro.push(Lit::pos(t));
                for &x in xs {
                    intro.push(Lit::neg(x));
                }
                let s = proof.add(
                    intro.clone(),
                    ProofRule::BoolAxiom { kind: BoolAxiomKind::AndIntro, term: t },
                );
                out.push((intro, s));
            }
            TermKind::Or(xs) => {
                let mut elim = Vec::with_capacity(xs.len() + 1);
                elim.push(Lit::neg(t));
                for &x in xs {
                    elim.push(Lit::pos(x));
                }
                let s = proof.add(
                    elim.clone(),
                    ProofRule::BoolAxiom { kind: BoolAxiomKind::OrElim, term: t },
                );
                out.push((elim, s));
                for (idx, &x) in xs.iter().enumerate() {
                    let c = vec![Lit::pos(t), Lit::neg(x)];
                    let s = proof.add(
                        c.clone(),
                        ProofRule::BoolAxiom { kind: BoolAxiomKind::OrIntro { idx }, term: t },
                    );
                    out.push((c, s));
                    stack.push(x);
                }
            }
            TermKind::Implies(a, b) => {
                let c1 = vec![Lit::neg(t), Lit::neg(*a), Lit::pos(*b)];
                let s1 = proof.add(
                    c1.clone(),
                    ProofRule::BoolAxiom { kind: BoolAxiomKind::ImpliesElim, term: t },
                );
                let c2 = vec![Lit::pos(t), Lit::pos(*a)];
                let s2 = proof.add(
                    c2.clone(),
                    ProofRule::BoolAxiom { kind: BoolAxiomKind::ImpliesIntro1, term: t },
                );
                let c3 = vec![Lit::pos(t), Lit::neg(*b)];
                let s3 = proof.add(
                    c3.clone(),
                    ProofRule::BoolAxiom { kind: BoolAxiomKind::ImpliesIntro2, term: t },
                );
                out.push((c1, s1));
                out.push((c2, s2));
                out.push((c3, s3));
                stack.push(*a);
                stack.push(*b);
            }
            TermKind::Xor(a, b) => {
                for cl in [
                    vec![Lit::neg(t), Lit::pos(*a), Lit::pos(*b)],
                    vec![Lit::neg(t), Lit::neg(*a), Lit::neg(*b)],
                    vec![Lit::pos(t), Lit::neg(*a), Lit::pos(*b)],
                    vec![Lit::pos(t), Lit::pos(*a), Lit::neg(*b)],
                ] {
                    let s = proof.add(
                        cl.clone(),
                        ProofRule::BoolAxiom { kind: BoolAxiomKind::XorAxiom, term: t },
                    );
                    out.push((cl, s));
                }
                stack.push(*a);
                stack.push(*b);
            }
            TermKind::Eq(a, b) => {
                if db.sort(*a) == &Sort::Bool {
                    for cl in [
                        vec![Lit::neg(t), Lit::neg(*a), Lit::pos(*b)],
                        vec![Lit::neg(t), Lit::pos(*a), Lit::neg(*b)],
                        vec![Lit::pos(t), Lit::pos(*a), Lit::pos(*b)],
                        vec![Lit::pos(t), Lit::neg(*a), Lit::neg(*b)],
                    ] {
                        let s = proof.add(
                            cl.clone(),
                            ProofRule::BoolAxiom { kind: BoolAxiomKind::EqBoolAxiom, term: t },
                        );
                        out.push((cl, s));
                    }
                }
                stack.push(*a);
                stack.push(*b);
            }
            TermKind::Ite { cond, then_br, else_br } => {
                if db.sort(t) == &Sort::Bool {
                    // Boolean ITE Tseitin definition.
                    for cl in [
                        vec![Lit::neg(*cond), Lit::neg(t), Lit::pos(*then_br)],
                        vec![Lit::neg(*cond), Lit::pos(t), Lit::neg(*then_br)],
                        vec![Lit::pos(*cond), Lit::neg(t), Lit::pos(*else_br)],
                        vec![Lit::pos(*cond), Lit::pos(t), Lit::neg(*else_br)],
                    ] {
                        let s = proof.add(
                            cl.clone(),
                            ProofRule::BoolAxiom { kind: BoolAxiomKind::IteThen, term: t },
                        );
                        out.push((cl, s));
                    }
                } else {
                    // Theory ITE lifting: cond -> (ite = then_br), !cond -> (ite = else_br).
                    let eq_then = db.mk_eq(t, *then_br);
                    let eq_else = db.mk_eq(t, *else_br);
                    let c1 = vec![Lit::neg(*cond), Lit::pos(eq_then)];
                    let s1 = proof.add(
                        c1.clone(),
                        ProofRule::BoolAxiom { kind: BoolAxiomKind::IteThen, term: t },
                    );
                    let c2 = vec![Lit::pos(*cond), Lit::pos(eq_else)];
                    let s2 = proof.add(
                        c2.clone(),
                        ProofRule::BoolAxiom { kind: BoolAxiomKind::IteElse, term: t },
                    );
                    out.push((c1, s1));
                    out.push((c2, s2));
                }
                stack.push(*cond);
                stack.push(*then_br);
                stack.push(*else_br);
            }
            TermKind::UfApp { args, .. } | TermKind::IntAdd(args) | TermKind::IntMul(args) => {
                for &a in args {
                    stack.push(a);
                }
            }
            TermKind::IntSub(a, b)
            | TermKind::IntDiv(a, b)
            | TermKind::IntMod(a, b)
            | TermKind::IntLt(a, b)
            | TermKind::IntLe(a, b)
            | TermKind::BvAdd(a, b)
            | TermKind::BvSub(a, b)
            | TermKind::BvMul(a, b)
            | TermKind::BvUDiv(a, b)
            | TermKind::BvURem(a, b)
            | TermKind::BvSDiv(a, b)
            | TermKind::BvSRem(a, b)
            | TermKind::BvSMod(a, b)
            | TermKind::BvAnd(a, b)
            | TermKind::BvOr(a, b)
            | TermKind::BvXor(a, b)
            | TermKind::BvShl(a, b)
            | TermKind::BvLShr(a, b)
            | TermKind::BvAShr(a, b)
            | TermKind::BvConcat(a, b)
            | TermKind::BvULt(a, b)
            | TermKind::BvULe(a, b)
            | TermKind::BvSLt(a, b)
            | TermKind::BvSLe(a, b) => {
                stack.push(*a);
                stack.push(*b);
            }
            TermKind::IntNeg(a)
            | TermKind::BvNeg(a)
            | TermKind::BvNot(a)
            | TermKind::BvExtract { x: a, .. }
            | TermKind::BvZeroExt { x: a, .. }
            | TermKind::BvSignExt { x: a, .. }
            | TermKind::BvRotL { x: a, .. }
            | TermKind::BvRotR { x: a, .. }
            | TermKind::Bv2Nat(a)
            | TermKind::Int2Bv { x: a, .. } => {
                stack.push(*a);
            }
            TermKind::IntConst(_) | TermKind::BvConst { .. } | TermKind::Var { .. } => {}
        }
    }
}

/// Check if any pair `(a', b')` across EUF equivalence classes of either a negated BV equality
/// `-(= a b)` OR distinct BV arguments to the same `UfApp` symbol can be closed directly by
/// `ModLin`, `BitwiseEq`, or `BitSlice`.
fn check_euf_bv_word_bridges(
    db: &mut TermDb,
    euf: &EufGraph,
    trail: &[Lit],
    emitted: &mut HashSet<String>,
    deadline: Option<Instant>,
    proof: &mut ProofLog,
) -> Vec<(Vec<Lit>, StepId)> {
    let mut out = Vec::new();
    // Group all registered BV terms by EUF representative.
    let mut classes: HashMap<TermId, Vec<TermId>> = HashMap::new();
    let mut uf_by_name: HashMap<String, Vec<Vec<TermId>>> = HashMap::new();
    for id in db.all_ids() {
        if db.bv_width(id).is_some() {
            let rep = euf.find(id);
            classes.entry(rep).or_default().push(id);
        }
        if let TermKind::UfApp { name, args, .. } = db.kind(id) {
            uf_by_name.entry(name.clone()).or_default().push(args.clone());
        }
    }

    let mut pairs_to_check: Vec<(TermId, TermId, u32)> = Vec::new();
    for &lit in trail {
        if lit.pos {
            continue;
        }
        if let TermKind::Eq(a, b) = *db.kind(lit.term)
            && let Some(w) = db.bv_width(a)
        {
            pairs_to_check.push((a, b, w));
        }
    }
    for app_args_list in uf_by_name.values() {
        for i in 0..app_args_list.len() {
            for j in (i + 1)..app_args_list.len() {
                if app_args_list[i].len() == app_args_list[j].len() {
                    for (&a, &b) in app_args_list[i].iter().zip(app_args_list[j].iter()) {
                        if let Some(w) = db.bv_width(a) {
                            pairs_to_check.push((a, b, w));
                        }
                    }
                }
            }
        }
    }

    for (a, b, w) in pairs_to_check {
        if is_timed_out(deadline) {
            return out;
        }
        let ra = euf.find(a);
        let rb = euf.find(b);
        if ra == rb {
            continue;
        }
        let ca = classes.get(&ra).cloned().unwrap_or_else(|| vec![a]);
        let cb = classes.get(&rb).cloned().unwrap_or_else(|| vec![b]);
        'outer: for &ta in &ca {
            for &tb in &cb {
                let key = format!("bv_eq_bridge:{}:{}:{}", ta.0.min(tb.0), ta.0.max(tb.0), w);
                if emitted.contains(&key) {
                    continue;
                }
                if check_mod_lin(db, ta, tb, w) {
                    emitted.insert(key);
                    let eq_t = db.mk_eq(ta, tb);
                    let cl = vec![Lit::pos(eq_t)];
                    let sid = proof.add(cl.clone(), ProofRule::ModLin { lhs: ta, rhs: tb, width: w });
                    out.push((cl, sid));
                    break 'outer;
                }
                if check_bitwise_eq(db, ta, tb, w) {
                    emitted.insert(key);
                    let eq_t = db.mk_eq(ta, tb);
                    let cl = vec![Lit::pos(eq_t)];
                    let sid = proof.add(cl.clone(), ProofRule::BitwiseEq { lhs: ta, rhs: tb, width: w });
                    out.push((cl, sid));
                    break 'outer;
                }
                if check_bit_slice(db, ta, tb, w) {
                    emitted.insert(key);
                    let eq_t = db.mk_eq(ta, tb);
                    let cl = vec![Lit::pos(eq_t)];
                    let sid = proof.add(cl.clone(), ProofRule::BitSlice { lhs: ta, rhs: tb, width: w });
                    out.push((cl, sid));
                    break 'outer;
                }
            }
        }
    }
    out
}

/// Build an integer linear combination term `sum c_j * x_j` in `db`.
fn mk_int_lin_term(db: &mut TermDb, coeffs: &[(TermId, BigInt)]) -> TermId {
    let mut terms = Vec::with_capacity(coeffs.len());
    for (v, c) in coeffs {
        if c == &BigInt::one() {
            terms.push(*v);
        } else if c == &BigInt::from_i64(-1) {
            terms.push(db.mk(TermKind::IntNeg(*v)));
        } else {
            let ck = db.mk_int(c.clone());
            terms.push(db.mk(TermKind::IntMul(vec![ck, *v])));
        }
    }
    if terms.is_empty() {
        db.mk_int(BigInt::zero())
    } else if terms.len() == 1 {
        terms[0]
    } else {
        db.mk(TermKind::IntAdd(terms))
    }
}

/// Nelson-Oppen LIA -> EUF equality sharing: if two distinct-EUF-class `Sort::Int` terms
/// appearing as arguments to `UfApp` (or as linear leaves inside `UfApp` args) receive the same
/// integer value in `int_model`, emit an `IntTrichotomy` split so EUF learns implied equalities.
fn nelson_oppen_int_sharing(
    db: &mut TermDb,
    euf: &EufGraph,
    int_model: &HashMap<TermId, BigInt>,
    emitted: &mut HashSet<String>,
    deadline: Option<Instant>,
    proof: &mut ProofLog,
) -> Vec<(Vec<Lit>, StepId)> {
    let mut shared_ints: Vec<TermId> = Vec::new();
    let mut seen: HashSet<TermId> = HashSet::new();
    let mut stack: Vec<TermId> = Vec::new();
    for id in db.all_ids() {
        if let TermKind::UfApp { args, .. } = db.kind(id) {
            for &a in args {
                if db.sort(a) == &Sort::Int {
                    stack.push(a);
                }
            }
        }
    }
    while let Some(t) = stack.pop() {
        if !seen.insert(t) {
            continue;
        }
        shared_ints.push(t);
        match db.kind(t).clone() {
            TermKind::IntAdd(xs) | TermKind::IntMul(xs) => stack.extend(xs),
            TermKind::IntSub(a, b) => {
                stack.push(a);
                stack.push(b);
            }
            TermKind::IntNeg(a) => stack.push(a),
            _ => {}
        }
    }
    if shared_ints.len() < 2 {
        return Vec::new();
    }
    let eval_lin = |db: &TermDb, t: TermId| -> BigInt {
        let (cs, mut acc) = crate::lia::linearize_int(db, t);
        for (v, c) in cs {
            let val = int_model.get(&v).cloned().unwrap_or_else(BigInt::zero);
            acc = &acc + &(&c * &val);
        }
        acc
    };
    let mut by_val: HashMap<BigInt, Vec<TermId>> = HashMap::new();
    for &t in &shared_ints {
        by_val.entry(eval_lin(db, t)).or_default().push(t);
    }
    let mut out = Vec::new();
    let mut checks: usize = 0;
    for group in by_val.values() {
        if group.len() < 2 {
            continue;
        }
        for i in 0..group.len() {
            for j in (i + 1)..group.len() {
                checks += 1;
                if (checks & 0x3f) == 0 && is_timed_out(deadline) {
                    return out;
                }
                let a = group[i];
                let b = group[j];
                if euf.are_equal(a, b) {
                    continue;
                }
                let key = format!("no_int_tri:{}:{}", a.0.min(b.0), a.0.max(b.0));
                if !emitted.insert(key) {
                    continue;
                }
                let eq = db.mk_eq(a, b);
                let lt1 = db.mk_int_lt(a, b);
                let lt2 = db.mk_int_lt(b, a);
                let cl = vec![Lit::pos(eq), Lit::pos(lt1), Lit::pos(lt2)];
                let sid = proof.add(cl.clone(), ProofRule::IntTrichotomy { lhs: a, rhs: b });
                out.push((cl, sid));
                return out; // One split at a time to keep search tight.
            }
        }
    }
    out
}

/// Evaluate a term in a candidate model to verify SAT soundness (returns `None` on unsupported ops).
fn term_contains_uf(db: &TermDb, root: TermId) -> bool {
    let mut stack = vec![root];
    let mut seen = HashSet::new();
    while let Some(t) = stack.pop() {
        if !seen.insert(t) {
            continue;
        }
        if matches!(db.kind(t), TermKind::UfApp { .. }) {
            return true;
        }
        for c in db.children(t) {
            stack.push(c);
        }
    }
    false
}

fn term_has_unmodeled_op(db: &TermDb, root: TermId) -> bool {
    let mut stack = vec![root];
    let mut seen = HashSet::new();
    while let Some(t) = stack.pop() {
        if !seen.insert(t) {
            continue;
        }
        match db.kind(t) {
            TermKind::BvUDiv(_, _)
            | TermKind::BvURem(_, _)
            | TermKind::BvSDiv(_, _)
            | TermKind::BvSRem(_, _)
            | TermKind::BvSMod(_, _) => return true,
            TermKind::IntDiv(_, b) | TermKind::IntMod(_, b) => {
                if !matches!(db.kind(*b), TermKind::IntConst(k) if k.is_pos()) {
                    return true;
                }
            }
            _ => {}
        }
        for c in db.children(t) {
            stack.push(c);
        }
    }
    false
}

fn eval_term_in_model(
    db: &TermDb,
    t: TermId,
    bool_vals: &HashMap<TermId, bool>,
    int_vals: &HashMap<TermId, BigInt>,
    bv_vals: &HashMap<TermId, BigInt>,
    memo: &mut HashMap<TermId, ModelVal>,
) -> Option<ModelVal> {
    if let Some(v) = memo.get(&t) {
        return Some(v.clone());
    }
    let val = match db.kind(t) {
        TermKind::BoolConst(b) => ModelVal::Bool(*b),
        TermKind::IntConst(n) => ModelVal::Int(n.clone()),
        TermKind::BvConst { width, val } => ModelVal::Bv(*width, val.mod_pow2(*width)),
        TermKind::Var { sort, .. } => match sort {
            Sort::Bool => ModelVal::Bool(*bool_vals.get(&t).unwrap_or(&false)),
            Sort::Int => ModelVal::Int(int_vals.get(&t).cloned().unwrap_or_else(BigInt::zero)),
            Sort::Bv(w) => ModelVal::Bv(
                *w,
                bv_vals.get(&t).cloned().unwrap_or_else(BigInt::zero).mod_pow2(*w),
            ),
        },
        TermKind::Not(a) => {
            ModelVal::Bool(!eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bool()?)
        }
        TermKind::And(xs) => {
            let mut acc = true;
            for &x in xs {
                acc &= eval_term_in_model(db, x, bool_vals, int_vals, bv_vals, memo)?.as_bool()?;
            }
            ModelVal::Bool(acc)
        }
        TermKind::Or(xs) => {
            let mut acc = false;
            for &x in xs {
                acc |= eval_term_in_model(db, x, bool_vals, int_vals, bv_vals, memo)?.as_bool()?;
            }
            ModelVal::Bool(acc)
        }
        TermKind::Implies(a, b) => {
            let av = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bool()?;
            let bv = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bool()?;
            ModelVal::Bool(!av || bv)
        }
        TermKind::Xor(a, b) => {
            let av = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bool()?;
            let bv = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bool()?;
            ModelVal::Bool(av ^ bv)
        }
        TermKind::Eq(a, b) => {
            let av = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?;
            let bv = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?;
            ModelVal::Bool(av == bv)
        }
        TermKind::Ite { cond, then_br, else_br } => {
            if eval_term_in_model(db, *cond, bool_vals, int_vals, bv_vals, memo)?.as_bool()? {
                eval_term_in_model(db, *then_br, bool_vals, int_vals, bv_vals, memo)?
            } else {
                eval_term_in_model(db, *else_br, bool_vals, int_vals, bv_vals, memo)?
            }
        }
        TermKind::IntAdd(xs) => {
            let mut s = BigInt::zero();
            for &x in xs {
                s = &s + eval_term_in_model(db, x, bool_vals, int_vals, bv_vals, memo)?.as_int()?;
            }
            ModelVal::Int(s)
        }
        TermKind::IntSub(a, b) => {
            let av = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?;
            let bv = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?;
            ModelVal::Int(av.as_int()? - bv.as_int()?)
        }
        TermKind::IntNeg(a) => {
            let av = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?;
            ModelVal::Int(-av.as_int()?.clone())
        }
        TermKind::IntMul(xs) => {
            let mut p = BigInt::one();
            for &x in xs {
                p = &p * eval_term_in_model(db, x, bool_vals, int_vals, bv_vals, memo)?.as_int()?;
            }
            ModelVal::Int(p)
        }
        TermKind::IntDiv(a, b) => {
            let av = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?;
            let bv = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?;
            if bv.as_int()?.is_zero() {
                return None;
            }
            ModelVal::Int(av.as_int()?.div_rem_euclid(bv.as_int()?).0)
        }
        TermKind::IntMod(a, b) => {
            let av = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?;
            let bv = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?;
            if bv.as_int()?.is_zero() {
                return None;
            }
            ModelVal::Int(av.as_int()?.div_rem_euclid(bv.as_int()?).1)
        }
        TermKind::IntLt(a, b) => {
            let av = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?;
            let bv = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?;
            ModelVal::Bool(av.as_int()? < bv.as_int()?)
        }
        TermKind::IntLe(a, b) => {
            let av = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?;
            let bv = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?;
            ModelVal::Bool(av.as_int()? <= bv.as_int()?)
        }
        TermKind::BvAdd(a, b) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bv(w, (&av + &bv).mod_pow2(w))
        }
        TermKind::BvSub(a, b) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bv(w, (&av - &bv).mod_pow2(w))
        }
        TermKind::BvNeg(a) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bv(w, (-&av).mod_pow2(w))
        }
        TermKind::BvMul(a, b) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bv(w, (&av * &bv).mod_pow2(w))
        }
        TermKind::BvAnd(a, b) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bv(w, av.bitand(&bv))
        }
        TermKind::BvOr(a, b) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bv(w, av.bitor(&bv))
        }
        TermKind::BvXor(a, b) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bv(w, av.bitxor(&bv))
        }
        TermKind::BvNot(a) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bv(w, &BigInt::mask(w) - &av)
        }
        TermKind::BvShl(a, b) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let s = bv.to_u64().unwrap_or(w as u64).min(w as u64) as u32;
            let res = if s >= w { BigInt::zero() } else { av.shl(s).mod_pow2(w) };
            ModelVal::Bv(w, res)
        }
        TermKind::BvLShr(a, b) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let s = bv.to_u64().unwrap_or(w as u64).min(w as u64) as u32;
            let res = if s >= w { BigInt::zero() } else { av.shr(s) };
            ModelVal::Bv(w, res)
        }
        TermKind::BvAShr(a, b) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let s = bv.to_u64().unwrap_or(w as u64).min(w as u64) as u32;
            let neg = w > 0 && av.test_bit(w - 1);
            let res = if s >= w {
                if neg { BigInt::mask(w) } else { BigInt::zero() }
            } else if neg {
                let hi = &BigInt::mask(w) - &BigInt::mask(w - s);
                av.shr(s).bitor(&hi)
            } else {
                av.shr(s)
            };
            ModelVal::Bv(w, res)
        }
        TermKind::BvConcat(a, b) => {
            let (wa, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (wb, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bv(wa + wb, av.shl(wb).bitor(&bv))
        }
        TermKind::BvExtract { hi, lo, x } => {
            let (_, xv) = eval_term_in_model(db, *x, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let len = hi - lo + 1;
            ModelVal::Bv(len, xv.shr(*lo).mod_pow2(len))
        }
        TermKind::BvZeroExt { k, x } => {
            let (wx, xv) = eval_term_in_model(db, *x, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bv(wx + k, xv)
        }
        TermKind::BvSignExt { k, x } => {
            let (wx, xv) = eval_term_in_model(db, *x, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let w_out = wx + k;
            let res = if wx > 0 && xv.test_bit(wx - 1) {
                let hi = &BigInt::mask(w_out) - &BigInt::mask(wx);
                xv.bitor(&hi)
            } else {
                xv
            };
            ModelVal::Bv(w_out, res)
        }
        TermKind::BvRotR { r, x } => {
            let (w, xv) = eval_term_in_model(db, *x, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            if w == 0 {
                ModelVal::Bv(0, BigInt::zero())
            } else {
                let rw = r % w;
                let lo = xv.shr(rw);
                let hi = xv.mod_pow2(rw).shl(w - rw);
                ModelVal::Bv(w, lo.bitor(&hi))
            }
        }
        TermKind::BvRotL { r, x } => {
            let (w, xv) = eval_term_in_model(db, *x, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            if w == 0 {
                ModelVal::Bv(0, BigInt::zero())
            } else {
                let rw = r % w;
                let hi = xv.shl(rw).mod_pow2(w);
                let lo = xv.shr(w - rw);
                ModelVal::Bv(w, hi.bitor(&lo))
            }
        }
        TermKind::BvULt(a, b) => {
            let (_, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bool(av < bv)
        }
        TermKind::BvULe(a, b) => {
            let (_, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bool(av <= bv)
        }
        TermKind::BvSLt(a, b) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bool(av.to_signed(w) < bv.to_signed(w))
        }
        TermKind::BvSLe(a, b) => {
            let (w, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            let (_, bv) = eval_term_in_model(db, *b, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Bool(av.to_signed(w) <= bv.to_signed(w))
        }
        TermKind::Bv2Nat(a) => {
            let (_, av) = eval_term_in_model(db, *a, bool_vals, int_vals, bv_vals, memo)?.as_bv()?;
            ModelVal::Int(av)
        }
        TermKind::Int2Bv { width, x } => {
            let xv = eval_term_in_model(db, *x, bool_vals, int_vals, bv_vals, memo)?;
            ModelVal::Bv(*width, xv.as_int()?.mod_pow2(*width))
        }
        _ => return None,
    };
    memo.insert(t, val.clone());
    Some(val)
}

#[derive(Clone, Eq, PartialEq, Debug)]
enum ModelVal {
    Bool(bool),
    Int(BigInt),
    Bv(u32, BigInt),
}

impl ModelVal {
    fn as_bool(&self) -> Option<bool> {
        match self {
            ModelVal::Bool(b) => Some(*b),
            _ => None,
        }
    }
    fn as_int(&self) -> Option<&BigInt> {
        match self {
            ModelVal::Int(n) => Some(n),
            _ => None,
        }
    }
    fn as_bv(&self) -> Option<(u32, BigInt)> {
        match self {
            ModelVal::Bv(w, n) => Some((*w, n.clone())),
            _ => None,
        }
    }
}

/// Solve an SMT-LIB2 `Problem` with full proof production on `Unsat`.
pub fn solve_problem(prob: &mut Problem, cfg: &SolverConfig) -> Result<SolveResult> {
    let deadline = cfg.timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    if is_timed_out(deadline) {
        return Ok(SolveResult::Unknown("timeout".to_string()));
    }

    let mut proof = ProofLog::new();
    let mut sat = SatSolver::new();
    let mut encoded: HashSet<TermId> = HashSet::new();
    let mut emitted: HashSet<String> = HashSet::new();

    // 1. Encode assertions + Tseitin definitions.
    let mut init_clauses: Vec<(Vec<Lit>, StepId)> = Vec::new();
    for (i, &a) in prob.asserts.iter().enumerate() {
        if (i & 0x3f) == 0 && is_timed_out(deadline) {
            return Ok(SolveResult::Unknown("timeout".to_string()));
        }
        let sid = proof.add(vec![Lit::pos(a)], ProofRule::Assume { assert_idx: i as u32 });
        init_clauses.push((vec![Lit::pos(a)], sid));
        encode_term_axioms(&mut prob.db, a, &mut encoded, &mut proof, &mut init_clauses);
    }

    for (idx, (cl, sid)) in init_clauses.into_iter().enumerate() {
        if (idx & 0x3f) == 0 && is_timed_out(deadline) {
            return Ok(SolveResult::Unknown("timeout".to_string()));
        }
        if let Err(empty_id) = sat.add_clause(cl, sid, &mut proof) {
            let cert = trim_proof(&prob.db, &prob.asserts, &proof, empty_id)?;
            if cfg.verify_output_proof {
                verify_proof(&prob.db, &prob.asserts, &cert)?;
            }
            return Ok(SolveResult::Unsat { cert });
        }
    }

    // 2. CDCL(T) loop.
    let mut split_count: u32 = 0;
    let mut checked_root_bv = false;
    let mut last_int_model: HashMap<TermId, BigInt> = HashMap::new();
    let mut last_bv_model: HashMap<TermId, BigInt> = HashMap::new();

    let outcome = sat.solve_with_theory(
        &mut proof,
        cfg.max_conflicts,
        deadline,
        |trail, full_model, proof| {
            if is_timed_out(deadline) {
                return TheoryResult::Unknown("timeout".to_string());
            }

            // A. EUF Congruence Closure.
            let euf = EufGraph::build_from_trail(&prob.db, trail);
            let mut new_clauses = euf.check_conflicts(&mut prob.db, trail, proof);
            if !new_clauses.is_empty() {
                let mut extra = Vec::new();
                for (cl, _) in &new_clauses {
                    for &l in cl {
                        encode_term_axioms(&mut prob.db, l.term, &mut encoded, proof, &mut extra);
                    }
                }
                new_clauses.extend(extra);
                return TheoryResult::AddClauses(new_clauses);
            }
            if is_timed_out(deadline) {
                return TheoryResult::Unknown("timeout".to_string());
            }

            // B. EUF-aware Word-Level BV equality bridges (ModLin / BitwiseEq / BitSlice).
            let bridges =
                check_euf_bv_word_bridges(&mut prob.db, &euf, trail, &mut emitted, deadline, proof);
            if is_timed_out(deadline) {
                return TheoryResult::Unknown("timeout".to_string());
            }
            if !bridges.is_empty() {
                let mut extra = Vec::new();
                for (cl, _) in &bridges {
                    for &l in cl {
                        encode_term_axioms(&mut prob.db, l.term, &mut encoded, proof, &mut extra);
                    }
                }
                let mut all = bridges;
                all.extend(extra);
                return TheoryResult::AddClauses(all);
            }

            // C. Word-Level BV (Known-Bits, Disjoint-OR, Rewrites, Lazy Int-Blasting).
            let bv_lemmas = bv_word_lemmas(&mut prob.db, trail, &mut emitted, proof);
            if is_timed_out(deadline) {
                return TheoryResult::Unknown("timeout".to_string());
            }
            if !bv_lemmas.is_empty() {
                let mut extra = Vec::new();
                for (cl, _) in &bv_lemmas {
                    for &l in cl {
                        encode_term_axioms(&mut prob.db, l.term, &mut encoded, proof, &mut extra);
                    }
                }
                let mut all = bv_lemmas;
                all.extend(extra);
                return TheoryResult::AddClauses(all);
            }

            // C2. Pure QF_BV fast-path: if word-level rules did not close at level 0 and we reach
            // a full propositional model, check the level-0 pure QF_BV assertions once via CaDiCaL
            // BEFORE LIA branch-and-bound splits (closes irreducible SWAR puzzles like 64-bit Mycroft
            // in one ~15ms call instead of churning LIA div/mod splits).
            if full_model && cfg.enable_bitblast && !checked_root_bv {
                checked_root_bv = true;
                let root_bv_lits: Vec<Lit> = prob
                    .asserts
                    .iter()
                    .map(|&a| Lit::pos(a))
                    .filter(|&l| crate::bitblast::is_bitblastable_lit(&prob.db, l))
                    .collect();
                if !root_bv_lits.is_empty() {
                    match check_qf_bv_leaf(
                        &prob.db,
                        &root_bv_lits,
                        cfg.cadical_path.as_deref(),
                        deadline,
                    ) {
                        BitblastResult::Unsat(conflict_clause) => {
                            let sid = proof.add(conflict_clause.clone(), ProofRule::BvBitblastLeaf);
                            return TheoryResult::AddClauses(vec![(conflict_clause, sid)]);
                        }
                        BitblastResult::Sat(bv_m) => {
                            last_bv_model = bv_m;
                        }
                        BitblastResult::Timeout => {
                            return TheoryResult::Unknown("timeout".to_string());
                        }
                        BitblastResult::Unknown => {}
                    }
                }
            }
            if is_timed_out(deadline) {
                return TheoryResult::Unknown("timeout".to_string());
            }

            // D. Exact LIA Simplex + Farkas + GCD Cuts + Branch-and-Bound + Nelson-Oppen Sharing.
            match check_lia(&prob.db, trail, deadline, proof) {
                LiaOutcome::Conflict(cl, sid) => {
                    return TheoryResult::AddClauses(vec![(cl, sid)]);
                }
                LiaOutcome::GcdSplit { coeffs, bound } => {
                    if is_timed_out(deadline) {
                        return TheoryResult::Unknown("timeout".to_string());
                    }
                    let expr = mk_int_lin_term(&mut prob.db, &coeffs);
                    let key = format!("gcd_split:{}:{bound}", expr.0);
                    if emitted.insert(key) {
                        let b_term = prob.db.mk_int(bound.clone());
                        let b1_term = prob.db.mk_int(&bound + &BigInt::one());
                        let le1 = prob.db.mk_int_le(expr, b_term);
                        let le2 = prob.db.mk_int_le(b1_term, expr);
                        let cl = vec![Lit::pos(le1), Lit::pos(le2)];
                        let sid = proof.add(cl.clone(), ProofRule::IntSplit { expr, bound });
                        return TheoryResult::AddClauses(vec![(cl, sid)]);
                    }
                }
                LiaOutcome::Split { expr, bound } => {
                    if full_model {
                        if is_timed_out(deadline) {
                            return TheoryResult::Unknown("timeout".to_string());
                        }
                        if split_count >= cfg.max_splits {
                            return TheoryResult::Unknown(
                                "LIA branch-and-bound split limit reached".to_string(),
                            );
                        }
                        split_count += 1;
                        let b_term = prob.db.mk_int(bound.clone());
                        let b1_term = prob.db.mk_int(&bound + &BigInt::one());
                        let le1 = prob.db.mk_int_le(expr, b_term);
                        let le2 = prob.db.mk_int_le(b1_term, expr);
                        let cl = vec![Lit::pos(le1), Lit::pos(le2)];
                        let sid = proof.add(cl.clone(), ProofRule::IntSplit { expr, bound });
                        return TheoryResult::AddClauses(vec![(cl, sid)]);
                    }
                }
                LiaOutcome::DiseqSplit { lhs, rhs } => {
                    if full_model {
                        if is_timed_out(deadline) {
                            return TheoryResult::Unknown("timeout".to_string());
                        }
                        if split_count >= cfg.max_splits {
                            return TheoryResult::Unknown(
                                "LIA diseq split limit reached".to_string(),
                            );
                        }
                        split_count += 1;
                        let eq = prob.db.mk_eq(lhs, rhs);
                        let lt1 = prob.db.mk_int_lt(lhs, rhs);
                        let lt2 = prob.db.mk_int_lt(rhs, lhs);
                        let cl = vec![Lit::pos(eq), Lit::pos(lt1), Lit::pos(lt2)];
                        let sid = proof.add(cl.clone(), ProofRule::IntTrichotomy { lhs, rhs });
                        return TheoryResult::AddClauses(vec![(cl, sid)]);
                    }
                }
                LiaOutcome::Unknown(msg) => {
                    return TheoryResult::Unknown(msg);
                }
                LiaOutcome::Sat(model) => {
                    if full_model {
                        let shared = nelson_oppen_int_sharing(
                            &mut prob.db,
                            &euf,
                            &model,
                            &mut emitted,
                            deadline,
                            proof,
                        );
                        if is_timed_out(deadline) {
                            return TheoryResult::Unknown("timeout".to_string());
                        }
                        if !shared.is_empty() {
                            return TheoryResult::AddClauses(shared);
                        }
                    }
                    last_int_model = model;
                }
            }

            if is_timed_out(deadline) {
                return TheoryResult::Unknown("timeout".to_string());
            }

            // E. Localized QF_BV Bit-Blast Leaf Fallback on trail literals (on full propositional models).
            if full_model && cfg.enable_bitblast {
                match check_qf_bv_leaf(&prob.db, trail, cfg.cadical_path.as_deref(), deadline) {
                    BitblastResult::Unsat(conflict_clause) => {
                        let sid = proof.add(conflict_clause.clone(), ProofRule::BvBitblastLeaf);
                        return TheoryResult::AddClauses(vec![(conflict_clause, sid)]);
                    }
                    BitblastResult::Sat(bv_m) => {
                        last_bv_model = bv_m;
                    }
                    BitblastResult::Timeout => {
                        return TheoryResult::Unknown("timeout".to_string());
                    }
                    BitblastResult::Unknown => {}
                }
            }

            TheoryResult::Consistent
        },
    );

    match outcome {
        SatOutcome::Unsat(empty_id) => {
            let cert = trim_proof(&prob.db, &prob.asserts, &proof, empty_id)?;
            if cfg.verify_output_proof {
                verify_proof(&prob.db, &prob.asserts, &cert)?;
            }
            Ok(SolveResult::Unsat { cert })
        }
        SatOutcome::Unknown(msg) => Ok(SolveResult::Unknown(msg)),
        SatOutcome::Sat => {
            // Populate BV values from `bv2nat` Int model if not set by bitblaster.
            let mut bv_vals = last_bv_model;
            let mut bool_vals: HashMap<TermId, bool> = HashMap::new();
            for &l in sat.trail() {
                bool_vals.insert(l.term, l.pos);
            }
            for &(_, ref sort, id) in &prob.consts {
                if let Sort::Bv(w) = sort
                    && !bv_vals.contains_key(&id)
                {
                    let b2n = prob.db.mk_bv2nat(id);
                    if let Some(v) = last_int_model.get(&b2n) {
                        bv_vals.insert(id, v.mod_pow2(*w));
                    }
                }
            }
            // Verify every assertion evaluates to `true` under the candidate model!
            // Never return `Sat` if any assertion evaluates to `false` or contains unmodeled
            // non-UF operators; only allow `None` when the assertion contains a `UfApp` (opaque
            // to pure term evaluation) AND is satisfied on the EUF-consistent SAT trail.
            let mut memo = HashMap::new();
            for &a in &prob.asserts {
                match eval_term_in_model(&prob.db, a, &bool_vals, &last_int_model, &bv_vals, &mut memo) {
                    Some(ModelVal::Bool(true)) => {}
                    Some(ModelVal::Bool(false)) => {
                        return Ok(SolveResult::Unknown(
                            "candidate model falsified an assertion".to_string(),
                        ));
                    }
                    Some(_) => {
                        return Ok(SolveResult::Unknown(
                            "candidate model produced non-Bool assertion value".to_string(),
                        ));
                    }
                    None => {
                        let trail_ok = bool_vals.get(&a) == Some(&true);
                        if !(trail_ok
                            && term_contains_uf(&prob.db, a)
                            && !term_has_unmodeled_op(&prob.db, a))
                        {
                            return Ok(SolveResult::Unknown(
                                "candidate model did not verify all assertions".to_string(),
                            ));
                        }
                    }
                }
            }
            let mut model = HashMap::new();
            for (name, sort, id) in &prob.consts {
                let s = match sort {
                    Sort::Bool => {
                        if *bool_vals.get(id).unwrap_or(&false) {
                            "true".to_string()
                        } else {
                            "false".to_string()
                        }
                    }
                    Sort::Int => last_int_model
                        .get(id)
                        .cloned()
                        .unwrap_or_else(BigInt::zero)
                        .to_string(),
                    Sort::Bv(w) => {
                        let v = bv_vals.get(id).cloned().unwrap_or_else(BigInt::zero).mod_pow2(*w);
                        format!("(_ bv{v} {w})")
                    }
                };
                model.insert(name.clone(), s);
            }
            Ok(SolveResult::Sat { model })
        }
    }
}
