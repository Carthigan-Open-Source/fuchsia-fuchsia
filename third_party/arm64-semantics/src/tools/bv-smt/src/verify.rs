// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Backward cone-of-influence proof trimmer and independent Rust proof certificate verifier.

use crate::ast::{Lit, TermDb, TermId, TermKind};
use crate::bigint::BigInt;
use crate::bv::{check_bit_slice, check_bitwise_eq, check_mod_lin, eval_kb, kb_disjoint, KnownBits};
use crate::lia::linearize_int;
use crate::proof::{EufStep, ProofCert, ProofLog, ProofRule, ProofStep, StepId};
use anyhow::{Result, bail};
use std::collections::{HashMap, HashSet, VecDeque};

/// Trim `log` backward from `final_step` (which must prove the empty clause `[]`),
/// renumbering step IDs contiguously from `0..N` in topological order.
pub fn trim_proof(
    db: &TermDb,
    asserts: &[TermId],
    log: &ProofLog,
    final_step: StepId,
) -> Result<ProofCert> {
    if !log.get(final_step).clause.is_empty() {
        bail!("final proof step p{} is not the empty clause", final_step.0);
    }

    let mut reachable: HashSet<StepId> = HashSet::new();
    let mut queue: VecDeque<StepId> = VecDeque::new();
    reachable.insert(final_step);
    queue.push_back(final_step);

    while let Some(sid) = queue.pop_front() {
        let step = log.get(sid);
        if let ProofRule::Rup { hints } = &step.rule {
            for &h in hints {
                if reachable.insert(h) {
                    queue.push_back(h);
                }
            }
        }
    }

    let mut ordered: Vec<StepId> = reachable.into_iter().collect();
    ordered.sort_by_key(|s| s.0);

    let mut remap: HashMap<StepId, StepId> = HashMap::new();
    for (new_idx, &old_id) in ordered.iter().enumerate() {
        remap.insert(old_id, StepId(new_idx as u32));
    }

    let mut steps = Vec::with_capacity(ordered.len());
    for old_id in ordered {
        let old = log.get(old_id);
        let new_id = remap[&old_id];
        let new_rule = match &old.rule {
            ProofRule::Rup { hints } => ProofRule::Rup {
                hints: hints.iter().map(|h| remap[h]).collect(),
            },
            other => other.clone(),
        };
        steps.push(ProofStep {
            id: new_id,
            clause: old.clause.clone(),
            rule: new_rule,
        });
    }

    Ok(ProofCert {
        terms: db.dump_terms(),
        asserts: asserts.to_vec(),
        steps,
    })
}

