// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Exact Rational Simplex (Dutertre-de Moura) over `BigRat` with Bland's rule,
//! exact Farkas certificate extraction, integer branch-and-bound splitting,
//! and `Int` disequality trichotomy.

use crate::ast::{Lit, Sort, TermDb, TermId, TermKind};
use crate::bigint::{BigInt, BigRat};
use crate::proof::{ProofLog, ProofRule, StepId};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;

/// Safety pivot budget to guard against pathological Bland's-rule inputs.
const MAX_PIVOTS: usize = 50_000;

/// Normalized linear inequality `sum_j coeff_j * var_j <= rhs`.
///
/// `coeffs` is sorted and deduplicated by `TermId` with zero coefficients omitted.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct LinRow {
    pub coeffs: Vec<(TermId, BigInt)>,
    pub rhs: BigInt,
}

/// Result of checking the active `Int` constraints on a CDCL(T) trail.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum LiaOutcome {
    /// Integer model satisfying all active linear `Int` constraints and disequalities.
    Sat(HashMap<TermId, BigInt>),
    /// Unsatisfiable subset of active literals certified by `ProofRule::LiaFarkas`.
    Conflict(Vec<Lit>, StepId),
    /// Branch-and-bound split on fractional variable `expr` (`expr <= bound \/ bound + 1 <= expr`).
    Split { expr: TermId, bound: BigInt },
    /// GCD divisibility split on linear combination `sum c_j * x_j` (`expr <= bound \/ bound + 1 <= expr`).
    GcdSplit { coeffs: Vec<(TermId, BigInt)>, bound: BigInt },
    /// Active `Int` disequality `lhs != rhs` whose endpoints coincide in the current integer model.
    DiseqSplit { lhs: TermId, rhs: TermId },
    /// Solver hit an internal budget limit (e.g. `MAX_PIVOTS`) without establishing feasibility.
    Unknown(String),
}

/// Linearize an `Int`-sorted term `t` into `(coeffs, const_part)` representing
/// `sum_i coeff_i * var_i + const_part = t`.
///
/// Handles `IntConst`, `IntAdd`, `IntSub`, `IntNeg`, and `IntMul` when at most one
/// factor is non-constant (evaluating constant sub-products with `BigInt`). Any other
/// `Sort::Int` term (including nonlinear `IntMul` with `>= 2` non-constant factors,
/// `Bv2Nat`, `IntDiv`, `IntMod`, `UfApp`, `Ite`, and `Var`) is treated as an atomic variable.
pub fn linearize_int(db: &TermDb, t: TermId) -> (Vec<(TermId, BigInt)>, BigInt) {
    let mut memo: HashMap<TermId, (Vec<(TermId, BigInt)>, BigInt)> = HashMap::new();
    linearize_int_memo(db, t, &mut memo)
}

fn linearize_int_memo(
    db: &TermDb,
    t: TermId,
    memo: &mut HashMap<TermId, (Vec<(TermId, BigInt)>, BigInt)>,
) -> (Vec<(TermId, BigInt)>, BigInt) {
    if let Some(cached) = memo.get(&t) {
        return cached.clone();
    }
    let res = match db.kind(t) {
        TermKind::IntConst(c) => (Vec::new(), c.clone()),
        TermKind::IntAdd(xs) => {
            let mut map: BTreeMap<TermId, BigInt> = BTreeMap::new();
            let mut k = BigInt::zero();
            for &x in xs {
                let (cx, kx) = linearize_int_memo(db, x, memo);
                add_coeffs(&mut map, &cx, false);
                k = &k + &kx;
            }
            (map.into_iter().collect(), k)
        }
        TermKind::IntSub(a, b) => {
            let (ca, ka) = linearize_int_memo(db, *a, memo);
            let (cb, kb) = linearize_int_memo(db, *b, memo);
            let mut map: BTreeMap<TermId, BigInt> = BTreeMap::new();
            add_coeffs(&mut map, &ca, false);
            add_coeffs(&mut map, &cb, true);
            (map.into_iter().collect(), &ka - &kb)
        }
        TermKind::IntNeg(a) => {
            let (ca, ka) = linearize_int_memo(db, *a, memo);
            let neg_c = ca.into_iter().map(|(v, c)| (v, -c)).collect();
            (neg_c, -ka)
        }
        TermKind::IntMul(xs) => {
            let mut const_prod = BigInt::one();
            let mut non_const: Option<(Vec<(TermId, BigInt)>, BigInt)> = None;
            let mut nonlinear = false;
            for &x in xs {
                if let Some(kx) = eval_const_int_lin(db, x) {
                    const_prod = &const_prod * &kx;
                } else if non_const.is_none() {
                    non_const = Some(linearize_int_memo(db, x, memo));
                } else {
                    nonlinear = true;
                    break;
                }
            }
            if nonlinear {
                (vec![(t, BigInt::one())], BigInt::zero())
            } else if let Some((nc_c, nc_k)) = non_const {
                if const_prod.is_zero() {
                    (Vec::new(), BigInt::zero())
                } else {
                    let scaled = nc_c
                        .into_iter()
                        .map(|(v, c)| (v, &c * &const_prod))
                        .filter(|(_, c)| !c.is_zero())
                        .collect();
                    (scaled, &nc_k * &const_prod)
                }
            } else {
                (Vec::new(), const_prod)
            }
        }
        _ => (vec![(t, BigInt::one())], BigInt::zero()),
    };
    memo.insert(t, res.clone());
    res
}