/// Independently verify every step of a trimmed `ProofCert`.
pub fn verify_proof(db: &TermDb, asserts: &[TermId], cert: &ProofCert) -> Result<()> {
    if cert.steps.is_empty() {
        bail!("empty proof certificate");
    }
    let last = cert.steps.last().unwrap();
    if !last.clause.is_empty() {
        bail!("last step p{} does not derive empty clause", last.id.0);
    }

    for (idx, step) in cert.steps.iter().enumerate() {
        if step.id.0 as usize != idx {
            bail!("step id mismatch: expected p{idx}, got p{}", step.id.0);
        }
        match &step.rule {
            ProofRule::Assume { assert_idx } => {
                let a = *asserts
                    .get(*assert_idx as usize)
                    .ok_or_else(|| anyhow::anyhow!("invalid assert_idx {assert_idx}"))?;
                if step.clause != vec![Lit::pos(a)] {
                    bail!("Assume p{idx} clause does not match asserts[{assert_idx}]");
                }
            }
            ProofRule::Rup { hints } => {
                verify_rup(&cert.steps[..idx], &step.clause, hints, idx)?;
            }
            ProofRule::BoolAxiom { kind, term } => {
                verify_bool_axiom(db, &step.clause, kind, *term, idx)?;
            }
            ProofRule::EufConflict { steps: euf_steps } => {
                verify_euf_conflict(db, &step.clause, euf_steps, idx)?;
            }
            ProofRule::ModLin { lhs, rhs, width } => {
                if !check_mod_lin(db, *lhs, *rhs, *width) {
                    bail!("ModLin p{idx} failed modular linear check");
                }
                if step.clause.len() != 1 || !is_eq_lit(db, step.clause[0], *lhs, *rhs) {
                    bail!("ModLin p{idx} conclusion mismatch");
                }
            }
            ProofRule::BitwiseEq { lhs, rhs, width } => {
                if !check_bitwise_eq(db, *lhs, *rhs, *width) {
                    bail!("BitwiseEq p{idx} failed uniform bitwise check");
                }
                if step.clause.len() != 1 || !is_eq_lit(db, step.clause[0], *lhs, *rhs) {
                    bail!("BitwiseEq p{idx} conclusion mismatch");
                }
            }
            ProofRule::BitSlice { lhs, rhs, width } => {
                if !check_bit_slice(db, *lhs, *rhs, *width) {
                    bail!("BitSlice p{idx} failed bit-slice check");
                }
                if step.clause.len() != 1 || !is_eq_lit(db, step.clause[0], *lhs, *rhs) {
                    bail!("BitSlice p{idx} conclusion mismatch");
                }
            }
            ProofRule::KnownBitsDisjoint { or_term, add_term, width, align_hyps } => {
                let TermKind::BvOr(a, b) = db.kind(*or_term) else {
                    bail!("KnownBitsDisjoint p{idx}: or_term is not BvOr");
                };
                let TermKind::BvAdd(a2, b2) = db.kind(*add_term) else {
                    bail!("KnownBitsDisjoint p{idx}: add_term is not BvAdd");
                };
                if a != a2 || b != b2 {
                    bail!("KnownBitsDisjoint p{idx}: operands mismatch");
                }
                let kb_env = verify_align_hyps_and_clause(
                    db,
                    &step.clause,
                    align_hyps,
                    |l| is_eq_lit(db, l, *or_term, *add_term),
                    idx,
                    "KnownBitsDisjoint",
                )?;
                let ka = eval_kb(db, *width, &kb_env, *a);
                let kb = eval_kb(db, *width, &kb_env, *b);
                if !kb_disjoint(*width, &ka, &kb) {
                    bail!("KnownBitsDisjoint p{idx}: operands not provably disjoint");
                }
            }
            ProofRule::KnownBitsLeaf { term, width, align_hyps } => {
                let kb_env = verify_align_hyps_and_clause(
                    db,
                    &step.clause,
                    align_hyps,
                    |l| {
                        l.pos
                            && matches!(
                                db.kind(l.term),
                                TermKind::Eq(x, y) if (*x == *term && matches!(db.kind(*y), TermKind::BvConst { .. }))
                                    || (*y == *term && matches!(db.kind(*x), TermKind::BvConst { .. }))
                            )
                    },
                    idx,
                    "KnownBitsLeaf",
                )?;
                let kb = eval_kb(db, *width, &kb_env, *term);
                let Some(c_val) = kb.is_const(*width) else {
                    bail!("KnownBitsLeaf p{idx}: term is not known constant");
                };
                let expected = c_val.mod_pow2(*width);
                let concl = *step.clause.last().unwrap();
                let ok = match db.kind(concl.term) {
                    TermKind::Eq(x, y) if *x == *term => {
                        matches!(db.kind(*y), TermKind::BvConst { width: w, val } if *w == *width && val.mod_pow2(*w) == expected)
                    }
                    TermKind::Eq(x, y) if *y == *term => {
                        matches!(db.kind(*x), TermKind::BvConst { width: w, val } if *w == *width && val.mod_pow2(*w) == expected)
                    }
                    _ => false,
                };
                if !ok {
                    bail!("KnownBitsLeaf p{idx}: constant mismatch");
                }
            }
            ProofRule::IntSplit { expr, bound } => {
                let b1 = bound + &BigInt::one();
                if step.clause.len() != 2 || !step.clause[0].pos || !step.clause[1].pos {
                    bail!("IntSplit p{idx}: invalid clause shape");
                }
                let ok0 = matches!(
                    db.kind(step.clause[0].term),
                    TermKind::IntLe(x, c) if *x == *expr && matches!(db.kind(*c), TermKind::IntConst(v) if v == bound)
                );
                let ok1 = matches!(
                    db.kind(step.clause[1].term),
                    TermKind::IntLe(c, x) if *x == *expr && matches!(db.kind(*c), TermKind::IntConst(v) if *v == b1)
                );
                if !(ok0 && ok1) {
                    bail!("IntSplit p{idx}: literals do not match ({expr:?} <= {bound} \\/ {b1} <= {expr:?})");
                }
            }
            ProofRule::IntTrichotomy { lhs, rhs } => {
                if step.clause.len() != 3 || !step.clause.iter().all(|l| l.pos) {
                    bail!("IntTrichotomy p{idx}: invalid clause shape");
                }
                let ok0 = is_eq_lit(db, step.clause[0], *lhs, *rhs);
                let ok1 = matches!(db.kind(step.clause[1].term), TermKind::IntLt(a, b) if *a == *lhs && *b == *rhs);
                let ok2 = matches!(db.kind(step.clause[2].term), TermKind::IntLt(a, b) if *a == *rhs && *b == *lhs);
                if !(ok0 && ok1 && ok2) {
                    bail!("IntTrichotomy p{idx}: literals do not match trichotomy");
                }
            }
            ProofRule::IntDivModEuclid { dividend, divisor } => {
                if !divisor.is_pos() || step.clause.len() != 1 || !step.clause[0].pos {
                    bail!("IntDivModEuclid p{idx}: invalid divisor or clause shape");
                }
                let ok = match db.kind(step.clause[0].term) {
                    TermKind::Eq(a, rhs) if *a == *dividend => matches!(
                        db.kind(*rhs),
                        TermKind::IntAdd(xs) if xs.len() == 2
                            && matches!(db.kind(xs[1]), TermKind::IntMod(x, k) if *x == *dividend && matches!(db.kind(*k), TermKind::IntConst(v) if v == divisor))
                    ),
                    TermKind::IntLe(lo, hi) => {
                        let nonneg = matches!(db.kind(*lo), TermKind::IntConst(z) if z.is_zero())
                            && matches!(db.kind(*hi), TermKind::IntMod(x, k) if *x == *dividend && matches!(db.kind(*k), TermKind::IntConst(v) if v == divisor));
                        let upper = matches!(db.kind(*lo), TermKind::IntMod(x, k) if *x == *dividend && matches!(db.kind(*k), TermKind::IntConst(v) if v == divisor))
                            && matches!(db.kind(*hi), TermKind::IntConst(v) if *v == divisor - &BigInt::one());
                        nonneg || upper
                    }
                    _ => false,
                };
                if !ok {
                    bail!("IntDivModEuclid p{idx}: clause does not match Euclidean div/mod axiom");
                }
            }
            // `BvRewrite` and `BvBitblastLeaf` are re-checked directly by Lean's kernel during
            // Phase 3 reconstruction (`BvSmtLemmas.lean` / `KernelSat.lean`); in the standalone
            // Rust verifier we check non-emptiness.
            ProofRule::BvRewrite { .. } | ProofRule::BvBitblastLeaf => {
                if step.clause.is_empty() {
                    bail!("theory axiom p{idx} cannot be empty clause");
                }
            }
            ProofRule::LiaFarkas { mults } => {
                verify_farkas(db, &step.clause, mults, idx)?;
            }
        }
    }

    Ok(())
}

fn verify_align_hyps_and_clause<F>(
    db: &TermDb,
    clause: &[Lit],
    align_hyps: &[(TermId, u32, Lit)],
    concl_ok: F,
    idx: usize,
    rule_name: &str,
) -> Result<HashMap<TermId, KnownBits>>
where
    F: Fn(Lit) -> bool,
{
    if clause.len() != align_hyps.len() + 1 {
        bail!(
            "{rule_name} p{idx}: expected {} clause literals, got {}",
            align_hyps.len() + 1,
            clause.len()
        );
    }
    let mut kb_env: HashMap<TermId, KnownBits> = HashMap::new();
    for &(var, k, hyp_lit) in align_hyps {
        if !hyp_lit.pos {
            bail!("{rule_name} p{idx}: alignment hyp must be positive");
        }
        let TermKind::Eq(lhs, rhs) = *db.kind(hyp_lit.term) else {
            bail!("{rule_name} p{idx}: alignment hyp is not Eq");
        };
        let mod_term = match (db.kind(lhs), db.kind(rhs)) {
            (TermKind::IntMod(_, _), TermKind::IntConst(z)) if z.is_zero() => lhs,
            (TermKind::IntConst(z), TermKind::IntMod(_, _)) if z.is_zero() => rhs,
            _ => bail!("{rule_name} p{idx}: alignment hyp is not `mod = 0`"),
        };
        let TermKind::IntMod(a, b) = *db.kind(mod_term) else {
            bail!("{rule_name} p{idx}: invalid IntMod");
        };
        if !matches!(db.kind(a), TermKind::Bv2Nat(x) if *x == var) {
            bail!("{rule_name} p{idx}: alignment hyp bv2nat variable mismatch");
        }
        if !matches!(db.kind(b), TermKind::IntConst(p) if p.is_pow2() == Some(k)) {
            bail!("{rule_name} p{idx}: alignment hyp modulus is not 2^{k}");
        }
        if !clause.contains(&hyp_lit.invert()) {
            bail!("{rule_name} p{idx}: negated alignment hyp missing from clause");
        }
        let cur = kb_env.entry(var).or_insert_with(KnownBits::unknown);
        cur.z = cur.z.bitor(&BigInt::mask(k));
    }
    if !concl_ok(*clause.last().unwrap()) {
        bail!("{rule_name} p{idx}: conclusion literal mismatch");
    }
    Ok(kb_env)
}