/// Evaluate a strictly variable-free integer arithmetic term to a constant `BigInt`
/// (matching Lean's `evalConstIntLin?` in `ProofLib/BV/BvSmtLeaves.lean` 1-to-1 so
/// variable-cancelling factors such as `(a - a) * y` are classified consistently).
fn eval_const_int_lin(db: &TermDb, t: TermId) -> Option<BigInt> {
    match db.kind(t) {
        TermKind::IntConst(n) => Some(n.clone()),
        TermKind::IntNeg(a) => Some(-eval_const_int_lin(db, *a)?),
        TermKind::IntSub(a, b) => Some(&eval_const_int_lin(db, *a)? - &eval_const_int_lin(db, *b)?),
        TermKind::IntAdd(xs) => {
            let mut acc = BigInt::zero();
            for &x in xs {
                acc = &acc + &eval_const_int_lin(db, x)?;
            }
            Some(acc)
        }
        TermKind::IntMul(xs) => {
            let mut prod = BigInt::one();
            for &x in xs {
                prod = &prod * &eval_const_int_lin(db, x)?;
            }
            Some(prod)
        }
        _ => None,
    }
}

fn add_coeffs(acc: &mut BTreeMap<TermId, BigInt>, terms: &[(TermId, BigInt)], negate: bool) {
    for (v, c) in terms {
        let delta = if negate { -c } else { c.clone() };
        if delta.is_zero() {
            continue;
        }
        match acc.entry(*v) {
            Entry::Occupied(mut occ) => {
                let sum = occ.get() + &delta;
                if sum.is_zero() {
                    occ.remove();
                } else {
                    occ.insert(sum);
                }
            }
            Entry::Vacant(vac) => {
                vac.insert(delta);
            }
        }
    }
}

/// Build the `LinRow` for `lhs - rhs <= -strict_offset` (`strict_offset` is `0` for `<=`, `1` for `<`).
fn make_le_row(db: &TermDb, lhs: TermId, rhs: TermId, strict_offset: i64) -> LinRow {
    let (cl, kl) = linearize_int(db, lhs);
    let (cr, kr) = linearize_int(db, rhs);
    let mut map: BTreeMap<TermId, BigInt> = BTreeMap::new();
    add_coeffs(&mut map, &cl, false);
    add_coeffs(&mut map, &cr, true);
    let mut rhs_val = &kr - &kl;
    if strict_offset != 0 {
        rhs_val = &rhs_val - &BigInt::from_i64(strict_offset);
    }
    LinRow { coeffs: map.into_iter().collect(), rhs: rhs_val }
}

/// Convert an active trail literal into 0, 1, or 2 linear `<=` inequalities.
///
/// - `pos IntLe(a, b)` => `[a - b <= 0]`
/// - `neg IntLe(a, b)` => `[b - a <= -1]`
/// - `pos IntLt(a, b)` => `[a - b <= -1]`
/// - `neg IntLt(a, b)` => `[b - a <= 0]`
/// - `pos Eq(a, b)` (`Sort::Int`) => `[a - b <= 0, b - a <= 0]`
/// - Any other literal (including `neg Eq(a, b)` on `Int`) => `[]`
pub fn parse_int_lit_to_ineqs(db: &TermDb, lit: Lit) -> Vec<LinRow> {
    match db.kind(lit.term) {
        TermKind::IntLe(a, b) => {
            if lit.pos {
                vec![make_le_row(db, *a, *b, 0)]
            } else {
                vec![make_le_row(db, *b, *a, 1)]
            }
        }
        TermKind::IntLt(a, b) => {
            if lit.pos {
                vec![make_le_row(db, *a, *b, 1)]
            } else {
                vec![make_le_row(db, *b, *a, 0)]
            }
        }
        TermKind::Eq(a, b)
            if lit.pos && *db.sort(*a) == Sort::Int && *db.sort(*b) == Sort::Int =>
        {
            vec![make_le_row(db, *a, *b, 0), make_le_row(db, *b, *a, 0)]
        }
        _ => Vec::new(),
    }
}