fn verify_bool_axiom(
    db: &TermDb,
    clause: &[Lit],
    kind: &crate::proof::BoolAxiomKind,
    term: TermId,
    idx: usize,
) -> Result<()> {
    use crate::proof::BoolAxiomKind;
    let ok = match kind {
        BoolAxiomKind::BoolTrue => {
            clause == [Lit::pos(term)] && matches!(db.kind(term), TermKind::BoolConst(true))
        }
        BoolAxiomKind::BoolFalse => {
            clause == [Lit::neg(term)] && matches!(db.kind(term), TermKind::BoolConst(false))
        }
        BoolAxiomKind::NotElim => matches!(
            db.kind(term),
            TermKind::Not(a) if clause == [Lit::neg(term), Lit::neg(*a)]
        ),
        BoolAxiomKind::NotIntro => matches!(
            db.kind(term),
            TermKind::Not(a) if clause == [Lit::pos(term), Lit::pos(*a)]
        ),
        BoolAxiomKind::AndElim { idx: i } => matches!(
            db.kind(term),
            TermKind::And(xs) if xs.get(*i).is_some_and(|&x| clause == [Lit::neg(term), Lit::pos(x)])
        ),
        BoolAxiomKind::AndIntro => matches!(
            db.kind(term),
            TermKind::And(xs) if clause.len() == xs.len() + 1
                && clause[0] == Lit::pos(term)
                && xs.iter().enumerate().all(|(i, &x)| clause[i + 1] == Lit::neg(x))
        ),
        BoolAxiomKind::OrElim => matches!(
            db.kind(term),
            TermKind::Or(xs) if clause.len() == xs.len() + 1
                && clause[0] == Lit::neg(term)
                && xs.iter().enumerate().all(|(i, &x)| clause[i + 1] == Lit::pos(x))
        ),
        BoolAxiomKind::OrIntro { idx: i } => matches!(
            db.kind(term),
            TermKind::Or(xs) if xs.get(*i).is_some_and(|&x| clause == [Lit::pos(term), Lit::neg(x)])
        ),
        BoolAxiomKind::ImpliesElim => matches!(
            db.kind(term),
            TermKind::Implies(a, b) if clause == [Lit::neg(term), Lit::neg(*a), Lit::pos(*b)]
        ),
        BoolAxiomKind::ImpliesIntro1 => matches!(
            db.kind(term),
            TermKind::Implies(a, _) if clause == [Lit::pos(term), Lit::pos(*a)]
        ),
        BoolAxiomKind::ImpliesIntro2 => matches!(
            db.kind(term),
            TermKind::Implies(_, b) if clause == [Lit::pos(term), Lit::neg(*b)]
        ),
        BoolAxiomKind::XorAxiom => matches!(
            db.kind(term),
            TermKind::Xor(a, b) if clause == [Lit::neg(term), Lit::pos(*a), Lit::pos(*b)]
                || clause == [Lit::neg(term), Lit::neg(*a), Lit::neg(*b)]
                || clause == [Lit::pos(term), Lit::neg(*a), Lit::pos(*b)]
                || clause == [Lit::pos(term), Lit::pos(*a), Lit::neg(*b)]
        ),
        BoolAxiomKind::EqBoolAxiom => matches!(
            db.kind(term),
            TermKind::Eq(a, b) if clause == [Lit::neg(term), Lit::neg(*a), Lit::pos(*b)]
                || clause == [Lit::neg(term), Lit::pos(*a), Lit::neg(*b)]
                || clause == [Lit::pos(term), Lit::pos(*a), Lit::pos(*b)]
                || clause == [Lit::pos(term), Lit::neg(*a), Lit::neg(*b)]
        ),
        BoolAxiomKind::IteThen => matches!(
            db.kind(term),
            TermKind::Ite { cond, then_br, else_br } if (clause.len() == 2
                && clause[0] == Lit::neg(*cond)
                && is_eq_lit(db, clause[1], term, *then_br))
                || clause == [Lit::neg(*cond), Lit::neg(term), Lit::pos(*then_br)]
                || clause == [Lit::neg(*cond), Lit::pos(term), Lit::neg(*then_br)]
                || clause == [Lit::pos(*cond), Lit::neg(term), Lit::pos(*else_br)]
                || clause == [Lit::pos(*cond), Lit::pos(term), Lit::neg(*else_br)]
        ),
        BoolAxiomKind::IteElse => matches!(
            db.kind(term),
            TermKind::Ite { cond, else_br, .. } if clause.len() == 2
                && clause[0] == Lit::pos(*cond)
                && is_eq_lit(db, clause[1], term, *else_br)
        ),
        BoolAxiomKind::EqRefl => matches!(
            db.kind(term),
            TermKind::Eq(a, b) if a == b && clause == [Lit::pos(term)]
        ),
        BoolAxiomKind::EqSymm => matches!(
            db.kind(term),
            TermKind::Eq(a, b) if clause.len() == 2
                && clause[0] == Lit::neg(term)
                && is_eq_lit(db, clause[1], *b, *a)
        ),
    };
    if !ok {
        bail!("BoolAxiom p{idx} ({kind:?}) clause does not match term {term:?}");
    }
    Ok(())
}

fn euf_op_sig(db: &TermDb, t: TermId) -> Option<(String, Vec<TermId>)> {
    let args = db.children(t);
    if args.is_empty() {
        return None;
    }
    let tag = match db.kind(t) {
        TermKind::UfApp { name, .. } => format!("uf:{name}"),
        TermKind::Not(_) => "not".to_string(),
        TermKind::And(_) => "and".to_string(),
        TermKind::Or(_) => "or".to_string(),
        TermKind::Implies(_, _) => "implies".to_string(),
        TermKind::Xor(_, _) => "xor".to_string(),
        TermKind::Eq(_, _) => "eq".to_string(),
        TermKind::Ite { .. } => "ite".to_string(),
        TermKind::IntAdd(_) => "int_add".to_string(),
        TermKind::IntSub(_, _) => "int_sub".to_string(),
        TermKind::IntNeg(_) => "int_neg".to_string(),
        TermKind::IntMul(_) => "int_mul".to_string(),
        TermKind::IntDiv(_, _) => "int_div".to_string(),
        TermKind::IntMod(_, _) => "int_mod".to_string(),
        TermKind::IntLt(_, _) => "int_lt".to_string(),
        TermKind::IntLe(_, _) => "int_le".to_string(),
        TermKind::BvAdd(_, _) => "bvadd".to_string(),
        TermKind::BvSub(_, _) => "bvsub".to_string(),
        TermKind::BvNeg(_) => "bvneg".to_string(),
        TermKind::BvMul(_, _) => "bvmul".to_string(),
        TermKind::BvUDiv(_, _) => "bvudiv".to_string(),
        TermKind::BvURem(_, _) => "bvurem".to_string(),
        TermKind::BvSDiv(_, _) => "bvsdiv".to_string(),
        TermKind::BvSRem(_, _) => "bvsrem".to_string(),
        TermKind::BvSMod(_, _) => "bvsmod".to_string(),
        TermKind::BvAnd(_, _) => "bvand".to_string(),
        TermKind::BvOr(_, _) => "bvor".to_string(),
        TermKind::BvXor(_, _) => "bvxor".to_string(),
        TermKind::BvNot(_) => "bvnot".to_string(),
        TermKind::BvShl(_, _) => "bvshl".to_string(),
        TermKind::BvLShr(_, _) => "bvlshr".to_string(),
        TermKind::BvAShr(_, _) => "bvashr".to_string(),
        TermKind::BvConcat(_, _) => "concat".to_string(),
        TermKind::BvExtract { hi, lo, .. } => format!("extract:{hi}:{lo}"),
        TermKind::BvZeroExt { k, .. } => format!("zext:{k}"),
        TermKind::BvSignExt { k, .. } => format!("sext:{k}"),
        TermKind::BvRotL { r, .. } => format!("rotl:{r}"),
        TermKind::BvRotR { r, .. } => format!("rotr:{r}"),
        TermKind::BvULt(_, _) => "bvult".to_string(),
        TermKind::BvULe(_, _) => "bvule".to_string(),
        TermKind::BvSLt(_, _) => "bvslt".to_string(),
        TermKind::BvSLe(_, _) => "bvsle".to_string(),
        TermKind::Bv2Nat(_) => "bv2nat".to_string(),
        TermKind::Int2Bv { width, .. } => format!("int2bv:{width}"),
        _ => return None,
    };
    Some((tag, args))
}