struct Constraint {
    row: LinRow,
    src_lit: Lit,
    /// `+1` for standard inequalities and `pos Eq(a, b)` row `a - b <= 0`;
    /// `-1` for `pos Eq(a, b)` row `b - a <= 0`.
    sign: i8,
}

/// Check the active `Int` constraints on `trail` via exact Rational Simplex,
/// emitting a self-checked `ProofRule::LiaFarkas` conflict on rational UNSAT,
/// a branch-and-bound split on fractional variables, or a trichotomy split on
/// violated `Int` disequalities.
pub fn check_lia(
    db: &TermDb,
    trail: &[Lit],
    deadline: Option<Instant>,
    proof: &mut ProofLog,
) -> LiaOutcome {
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return LiaOutcome::Unknown("timeout".to_string());
    }
    let mut seen_lits: HashSet<Lit> = HashSet::new();
    let mut constraints: Vec<Constraint> = Vec::new();
    let mut diseqs: Vec<(TermId, TermId)> = Vec::new();
    let mut var_set: BTreeSet<TermId> = BTreeSet::new();

    for &lit in trail {
        if !seen_lits.insert(lit) {
            continue;
        }
        if !lit.pos {
            if let TermKind::Eq(a, b) = db.kind(lit.term) {
                if *db.sort(*a) == Sort::Int && *db.sort(*b) == Sort::Int {
                    diseqs.push((*a, *b));
                    continue;
                }
            }
        }
        let rows = parse_int_lit_to_ineqs(db, lit);
        for (idx, row) in rows.into_iter().enumerate() {
            let sign: i8 = if idx == 0 { 1 } else { -1 };
            if row.coeffs.is_empty() {
                if row.rhs.is_neg() {
                    return build_farkas_conflict(db, vec![(lit, sign, BigRat::one())], proof);
                }
                // `0 <= c` with `c >= 0` is a tautology; omit from tableau.
                continue;
            }
            for &(v, _) in &row.coeffs {
                var_set.insert(v);
            }
            constraints.push(Constraint { row, src_lit: lit, sign });
        }
    }

    let var_terms: Vec<TermId> = var_set.into_iter().collect();
    let n = var_terms.len();
    let m = constraints.len();
    let total_vars = n + m;

    let mut var_index: HashMap<TermId, usize> = HashMap::with_capacity(n);
    for (idx, &t) in var_terms.iter().enumerate() {
        var_index.insert(t, idx);
    }

    // Variable indices `0..n` are unbounded original atomic `Int` variables.
    // Variable indices `n..n+m` are upper-bounded slacks `s_i <= rhs_i` (no lower bounds).
    let mut upper: Vec<Option<BigRat>> = vec![None; total_vars];
    let mut val: Vec<BigRat> = vec![BigRat::zero(); total_vars];
    let mut rows: BTreeMap<usize, BTreeMap<usize, BigRat>> = BTreeMap::new();
    let mut col_rows: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); total_vars];

    for (i, c) in constraints.iter().enumerate() {
        let slack = n + i;
        upper[slack] = Some(BigRat::from_int(c.row.rhs.clone()));
        let mut row_map: BTreeMap<usize, BigRat> = BTreeMap::new();
        for (v, coeff) in &c.row.coeffs {
            let vj = var_index[v];
            row_map.insert(vj, BigRat::from_int(coeff.clone()));
            col_rows[vj].insert(slack);
        }
        rows.insert(slack, row_map);
    }

    // Dutertre-de Moura Simplex with Bland's rule.
    for _ in 0..MAX_PIVOTS {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return LiaOutcome::Unknown("timeout".to_string());
        }
        // 1. Smallest-index basic variable violating its upper bound.
        let mut leaving: Option<usize> = None;
        for &b in rows.keys() {
            if let Some(u_b) = &upper[b] {
                if val[b] > *u_b {
                    leaving = Some(b);
                    break;
                }
            }
        }
        let Some(b) = leaving else {
            // Rational solution found; check integrality. First try GCD divisibility cuts on
            // active equalities (`sum c_j x_j = rhs` with `gcd(|c_j|) > 1` not dividing `rhs`)
            // so unbounded parity contradictions (e.g. `-2*x - 2*y = 5`) close in 1 split.
            if var_terms.iter().enumerate().any(|(j, _)| !val[j].is_int()) {
                for (lit_idx, &lit) in seen_lits.iter().enumerate() {
                    if (lit_idx & 0x3f) == 0 && deadline.is_some_and(|d| Instant::now() >= d) {
                        return LiaOutcome::Unknown("timeout".to_string());
                    }
                    let eq_rows = parse_int_lit_to_ineqs(db, lit);
                    if eq_rows.len() == 2 && !eq_rows[0].coeffs.is_empty() {
                        let mut g = BigInt::zero();
                        for (_, c) in &eq_rows[0].coeffs {
                            g = g.gcd(c);
                        }
                        if g > BigInt::one() {
                            let (q, rem) = eq_rows[0].rhs.div_rem_euclid(&g);
                            if !rem.is_zero() {
                                let reduced: Vec<(TermId, BigInt)> = eq_rows[0]
                                    .coeffs
                                    .iter()
                                    .map(|(v, c)| (*v, c.div_rem_euclid(&g).0))
                                    .collect();
                                if reduced.len() == 1 && reduced[0].1 == BigInt::one() {
                                    return LiaOutcome::Split { expr: reduced[0].0, bound: q };
                                }
                                return LiaOutcome::GcdSplit { coeffs: reduced, bound: q };
                            }
                        }
                    }
                }
            }
            for (j, &var_id) in var_terms.iter().enumerate() {
                if !val[j].is_int() {
                    return LiaOutcome::Split { expr: var_id, bound: val[j].floor() };
                }
            }
            let mut model: HashMap<TermId, BigInt> = HashMap::with_capacity(n);
            for (j, &var_id) in var_terms.iter().enumerate() {
                model.insert(var_id, val[j].num.clone());
            }
            for (diseq_idx, &(lhs, rhs)) in diseqs.iter().enumerate() {
                if (diseq_idx & 0x3f) == 0 && deadline.is_some_and(|d| Instant::now() >= d) {
                    return LiaOutcome::Unknown("timeout".to_string());
                }
                let lv = eval_int_term(db, &mut model, lhs);
                let rv = eval_int_term(db, &mut model, rhs);
                if lv == rv {
                    return LiaOutcome::DiseqSplit { lhs, rhs };
                }
            }
            return LiaOutcome::Sat(model);
        };

        // 2. Smallest-index eligible non-basic variable in row `b` to decrease `val[b]`.
        let mut entering: Option<usize> = None;
        for (&k, c_k) in &rows[&b] {
            let eligible = if c_k.is_pos() {
                // Decreasing `k` decreases `b`; no variable has a lower bound.
                true
            } else if c_k.is_neg() {
                // Increasing `k` decreases `b`; legal when unbounded or strictly below upper bound.
                match &upper[k] {
                    None => true,
                    Some(u_k) => val[k] < *u_k,
                }
            } else {
                false
            };
            if eligible {
                entering = Some(k);
                break;
            }
        }

        let Some(e) = entering else {
            // Infeasible over Q: every entry `c_k` in row `b` has `k >= n` and `c_k < 0`,
            // so `1 * s_{b-n} + sum (-c_k) * s_{k-n} = 0` is directly a positive Farkas proof.
            let mut raw_weights: Vec<(Lit, i8, BigRat)> = Vec::new();
            let cb = &constraints[b - n];
            raw_weights.push((cb.src_lit, cb.sign, BigRat::one()));
            for (&k, c_k) in &rows[&b] {
                if c_k.is_zero() {
                    continue;
                }
                assert!(k >= n, "unbounded variable cannot block Simplex pivot");
                assert!(c_k.is_neg(), "positive coefficient cannot block Simplex pivot");
                let ck = &constraints[k - n];
                raw_weights.push((ck.src_lit, ck.sign, -c_k));
            }
            return build_farkas_conflict(db, raw_weights, proof);
        };

        // 3. Pivot leaving `b` with entering `e` and update `val`.
        let mut row_b = rows.remove(&b).expect("leaving variable must be basic");
        for &k in row_b.keys() {
            col_rows[k].remove(&b);
        }
        let a = row_b.remove(&e).expect("entering variable must appear in leaving row");
        let inv_a = a.recip();

        let upper_b = upper[b].clone().expect("leaving variable must have an upper bound");
        let theta = &(&upper_b - &val[b]) * &inv_a;
        val[b] = upper_b;
        val[e] = &val[e] + &theta;

        let mut row_e: BTreeMap<usize, BigRat> = BTreeMap::new();
        row_e.insert(b, inv_a.clone());
        col_rows[b].insert(e);
        for (k, c_k) in row_b {
            let w = -&(&c_k * &inv_a);
            if !w.is_zero() {
                row_e.insert(k, w);
                col_rows[k].insert(e);
            }
        }

        let affected: Vec<usize> = col_rows[e].iter().copied().collect();
        for r in affected {
            let row_r = rows.get_mut(&r).expect("col_rows must reference a basic row");
            let d = row_r.remove(&e).expect("col_rows must match row entries");
            col_rows[e].remove(&r);
            val[r] = &val[r] + &(&d * &theta);

            for (&k, w) in &row_e {
                let delta = &d * w;
                match row_r.entry(k) {
                    Entry::Occupied(mut occ) => {
                        let updated = occ.get() + &delta;
                        if updated.is_zero() {
                            occ.remove();
                            col_rows[k].remove(&r);
                        } else {
                            occ.insert(updated);
                        }
                    }
                    Entry::Vacant(vac) => {
                        if !delta.is_zero() {
                            vac.insert(delta);
                            col_rows[k].insert(r);
                        }
                    }
                }
            }
        }
        rows.insert(e, row_e);
    }

    // Pivot budget reached: return Unknown rather than an unverified floored assignment.
    LiaOutcome::Unknown(format!("LIA Simplex pivot limit ({MAX_PIVOTS}) reached"))
}