fn is_eq_lit(db: &TermDb, lit: Lit, lhs: TermId, rhs: TermId) -> bool {
    if !lit.pos {
        return false;
    }
    matches!(db.kind(lit.term), TermKind::Eq(a, b) if (*a == lhs && *b == rhs) || (*a == rhs && *b == lhs))
}

fn verify_rup(prior: &[ProofStep], target: &[Lit], hints: &[StepId], idx: usize) -> Result<()> {
    let mut assign: HashMap<TermId, bool> = HashMap::new();
    for &lit in target {
        if let Some(&prev) = assign.get(&lit.term) {
            if prev == lit.pos {
                // Tautology clause!
                return Ok(());
            }
        }
        // Negate every literal in `target` to start RUP check.
        assign.insert(lit.term, !lit.pos);
    }

    for &h in hints {
        let Some(clause) = prior.get(h.0 as usize).map(|s| &s.clause) else {
            bail!("RUP p{idx} references out-of-range hint p{}", h.0);
        };
        let mut unassigned: Option<Lit> = None;
        let mut satisfied = false;
        let mut multi_unassigned = false;
        for &l in clause {
            match assign.get(&l.term) {
                Some(&v) if v == l.pos => {
                    satisfied = true;
                    break;
                }
                Some(_) => {}
                None => {
                    if unassigned.is_none() {
                        unassigned = Some(l);
                    } else if unassigned != Some(l) {
                        multi_unassigned = true;
                        break;
                    }
                }
            }
        }
        if satisfied {
            continue;
        }
        if multi_unassigned {
            bail!("RUP p{idx}: hint p{} is not unit or conflicting", h.0);
        }
        match unassigned {
            None => return Ok(()), // Contradiction reached!
            Some(unit) => {
                assign.insert(unit.term, unit.pos);
            }
        }
    }
    bail!("RUP p{idx}: hints did not derive contradiction")
}

fn verify_euf_conflict(
    db: &TermDb,
    clause: &[Lit],
    steps: &[EufStep],
    idx: usize,
) -> Result<()> {
    if steps.is_empty() {
        bail!("EufConflict p{idx}: empty proof steps");
    }
    let mut derived: Vec<(TermId, TermId)> = Vec::with_capacity(steps.len());
    for s in steps {
        let pair = match s {
            EufStep::Refl(t) => (*t, *t),
            EufStep::AssumedEq { lhs, rhs } => {
                // Verify that `-(= lhs rhs)` (or symmetric) is in `clause`.
                let found = clause.iter().any(|l| {
                    !l.pos
                        && matches!(db.kind(l.term), TermKind::Eq(a, b) if (*a == *lhs && *b == *rhs) || (*a == *rhs && *b == *lhs))
                });
                if !found {
                    bail!("EufConflict p{idx}: AssumedEq ({lhs:?}, {rhs:?}) missing from clause");
                }
                (*lhs, *rhs)
            }
            EufStep::Symm(i) => {
                let (a, b) = *derived
                    .get(*i)
                    .ok_or_else(|| anyhow::anyhow!("EufConflict p{idx}: bad Symm index {i}"))?;
                (b, a)
            }
            EufStep::Trans(i, j) => {
                let (a, b) = *derived
                    .get(*i)
                    .ok_or_else(|| anyhow::anyhow!("EufConflict p{idx}: bad Trans index {i}"))?;
                let (b2, c) = *derived
                    .get(*j)
                    .ok_or_else(|| anyhow::anyhow!("EufConflict p{idx}: bad Trans index {j}"))?;
                if b != b2 {
                    bail!("EufConflict p{idx}: Trans middle mismatch");
                }
                (a, c)
            }
            EufStep::Cong { lhs, rhs, arg_steps } => {
                let Some((ltag, largs)) = euf_op_sig(db, *lhs) else {
                    bail!("EufConflict p{idx}: Cong lhs {lhs:?} is not a compound term");
                };
                let Some((rtag, rargs)) = euf_op_sig(db, *rhs) else {
                    bail!("EufConflict p{idx}: Cong rhs {rhs:?} is not a compound term");
                };
                if ltag != rtag || largs.len() != rargs.len() || arg_steps.len() != largs.len() {
                    bail!("EufConflict p{idx}: Cong operator/arity mismatch between {lhs:?} and {rhs:?}");
                }
                for (k, &si) in arg_steps.iter().enumerate() {
                    let Some(&(da, db_id)) = derived.get(si) else {
                        bail!("EufConflict p{idx}: bad Cong arg index {si}");
                    };
                    if da != largs[k] || db_id != rargs[k] {
                        bail!(
                            "EufConflict p{idx}: Cong arg {k} mismatch: step {si} proved ({da:?}, {db_id:?}), expected ({:?}, {:?})",
                            largs[k],
                            rargs[k]
                        );
                    }
                }
                (*lhs, *rhs)
            }
        };
        derived.push(pair);
    }
    let (final_l, final_r) = *derived.last().unwrap();
    let concl_ok = clause.iter().any(|l| is_eq_lit(db, *l, final_l, final_r));
    if !concl_ok {
        bail!("EufConflict p{idx}: derived ({final_l:?} = {final_r:?}) not concluded in clause");
    }
    Ok(())
}