fn eval_int_term(db: &TermDb, model: &mut HashMap<TermId, BigInt>, t: TermId) -> BigInt {
    let (coeffs, mut acc) = linearize_int(db, t);
    for (var, c) in coeffs {
        let v = model.entry(var).or_insert_with(BigInt::zero);
        acc = &acc + &(&c * &*v);
    }
    acc
}

fn build_farkas_conflict(
    db: &TermDb,
    raw_weights: Vec<(Lit, i8, BigRat)>,
    proof: &mut ProofLog,
) -> LiaOutcome {
    // Combine by `src_lit`: for `pos Eq(a, b)`, `r_pos` on `a - b <= 0` and `r_neg` on
    // `b - a <= 0` combine to net weight `r_pos - r_neg`.
    let mut net: BTreeMap<Lit, BigRat> = BTreeMap::new();
    for (lit, sign, w) in raw_weights {
        let signed = if sign > 0 { w } else { -&w };
        match net.entry(lit) {
            Entry::Occupied(mut occ) => {
                let sum = occ.get() + &signed;
                occ.insert(sum);
            }
            Entry::Vacant(vac) => {
                vac.insert(signed);
            }
        }
    }

    let active: Vec<(Lit, BigRat)> = net.into_iter().filter(|(_, w)| !w.is_zero()).collect();
    let mut lcm_den = BigInt::one();
    for (_, w) in &active {
        lcm_den = lcm_den.lcm(&w.den);
    }

    let mut clause: Vec<Lit> = Vec::with_capacity(active.len());
    let mut mults: Vec<BigInt> = Vec::with_capacity(active.len());
    for (lit, w) in active {
        let (scale, rem) = BigInt::div_rem_unsigned(&lcm_den, &w.den);
        debug_assert!(rem.is_zero());
        clause.push(lit.invert());
        mults.push(&w.num * &scale);
    }

    // Divide out common positive GCD to keep certificate integers small.
    let mut g = BigInt::zero();
    for m in &mults {
        g = g.gcd(m);
    }
    if g > BigInt::one() {
        for m in &mut mults {
            let (q, rem) = BigInt::div_rem_unsigned(m, &g);
            debug_assert!(rem.is_zero());
            *m = if m.is_neg() { -q } else { q };
        }
    }

    verify_farkas_cert(db, &clause, &mults);
    let step = proof.add(clause.clone(), ProofRule::LiaFarkas { mults });
    LiaOutcome::Conflict(clause, step)
}

fn verify_farkas_cert(db: &TermDb, clause: &[Lit], mults: &[BigInt]) {
    assert_eq!(clause.len(), mults.len(), "Farkas clause/mults length mismatch");
    assert!(!clause.is_empty(), "Farkas conflict cannot be empty");

    let mut coeff_sums: BTreeMap<TermId, BigInt> = BTreeMap::new();
    let mut rhs_sum = BigInt::zero();

    for (&cl_lit, mult) in clause.iter().zip(mults.iter()) {
        assert!(!mult.is_zero(), "Farkas multiplier must be nonzero");
        let src_lit = cl_lit.invert();
        let rows = parse_int_lit_to_ineqs(db, src_lit);
        let (row, pos_mult) = match rows.len() {
            1 => {
                assert!(mult.is_pos(), "non-Eq Farkas multiplier must be strictly positive");
                (&rows[0], mult.clone())
            }
            2 => {
                if mult.is_pos() {
                    (&rows[0], mult.clone())
                } else {
                    (&rows[1], -mult)
                }
            }
            n => panic!("Farkas source literal parsed to {n} inequalities"),
        };
        for (v, c) in &row.coeffs {
            let prod = &pos_mult * c;
            match coeff_sums.entry(*v) {
                Entry::Occupied(mut occ) => {
                    let sum = occ.get() + &prod;
                    occ.insert(sum);
                }
                Entry::Vacant(vac) => {
                    vac.insert(prod);
                }
            }
        }
        rhs_sum = &rhs_sum + &(&pos_mult * &row.rhs);
    }

    for (v, sum) in &coeff_sums {
        assert!(sum.is_zero(), "Farkas cancellation failed for variable {:?}: sum = {}", v, sum);
    }
    assert!(rhs_sum.is_neg(), "Farkas RHS sum must be strictly negative, got {}", rhs_sum);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linearize_int_handles_linear_and_nonlinear() {
        let mut db = TermDb::new();
        let x = db.mk_var("x", Sort::Int);
        let y = db.mk_var("y", Sort::Int);
        let c2 = db.mk_int(BigInt::from_i64(2));
        let c3 = db.mk_int(BigInt::from_i64(3));
        let two_x = db.mk(TermKind::IntMul(vec![c2, x]));
        let sum = db.mk(TermKind::IntAdd(vec![two_x, c3]));
        let neg_y = db.mk(TermKind::IntNeg(y));
        let expr = db.mk(TermKind::IntSub(sum, neg_y));
        let (coeffs, k) = linearize_int(&db, expr);
        assert_eq!(coeffs, vec![(x, BigInt::from_i64(2)), (y, BigInt::one())]);
        assert_eq!(k, BigInt::from_i64(3));

        // Nonlinear product `x * y` is treated as an atomic variable.
        let xy = db.mk(TermKind::IntMul(vec![x, y]));
        let (nl_coeffs, nl_k) = linearize_int(&db, xy);
        assert_eq!(nl_coeffs, vec![(xy, BigInt::one())]);
        assert_eq!(nl_k, BigInt::zero());
    }

    #[test]
    fn simplex_unsat_and_farkas_certificate() {
        let mut db = TermDb::new();
        let x = db.mk_var("x", Sort::Int);
        let y = db.mk_var("y", Sort::Int);
        let c1 = db.mk_int(BigInt::from_i64(1));
        let c5 = db.mk_int(BigInt::from_i64(5));

        // x <= 1, y >= 5 (i.e. !(y < 5)), x = y => UNSAT
        let le_x_1 = db.mk_int_le(x, c1);
        let lt_y_5 = db.mk_int_lt(y, c5);
        let eq_x_y = db.mk_eq(x, y);

        let trail = vec![Lit::pos(le_x_1), Lit::neg(lt_y_5), Lit::pos(eq_x_y)];
        let mut proof = ProofLog::new();
        match check_lia(&db, &trail, None, &mut proof) {
            LiaOutcome::Conflict(clause, step_id) => {
                assert_eq!(clause.len(), 3);
                let step = proof.get(step_id);
                assert_eq!(step.clause, clause);
                match &step.rule {
                    ProofRule::LiaFarkas { mults } => {
                        assert_eq!(mults.len(), 3);
                        // Verify `pos Eq(x, y)` got `-1` (using `y - x <= 0`).
                        let eq_pos = clause.iter().position(|&l| l == Lit::neg(eq_x_y)).unwrap();
                        assert_eq!(mults[eq_pos], BigInt::from_i64(-1));
                    }
                    other => panic!("expected LiaFarkas, got {:?}", other),
                }
            }
            other => panic!("expected Conflict, got {:?}", other),
        }
    }

    #[test]
    fn constant_contradiction_emits_unit_farkas() {
        let mut db = TermDb::new();
        let c3 = db.mk_int(BigInt::from_i64(3));
        let c5 = db.mk_int(BigInt::from_i64(5));
        let bad_le = db.mk_int_le(c5, c3);
        let mut proof = ProofLog::new();
        match check_lia(&db, &[Lit::pos(bad_le)], None, &mut proof) {
            LiaOutcome::Conflict(clause, step_id) => {
                assert_eq!(clause, vec![Lit::neg(bad_le)]);
                assert_eq!(
                    proof.get(step_id).rule,
                    ProofRule::LiaFarkas { mults: vec![BigInt::one()] }
                );
            }
            other => panic!("expected Conflict, got {:?}", other),
        }

        let bad_eq = db.mk_eq(c3, c5);
        match check_lia(&db, &[Lit::pos(bad_eq)], None, &mut proof) {
            LiaOutcome::Conflict(clause, step_id) => {
                assert_eq!(clause, vec![Lit::neg(bad_eq)]);
                assert_eq!(
                    proof.get(step_id).rule,
                    ProofRule::LiaFarkas { mults: vec![BigInt::from_i64(-1)] }
                );
            }
            other => panic!("expected Conflict, got {:?}", other),
        }
    }

    #[test]
    fn branch_and_bound_split_and_refutation() {
        let mut db = TermDb::new();
        let x = db.mk_var("x", Sort::Int);
        let c2 = db.mk_int(BigInt::from_i64(2));
        let c1 = db.mk_int(BigInt::from_i64(1));
        let c0 = db.mk_int(BigInt::zero());
        let two_x = db.mk(TermKind::IntMul(vec![c2, x]));
        let eq = db.mk_eq(two_x, c1);

        // 2 * x = 1 has rational solution x = 1/2 => Split { expr: x, bound: 0 }.
        let mut proof = ProofLog::new();
        match check_lia(&db, &[Lit::pos(eq)], None, &mut proof) {
            LiaOutcome::Split { expr, bound } => {
                assert_eq!(expr, x);
                assert_eq!(bound, BigInt::zero());
            }
            other => panic!("expected Split, got {:?}", other),
        }

        // Branch 1: x <= 0 => UNSAT with Farkas.
        let x_le_0 = db.mk_int_le(x, c0);
        assert!(matches!(
            check_lia(&db, &[Lit::pos(eq), Lit::pos(x_le_0)], None, &mut proof),
            LiaOutcome::Conflict(_, _)
        ));

        // Branch 2: 1 <= x => UNSAT with Farkas.
        let one_le_x = db.mk_int_le(c1, x);
        assert!(matches!(
            check_lia(&db, &[Lit::pos(eq), Lit::pos(one_le_x)], None, &mut proof),
            LiaOutcome::Conflict(_, _)
        ));
    }

    #[test]
    fn diseq_split_and_sat_model() {
        let mut db = TermDb::new();
        let x = db.mk_var("x", Sort::Int);
        let y = db.mk_var("y", Sort::Int);
        let c3 = db.mk_int(BigInt::from_i64(3));
        let c4 = db.mk_int(BigInt::from_i64(4));
        let eq_x_3 = db.mk_eq(x, c3);
        let eq_y_3 = db.mk_eq(y, c3);
        let eq_x_y = db.mk_eq(x, y);

        let mut proof = ProofLog::new();
        match check_lia(&db, &[Lit::pos(eq_x_3), Lit::pos(eq_y_3), Lit::neg(eq_x_y)], None, &mut proof)
        {
            LiaOutcome::DiseqSplit { lhs, rhs } => {
                assert_eq!(lhs, x);
                assert_eq!(rhs, y);
            }
            other => panic!("expected DiseqSplit, got {:?}", other),
        }

        let eq_y_4 = db.mk_eq(y, c4);
        match check_lia(&db, &[Lit::pos(eq_x_3), Lit::pos(eq_y_4), Lit::neg(eq_x_y)], None, &mut proof)
        {
            LiaOutcome::Sat(model) => {
                assert_eq!(model.get(&x), Some(&BigInt::from_i64(3)));
                assert_eq!(model.get(&y), Some(&BigInt::from_i64(4)));
            }
            other => panic!("expected Sat, got {:?}", other),
        }
    }

    #[test]
    fn atomic_bv2nat_and_multivar_farkas() {
        let mut db = TermDb::new();
        let a = db.mk_var("a", Sort::Bv(8));
        let b = db.mk_var("b", Sort::Bv(8));
        let na = db.mk_bv2nat(a);
        let nb = db.mk_bv2nat(b);
        let sum = db.mk(TermKind::IntAdd(vec![na, nb]));
        let c10 = db.mk_int(BigInt::from_i64(10));
        let c6 = db.mk_int(BigInt::from_i64(6));
        let c4 = db.mk_int(BigInt::from_i64(4));

        // bv2nat(a) + bv2nat(b) <= 10, !(bv2nat(a) <= 6), !(bv2nat(b) <= 4) => UNSAT
        let l1 = Lit::pos(db.mk_int_le(sum, c10));
        let l2 = Lit::neg(db.mk_int_le(na, c6));
        let l3 = Lit::neg(db.mk_int_le(nb, c4));
        let mut proof = ProofLog::new();
        match check_lia(&db, &[l1, l2, l3], None, &mut proof) {
            LiaOutcome::Conflict(clause, step_id) => {
                assert_eq!(clause.len(), 3);
                assert!(matches!(proof.get(step_id).rule, ProofRule::LiaFarkas { .. }));
            }
            other => panic!("expected Conflict, got {:?}", other),
        }
    }

    #[test]
    fn nary_int_mul_linearization_and_farkas() {
        let mut db = TermDb::new();
        let x = db.mk_var("x", Sort::Int);
        let c0 = db.mk_int(BigInt::zero());
        let c1 = db.mk_int(BigInt::from_i64(1));
        let c2 = db.mk_int(BigInt::from_i64(2));
        let c3 = db.mk_int(BigInt::from_i64(3));
        let c5 = db.mk_int(BigInt::from_i64(5));
        let x_plus_1 = db.mk(TermKind::IntAdd(vec![x, c1]));
        // (* 2 (+ x 1) 3) = 6*x + 6
        let prod = db.mk(TermKind::IntMul(vec![c2, x_plus_1, c3]));
        let (cs, k) = linearize_int(&db, prod);
        assert_eq!(cs, vec![(x, BigInt::from_i64(6))]);
        assert_eq!(k, BigInt::from_i64(6));

        // Zero factor annihilates linear product: (* 2 0 x) = 0
        let zero_prod = db.mk(TermKind::IntMul(vec![c2, c0, x]));
        assert_eq!(linearize_int(&db, zero_prod), (Vec::new(), BigInt::zero()));

        // Variable-cancelling factor `(a - a) * y` stays opaque/nonlinear (matches Lean `evalConstIntLin?`).
        let y = db.mk_var("y", Sort::Int);
        let a_minus_a = db.mk(TermKind::IntSub(x, x));
        let cancel_prod = db.mk(TermKind::IntMul(vec![a_minus_a, y]));
        assert_eq!(linearize_int(&db, cancel_prod), (vec![(cancel_prod, BigInt::one())], BigInt::zero()));

        // x >= 0 and (* 2 (+ x 1) 3) <= 5 => UNSAT with self-checked Farkas certificate.
        let l1 = Lit::pos(db.mk_int_le(c0, x));
        let l2 = Lit::pos(db.mk_int_le(prod, c5));
        let mut proof = ProofLog::new();
        match check_lia(&db, &[l1, l2], None, &mut proof) {
            LiaOutcome::Conflict(clause, step_id) => {
                assert_eq!(clause.len(), 2);
                assert!(matches!(proof.get(step_id).rule, ProofRule::LiaFarkas { .. }));
            }
            other => panic!("expected Conflict, got {:?}", other),
        }
    }

    #[test]
    fn expired_deadline_returns_timeout() {
        let mut db = TermDb::new();
        let x = db.mk_var("x", Sort::Int);
        let c0 = db.mk_int(BigInt::zero());
        let l = Lit::pos(db.mk_int_le(c0, x));
        let mut proof = ProofLog::new();
        let past = Instant::now();
        match check_lia(&db, &[l], Some(past), &mut proof) {
            LiaOutcome::Unknown(reason) => assert_eq!(reason, "timeout"),
            other => panic!("expected Unknown(timeout), got {:?}", other),
        }
    }
}