fn verify_farkas(db: &TermDb, clause: &[Lit], mults: &[BigInt], idx: usize) -> Result<()> {
    if clause.len() != mults.len() || clause.is_empty() {
        bail!("LiaFarkas p{idx}: clause/mults length mismatch");
    }
    let mut coeffs: HashMap<TermId, BigInt> = HashMap::new();
    let mut rhs_sum = BigInt::zero();

    for (&cl_lit, mult) in clause.iter().zip(mults.iter()) {
        if mult.is_zero() {
            continue;
        }
        // `cl_lit` is in the conflict clause, so the active trail hypothesis is `cl_lit.invert()`.
        let hyp = cl_lit.invert();
        let (row_lhs, row_rhs, used_mult) = match (hyp.pos, db.kind(hyp.term)) {
            (true, TermKind::IntLe(a, b)) => {
                if mult.is_neg() {
                    bail!("LiaFarkas p{idx}: negative multiplier on IntLe");
                }
                let (ca, ka) = linearize_int(db, *a);
                let (cb, kb) = linearize_int(db, *b);
                (sub_lin(&ca, &cb), &kb - &ka, mult.clone())
            }
            (false, TermKind::IntLe(a, b)) => {
                if mult.is_neg() {
                    bail!("LiaFarkas p{idx}: negative multiplier on !IntLe");
                }
                let (ca, ka) = linearize_int(db, *a);
                let (cb, kb) = linearize_int(db, *b);
                (sub_lin(&cb, &ca), &(&ka - &kb) - &BigInt::one(), mult.clone())
            }
            (true, TermKind::IntLt(a, b)) => {
                if mult.is_neg() {
                    bail!("LiaFarkas p{idx}: negative multiplier on IntLt");
                }
                let (ca, ka) = linearize_int(db, *a);
                let (cb, kb) = linearize_int(db, *b);
                (sub_lin(&ca, &cb), &(&kb - &ka) - &BigInt::one(), mult.clone())
            }
            (false, TermKind::IntLt(a, b)) => {
                if mult.is_neg() {
                    bail!("LiaFarkas p{idx}: negative multiplier on !IntLt");
                }
                let (ca, ka) = linearize_int(db, *a);
                let (cb, kb) = linearize_int(db, *b);
                (sub_lin(&cb, &ca), &ka - &kb, mult.clone())
            }
            (true, TermKind::Eq(a, b)) => {
                let (ca, ka) = linearize_int(db, *a);
                let (cb, kb) = linearize_int(db, *b);
                if mult.is_pos() {
                    (sub_lin(&ca, &cb), &kb - &ka, mult.clone())
                } else {
                    (sub_lin(&cb, &ca), &ka - &kb, -mult)
                }
            }
            _ => bail!("LiaFarkas p{idx}: unsupported literal {:?}", hyp),
        };

        for (v, c) in row_lhs {
            let entry = coeffs.entry(v).or_insert_with(BigInt::zero);
            *entry = &*entry + &(&used_mult * &c);
        }
        rhs_sum = &rhs_sum + &(&used_mult * &row_rhs);
    }

    for (v, c) in &coeffs {
        if !c.is_zero() {
            bail!("LiaFarkas p{idx}: variable {:?} did not cancel (rem = {c})", v);
        }
    }
    if !rhs_sum.is_neg() {
        bail!("LiaFarkas p{idx}: rhs sum is not strictly negative (sum = {rhs_sum})");
    }
    Ok(())
}

fn sub_lin(a: &[(TermId, BigInt)], b: &[(TermId, BigInt)]) -> Vec<(TermId, BigInt)> {
    let mut map: HashMap<TermId, BigInt> = HashMap::new();
    for (v, c) in a {
        let e = map.entry(*v).or_insert_with(BigInt::zero);
        *e = &*e + c;
    }
    for (v, c) in b {
        let e = map.entry(*v).or_insert_with(BigInt::zero);
        *e = &*e - c;
    }
    map.into_iter().filter(|(_, c)| !c.is_zero()).collect()
}
