// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Multi-limb polynomial quotient and carry-witness solver (`bv-smt --solve-limb`).
//!
//! Given polynomial equations `hyp_i.lhs = hyp_i.rhs` over `Z[x_0, ...]` and an optional modulus
//! `p >= 0`, searches for exact polynomial witnesses `quotient` and `cofactors[0..n]` such that
//! identically in `Z[x_0, ...]`:
//!
//!   `lhs - rhs = quotient * p + sum_i cofactors[i] * (hyp_i.lhs - hyp_i.rhs)`.
//!
//! Every emitted witness is independently self-verified over `Z[x_0, ...]` before returning.

use crate::bigint::{BigInt, BigRat};
use serde::{Deserialize, Deserializer, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_MS: u64 = 2000;
const MAX_POW_EXP: u32 = 64;
const MAX_POLY_TERMS: usize = 50_000;
const MAX_REDUCE_PASSES: usize = 256;
const MAX_LINALG_MONOMS: usize = 256;
const MAX_LINALG_EQS: usize = 128;
const MAX_SPOLY_BASIS: usize = 32;
const MAX_SPOLY_TERMS: usize = 128;
const MAX_SPOLY_PAIRS: usize = 64;

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

fn deserialize_modulus<'de, D>(deserializer: D) -> Result<BigInt, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<BigInt>::deserialize(deserializer)?;
    Ok(opt.unwrap_or_else(BigInt::zero))
}

/// Multivariate polynomial expression AST for `bv-smt --solve-limb`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum PolyExpr {
    Const { val: BigInt },
    Var { id: u32 },
    Add { a: Box<PolyExpr>, b: Box<PolyExpr> },
    Sub { a: Box<PolyExpr>, b: Box<PolyExpr> },
    Mul { a: Box<PolyExpr>, b: Box<PolyExpr> },
    Neg { a: Box<PolyExpr> },
    Pow { base: Box<PolyExpr>, exp: u32 },
}

impl PolyExpr {
    pub fn constant(val: BigInt) -> Self {
        Self::Const { val }
    }

    pub fn zero() -> Self {
        Self::Const { val: BigInt::zero() }
    }

    pub fn one() -> Self {
        Self::Const { val: BigInt::one() }
    }

    pub fn var(id: u32) -> Self {
        Self::Var { id }
    }

    pub fn add(a: Self, b: Self) -> Self {
        Self::Add { a: Box::new(a), b: Box::new(b) }
    }

    pub fn sub(a: Self, b: Self) -> Self {
        Self::Sub { a: Box::new(a), b: Box::new(b) }
    }

    pub fn mul(a: Self, b: Self) -> Self {
        Self::Mul { a: Box::new(a), b: Box::new(b) }
    }

    pub fn neg(a: Self) -> Self {
        Self::Neg { a: Box::new(a) }
    }

    pub fn pow(base: Self, exp: u32) -> Self {
        Self::Pow { base: Box::new(base), exp }
    }
}

/// Polynomial equality hypothesis `lhs = rhs`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LimbHyp {
    pub lhs: PolyExpr,
    pub rhs: PolyExpr,
}

/// JSON request accepted by `bv-smt --solve-limb`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LimbRequest {
    pub lhs: PolyExpr,
    pub rhs: PolyExpr,
    #[serde(default, deserialize_with = "deserialize_modulus")]
    pub modulus: BigInt,
    #[serde(default)]
    pub hyps: Vec<LimbHyp>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

/// JSON response emitted by `bv-smt --solve-limb`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum LimbResponse {
    Proved { quotient: PolyExpr, cofactors: Vec<PolyExpr> },
    Unknown { reason: String },
}

/// Extended Euclidean algorithm: returns `(g, x, y)` with `g >= 0` and `a * x + b * y == g`.
pub fn ext_gcd(a: &BigInt, b: &BigInt) -> (BigInt, BigInt, BigInt) {
    let (mut old_r, mut r) = (a.abs(), b.abs());
    let (mut old_s, mut s) = (BigInt::one(), BigInt::zero());
    let (mut old_t, mut t) = (BigInt::zero(), BigInt::one());
    while !r.is_zero() {
        let (q, next_r) = BigInt::div_rem_unsigned(&old_r, &r);
        old_r = r;
        r = next_r;
        let next_s = &old_s - &(&q * &s);
        old_s = s;
        s = next_s;
        let next_t = &old_t - &(&q * &t);
        old_t = t;
        t = next_t;
    }
    let x = if a.is_neg() { -old_s } else { old_s };
    let y = if b.is_neg() { -old_t } else { old_t };
    (old_r, x, y)
}

/// Modular inverse of `a` modulo `p > 0` in `[0, p)`, if `gcd(|a|, p) == 1`.
pub fn mod_inv(a: &BigInt, p: &BigInt) -> Option<BigInt> {
    if !p.is_pos() {
        return None;
    }
    if *p == BigInt::one() {
        return Some(BigInt::zero());
    }
    let (g, x, _) = ext_gcd(a, p);
    if g == BigInt::one() { Some(x.div_rem_euclid(p).1) } else { None }
}

/// Balanced division by `p > 0`: returns `(q, r)` with `a == q * p + r` and `-p/2 < r <= p/2`.
pub fn balanced_div_rem(a: &BigInt, p: &BigInt) -> (BigInt, BigInt) {
    debug_assert!(p.is_pos());
    let (mut q, mut r) = a.div_rem_euclid(p);
    let two_r = &r + &r;
    if two_r > *p {
        r = &r - p;
        q = &q + &BigInt::one();
    }
    (q, r)
}

/// Exact division `a / b`, returning `Some(q)` iff `a == q * b`.
fn exact_div(a: &BigInt, b: &BigInt) -> Option<BigInt> {
    if b.is_zero() {
        return None;
    }
    let (q, r) = a.div_rem_euclid(b);
    if r.is_zero() { Some(q) } else { None }
}

/// Canonical monomial: sorted ascending by `var_id`, strictly positive exponents.
/// Ordered by graded lexicographic order with higher `var_id` treated as greater.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Default)]
pub struct Monom(pub Vec<(u32, u32)>);

impl Monom {
    pub fn one() -> Self {
        Self(Vec::new())
    }

    pub fn var(id: u32) -> Self {
        Self(vec![(id, 1)])
    }

    pub fn is_one(&self) -> bool {
        self.0.is_empty()
    }

    pub fn total_degree(&self) -> u64 {
        self.0.iter().map(|&(_, e)| e as u64).sum()
    }

    pub fn exp_of(&self, var: u32) -> u32 {
        match self.0.binary_search_by_key(&var, |&(v, _)| v) {
            Ok(idx) => self.0[idx].1,
            Err(_) => 0,
        }
    }

    pub fn mul(&self, other: &Self) -> Self {
        let mut out = Vec::with_capacity(self.0.len() + other.0.len());
        let (mut i, mut j) = (0, 0);
        while i < self.0.len() && j < other.0.len() {
            let (vi, ei) = self.0[i];
            let (vj, ej) = other.0[j];
            match vi.cmp(&vj) {
                Ordering::Less => {
                    out.push((vi, ei));
                    i += 1;
                }
                Ordering::Greater => {
                    out.push((vj, ej));
                    j += 1;
                }
                Ordering::Equal => {
                    out.push((vi, ei.saturating_add(ej)));
                    i += 1;
                    j += 1;
                }
            }
        }
        out.extend_from_slice(&self.0[i..]);
        out.extend_from_slice(&other.0[j..]);
        Self(out)
    }

    /// Returns `Some(self / divisor)` iff `divisor` divides `self`.
    pub fn div_exact(&self, divisor: &Self) -> Option<Self> {
        let mut out = Vec::with_capacity(self.0.len());
        let (mut i, mut j) = (0, 0);
        while i < self.0.len() && j < divisor.0.len() {
            let (vi, ei) = self.0[i];
            let (vj, ej) = divisor.0[j];
            match vi.cmp(&vj) {
                Ordering::Less => {
                    out.push((vi, ei));
                    i += 1;
                }
                Ordering::Greater => return None,
                Ordering::Equal => {
                    if ei < ej {
                        return None;
                    }
                    if ei > ej {
                        out.push((vi, ei - ej));
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        if j < divisor.0.len() {
            return None;
        }
        out.extend_from_slice(&self.0[i..]);
        Some(Self(out))
    }

    pub fn lcm(&self, other: &Self) -> Self {
        let mut out = Vec::with_capacity(self.0.len() + other.0.len());
        let (mut i, mut j) = (0, 0);
        while i < self.0.len() && j < other.0.len() {
            let (vi, ei) = self.0[i];
            let (vj, ej) = other.0[j];
            match vi.cmp(&vj) {
                Ordering::Less => {
                    out.push((vi, ei));
                    i += 1;
                }
                Ordering::Greater => {
                    out.push((vj, ej));
                    j += 1;
                }
                Ordering::Equal => {
                    out.push((vi, ei.max(ej)));
                    i += 1;
                    j += 1;
                }
            }
        }
        out.extend_from_slice(&self.0[i..]);
        out.extend_from_slice(&other.0[j..]);
        Self(out)
    }

    /// Decrease exponent of `var` by 1 (assumes `exp_of(var) >= 1`).
    pub fn dec_var(&self, var: u32) -> Self {
        let mut out = Vec::with_capacity(self.0.len());
        for &(v, e) in &self.0 {
            if v == var {
                if e > 1 {
                    out.push((v, e - 1));
                }
            } else {
                out.push((v, e));
            }
        }
        Self(out)
    }

    pub fn to_poly_expr(&self) -> PolyExpr {
        if self.0.is_empty() {
            return PolyExpr::one();
        }
        let mut iter = self.0.iter().map(|&(v, e)| {
            if e == 1 {
                PolyExpr::var(v)
            } else {
                PolyExpr::pow(PolyExpr::var(v), e)
            }
        });
        let first = iter.next().unwrap();
        iter.fold(first, PolyExpr::mul)
    }
}

impl Ord for Monom {
    fn cmp(&self, other: &Self) -> Ordering {
        let d = self.total_degree().cmp(&other.total_degree());
        if d != Ordering::Equal {
            return d;
        }
        let mut i = self.0.len();
        let mut j = other.0.len();
        while i > 0 && j > 0 {
            i -= 1;
            j -= 1;
            let (vi, ei) = self.0[i];
            let (vj, ej) = other.0[j];
            if vi != vj {
                return vi.cmp(&vj);
            }
            if ei != ej {
                return ei.cmp(&ej);
            }
        }
        i.cmp(&j)
    }
}

impl PartialOrd for Monom {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Canonical sparse multivariate polynomial over `BigInt`.
/// Invariant: terms are sorted in strictly descending order of `Monom`, and every coeff is nonzero.
#[derive(Clone, Debug, Eq, PartialEq, Default)]
pub struct Poly {
    pub terms: Vec<(Monom, BigInt)>,
}

impl Poly {
    pub fn zero() -> Self {
        Self { terms: Vec::new() }
    }

    pub fn one() -> Self {
        Self::constant(BigInt::one())
    }

    pub fn constant(c: BigInt) -> Self {
        if c.is_zero() {
            Self::zero()
        } else {
            Self { terms: vec![(Monom::one(), c)] }
        }
    }

    pub fn var(id: u32) -> Self {
        Self { terms: vec![(Monom::var(id), BigInt::one())] }
    }

    pub fn single_term(m: Monom, c: BigInt) -> Self {
        if c.is_zero() { Self::zero() } else { Self { terms: vec![(m, c)] } }
    }

    pub fn is_zero(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn leading_term(&self) -> Option<(&Monom, &BigInt)> {
        self.terms.first().map(|(m, c)| (m, c))
    }

    pub fn neg(&self) -> Self {
        Self { terms: self.terms.iter().map(|(m, c)| (m.clone(), -c)).collect() }
    }

    pub fn scale(&self, factor: &BigInt) -> Self {
        if factor.is_zero() || self.is_zero() {
            return Self::zero();
        }
        if *factor == BigInt::one() {
            return self.clone();
        }
        Self { terms: self.terms.iter().map(|(m, c)| (m.clone(), c * factor)).collect() }
    }

    pub fn add(&self, rhs: &Self) -> Self {
        let mut out = Vec::with_capacity(self.terms.len() + rhs.terms.len());
        let (mut i, mut j) = (0, 0);
        while i < self.terms.len() && j < rhs.terms.len() {
            match self.terms[i].0.cmp(&rhs.terms[j].0) {
                Ordering::Greater => {
                    out.push(self.terms[i].clone());
                    i += 1;
                }
                Ordering::Less => {
                    out.push(rhs.terms[j].clone());
                    j += 1;
                }
                Ordering::Equal => {
                    let sum = &self.terms[i].1 + &rhs.terms[j].1;
                    if !sum.is_zero() {
                        out.push((self.terms[i].0.clone(), sum));
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        out.extend_from_slice(&self.terms[i..]);
        out.extend_from_slice(&rhs.terms[j..]);
        Self { terms: out }
    }

    pub fn sub(&self, rhs: &Self) -> Self {
        let mut out = Vec::with_capacity(self.terms.len() + rhs.terms.len());
        let (mut i, mut j) = (0, 0);
        while i < self.terms.len() && j < rhs.terms.len() {
            match self.terms[i].0.cmp(&rhs.terms[j].0) {
                Ordering::Greater => {
                    out.push(self.terms[i].clone());
                    i += 1;
                }
                Ordering::Less => {
                    out.push((rhs.terms[j].0.clone(), -&rhs.terms[j].1));
                    j += 1;
                }
                Ordering::Equal => {
                    let diff = &self.terms[i].1 - &rhs.terms[j].1;
                    if !diff.is_zero() {
                        out.push((self.terms[i].0.clone(), diff));
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        out.extend_from_slice(&self.terms[i..]);
        for (m, c) in &rhs.terms[j..] {
            out.push((m.clone(), -c));
        }
        Self { terms: out }
    }

    pub fn mul_term(&self, monom: &Monom, coeff: &BigInt) -> Self {
        if coeff.is_zero() || self.is_zero() {
            return Self::zero();
        }
        if monom.is_one() {
            return self.scale(coeff);
        }
        // Multiplication by a fixed monomial preserves monomial order.
        Self {
            terms: self.terms.iter().map(|(m, c)| (m.mul(monom), c * coeff)).collect(),
        }
    }

    pub fn add_mul_term(&mut self, other: &Self, monom: &Monom, coeff: &BigInt) {
        if coeff.is_zero() || other.is_zero() {
            return;
        }
        let scaled = other.mul_term(monom, coeff);
        *self = self.add(&scaled);
    }

    pub fn mul_checked(&self, rhs: &Self, max_terms: usize) -> Result<Self, String> {
        if self.is_zero() || rhs.is_zero() {
            return Ok(Self::zero());
        }
        let mut acc: BTreeMap<Monom, BigInt> = BTreeMap::new();
        for (m1, c1) in &self.terms {
            for (m2, c2) in &rhs.terms {
                let prod_m = m1.mul(m2);
                let prod_c = c1 * c2;
                let entry = acc.entry(prod_m).or_insert_with(BigInt::zero);
                *entry = &*entry + &prod_c;
            }
            if acc.len() > max_terms * 2 {
                acc.retain(|_, c| !c.is_zero());
                if acc.len() > max_terms {
                    return Err("polynomial term limit exceeded during multiplication".into());
                }
            }
        }
        let mut terms: Vec<(Monom, BigInt)> =
            acc.into_iter().filter(|(_, c)| !c.is_zero()).collect();
        terms.reverse(); // BTreeMap iterates ascending; Poly stores descending.
        if terms.len() > max_terms {
            return Err("polynomial term limit exceeded".into());
        }
        Ok(Self { terms })
    }

    pub fn mul(&self, rhs: &Self) -> Self {
        self.mul_checked(rhs, usize::MAX / 4).expect("unbounded mul")
    }

    pub fn pow_checked(&self, exp: u32, max_terms: usize) -> Result<Self, String> {
        if exp > MAX_POW_EXP {
            return Err(format!("exponent {exp} exceeds limit {MAX_POW_EXP}"));
        }
        let mut res = Self::one();
        let mut base = self.clone();
        let mut e = exp;
        while e > 0 {
            if (e & 1) == 1 {
                res = res.mul_checked(&base, max_terms)?;
            }
            e >>= 1;
            if e > 0 {
                base = base.mul_checked(&base, max_terms)?;
            }
        }
        Ok(res)
    }

    /// Reduce all coefficients modulo `p > 0` into `(-p/2, p/2]`.
    pub fn mod_balanced(&self, p: &BigInt) -> Self {
        debug_assert!(p.is_pos());
        let mut terms = Vec::with_capacity(self.terms.len());
        for (m, c) in &self.terms {
            let (_, r) = balanced_div_rem(c, p);
            if !r.is_zero() {
                terms.push((m.clone(), r));
            }
        }
        Self { terms }
    }

    /// Divide every coefficient by `p > 0`, returning `None` if any coefficient is not divisible.
    pub fn exact_div_const(&self, p: &BigInt) -> Option<Self> {
        let mut terms = Vec::with_capacity(self.terms.len());
        for (m, c) in &self.terms {
            let q = exact_div(c, p)?;
            if !q.is_zero() {
                terms.push((m.clone(), q));
            }
        }
        Some(Self { terms })
    }

    /// Set of all variable IDs appearing in `self`.
    pub fn vars(&self) -> BTreeSet<u32> {
        let mut out = BTreeSet::new();
        for (m, _) in &self.terms {
            for &(v, _) in &m.0 {
                out.insert(v);
            }
        }
        out
    }

    /// Variables `v` such that `self = c * v + rest` with `c != 0` and `v` absent from `rest`.
    pub fn linear_pivots(&self) -> Vec<(u32, BigInt)> {
        let mut count: BTreeMap<u32, (usize, Option<BigInt>)> = BTreeMap::new();
        for (m, c) in &self.terms {
            let is_single_linear = m.0.len() == 1 && m.0[0].1 == 1;
            for &(v, _) in &m.0 {
                let entry = count.entry(v).or_insert((0, None));
                entry.0 += 1;
                if is_single_linear {
                    entry.1 = Some(c.clone());
                }
            }
        }
        count
            .into_iter()
            .filter_map(|(v, (cnt, coeff))| if cnt == 1 { coeff.map(|c| (v, c)) } else { None })
            .collect()
    }

    /// Evaluate a `PolyExpr` into a canonical `Poly`.
    pub fn eval_expr(
        expr: &PolyExpr,
        deadline: Option<Instant>,
        max_terms: usize,
    ) -> Result<Self, String> {
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            return Err("timeout while evaluating polynomial expression".into());
        }
        match expr {
            PolyExpr::Const { val } => Ok(Self::constant(val.clone())),
            PolyExpr::Var { id } => Ok(Self::var(*id)),
            PolyExpr::Neg { a } => Ok(Self::eval_expr(a, deadline, max_terms)?.neg()),
            PolyExpr::Add { a, b } => {
                let pa = Self::eval_expr(a, deadline, max_terms)?;
                let pb = Self::eval_expr(b, deadline, max_terms)?;
                let res = pa.add(&pb);
                if res.terms.len() > max_terms {
                    return Err("polynomial term limit exceeded".into());
                }
                Ok(res)
            }
            PolyExpr::Sub { a, b } => {
                let pa = Self::eval_expr(a, deadline, max_terms)?;
                let pb = Self::eval_expr(b, deadline, max_terms)?;
                let res = pa.sub(&pb);
                if res.terms.len() > max_terms {
                    return Err("polynomial term limit exceeded".into());
                }
                Ok(res)
            }
            PolyExpr::Mul { a, b } => {
                let pa = Self::eval_expr(a, deadline, max_terms)?;
                let pb = Self::eval_expr(b, deadline, max_terms)?;
                pa.mul_checked(&pb, max_terms)
            }
            PolyExpr::Pow { base, exp } => {
                let pb = Self::eval_expr(base, deadline, max_terms)?;
                pb.pow_checked(*exp, max_terms)
            }
        }
    }

    /// Emit a compact `PolyExpr` equivalent to `self`.
    pub fn to_poly_expr(&self) -> PolyExpr {
        if self.terms.is_empty() {
            return PolyExpr::zero();
        }
        fn pos_term_expr(m: &Monom, abs_c: &BigInt) -> PolyExpr {
            if m.is_one() {
                PolyExpr::constant(abs_c.clone())
            } else if *abs_c == BigInt::one() {
                m.to_poly_expr()
            } else {
                PolyExpr::mul(PolyExpr::constant(abs_c.clone()), m.to_poly_expr())
            }
        }

        let (m0, c0) = &self.terms[0];
        let mut acc = if c0.is_neg() {
            if m0.is_one() {
                PolyExpr::constant(c0.clone())
            } else {
                PolyExpr::neg(pos_term_expr(m0, &c0.abs()))
            }
        } else {
            pos_term_expr(m0, c0)
        };

        for (m, c) in &self.terms[1..] {
            if c.is_neg() {
                acc = PolyExpr::sub(acc, pos_term_expr(m, &c.abs()));
            } else {
                acc = PolyExpr::add(acc, pos_term_expr(m, c));
            }
        }
        acc
    }
}

/// Polynomial together with its exact cofactor provenance over the original hypotheses.
#[derive(Clone, Debug)]
struct TrackedPoly {
    poly: Poly,
    cofactors: BTreeMap<usize, Poly>,
}

impl TrackedPoly {
    fn from_hyp(idx: usize, poly: Poly) -> Self {
        let mut cofactors = BTreeMap::new();
        cofactors.insert(idx, Poly::one());
        Self { poly, cofactors }
    }

    fn add_mul_term(&mut self, other: &Self, m: &Monom, c: &BigInt, modulus: &BigInt) {
        if c.is_zero() {
            return;
        }
        self.poly.add_mul_term(&other.poly, m, c);
        if modulus.is_pos() {
            self.poly = self.poly.mod_balanced(modulus);
        }
        for (&idx, k) in &other.cofactors {
            let scaled = k.mul_term(m, c);
            if !scaled.is_zero() {
                let entry = self.cofactors.entry(idx).or_insert_with(Poly::zero);
                *entry = entry.add(&scaled);
                if modulus.is_pos() {
                    *entry = entry.mod_balanced(modulus);
                }
            }
        }
        self.cofactors.retain(|_, k| !k.is_zero());
    }
}

fn is_unit(c: &BigInt, p: &BigInt) -> bool {
    if c.is_zero() {
        return false;
    }
    if c.abs() == BigInt::one() {
        return true;
    }
    p.is_pos() && c.gcd(p) == BigInt::one()
}

/// Compute multiplier `s` such that `a - s * c == 0` (exact if `p == 0`, or mod `p` if `p > 0`).
/// Prefers exact division when available; falls back to balanced modular inverse when `p > 0`.
fn solve_coeff_mult(a: &BigInt, c: &BigInt, p: &BigInt) -> Option<BigInt> {
    if let Some(q) = exact_div(a, c) {
        return Some(if p.is_pos() { balanced_div_rem(&q, p).1 } else { q });
    }
    if p.is_pos() {
        let inv = mod_inv(c, p)?;
        let prod = a * &inv;
        return Some(balanced_div_rem(&prod, p).1);
    }
    None
}

/// Check whether every term in `rem` containing `var` can be reduced using pivot `(var, c)`.
fn can_fully_reduce_var(rem: &Poly, var: u32, c: &BigInt, p: &BigInt) -> bool {
    if is_unit(c, p) {
        return true;
    }
    for (m, a) in &rem.terms {
        if m.exp_of(var) > 0 && exact_div(a, c).is_none() {
            return false;
        }
    }
    true
}

/// Eliminate all occurrences of `var` from `rem` using `eq` (`eq = c * var + rest`, `var ∉ rest`),
/// accumulating the exact cofactor into `k_acc`.
fn reduce_rem_by_var(
    rem: &mut Poly,
    k_acc: &mut BTreeMap<usize, Poly>,
    eq: &TrackedPoly,
    var: u32,
    c: &BigInt,
    p: &BigInt,
    deadline: Instant,
) -> Result<bool, String> {
    let mut changed = false;
    let mut steps = 0usize;
    while steps < 4096 {
        if Instant::now() >= deadline {
            return Err("timeout during variable elimination".into());
        }
        // Pick the term with the highest exponent of `var` (ties broken by highest monomial).
        let target_term = rem
            .terms
            .iter()
            .filter(|(m, _)| m.exp_of(var) > 0)
            .max_by(|(m1, _), (m2, _)| m1.exp_of(var).cmp(&m2.exp_of(var)).then_with(|| m1.cmp(m2)))
            .map(|(m, a)| (m.clone(), a.clone()));

        let Some((m, a)) = target_term else {
            break;
        };
        let Some(s) = solve_coeff_mult(&a, c, p) else {
            break;
        };
        let q_m = m.dec_var(var);
        let neg_s = -&s;
        rem.add_mul_term(&eq.poly, &q_m, &neg_s);
        if p.is_pos() {
            *rem = rem.mod_balanced(p);
        }
        if rem.terms.len() > MAX_POLY_TERMS {
            return Err("polynomial term limit exceeded during elimination".into());
        }
        for (&idx, k) in &eq.cofactors {
            let entry = k_acc.entry(idx).or_insert_with(Poly::zero);
            entry.add_mul_term(k, &q_m, &s);
            if p.is_pos() {
                *entry = entry.mod_balanced(p);
            }
        }
        changed = true;
        steps += 1;
    }
    Ok(changed)
}

/// Reduce `rem` by leading-monomial multivariate division against `basis`.
fn reduce_rem_by_basis(
    rem: &mut Poly,
    k_acc: &mut BTreeMap<usize, Poly>,
    basis: &[TrackedPoly],
    p: &BigInt,
    deadline: Instant,
) -> Result<bool, String> {
    let mut any_changed = false;
    let mut steps = 0usize;
    while !rem.is_zero() && steps < 4096 {
        if Instant::now() >= deadline {
            return Err("timeout during multivariate reduction".into());
        }
        let mut reduced_this_round = false;
        // Scan terms of `rem` from highest monomial downward.
        let snapshot: Vec<(Monom, BigInt)> = rem.terms.clone();
        'term_loop: for (m, a) in &snapshot {
            for b in basis {
                let Some((lm, lc)) = b.poly.leading_term() else {
                    continue;
                };
                let Some(q_m) = m.div_exact(lm) else {
                    continue;
                };
                let Some(s) = solve_coeff_mult(a, lc, p) else {
                    continue;
                };
                let neg_s = -&s;
                rem.add_mul_term(&b.poly, &q_m, &neg_s);
                if p.is_pos() {
                    *rem = rem.mod_balanced(p);
                }
                if rem.terms.len() > MAX_POLY_TERMS {
                    return Err("polynomial term limit exceeded during reduction".into());
                }
                for (&idx, k) in &b.cofactors {
                    let entry = k_acc.entry(idx).or_insert_with(Poly::zero);
                    entry.add_mul_term(k, &q_m, &s);
                    if p.is_pos() {
                        *entry = entry.mod_balanced(p);
                    }
                }
                reduced_this_round = true;
                any_changed = true;
                steps += 1;
                break 'term_loop;
            }
        }
        if !reduced_this_round {
            break;
        }
    }
    Ok(any_changed)
}

/// Reduce one `TrackedPoly` by all other basis elements (by leading monomial).
fn reduce_tracked_by_basis(
    tp: &mut TrackedPoly,
    basis: &[TrackedPoly],
    skip_idx: Option<usize>,
    p: &BigInt,
    max_terms: usize,
    deadline: Instant,
) -> Result<bool, String> {
    let mut any_changed = false;
    let mut steps = 0usize;
    while !tp.poly.is_zero() && steps < 512 {
        if Instant::now() >= deadline {
            return Err("timeout during basis inter-reduction".into());
        }
        let mut reduced = false;
        let snapshot = tp.poly.terms.clone();
        'outer: for (m, a) in &snapshot {
            for (bi, b) in basis.iter().enumerate() {
                if skip_idx == Some(bi) {
                    continue;
                }
                let Some((lm, lc)) = b.poly.leading_term() else {
                    continue;
                };
                let Some(q_m) = m.div_exact(lm) else {
                    continue;
                };
                let Some(s) = solve_coeff_mult(a, lc, p) else {
                    continue;
                };
                let mut candidate = tp.clone();
                candidate.add_mul_term(b, &q_m, &(-&s), p);
                if candidate.poly.terms.len() <= max_terms {
                    *tp = candidate;
                    reduced = true;
                    any_changed = true;
                    steps += 1;
                    break 'outer;
                }
            }
        }
        if !reduced {
            break;
        }
    }
    Ok(any_changed)
}

/// Exact Gaussian elimination over `BigRat` solving `sum_j alpha_j * basis[j].poly == rem`.
/// When `p == 0`, requires integer `alpha_j`. When `p > 0`, lifts rational `alpha_j` with
/// denominator coprime to `p` into `Z/pZ`.
fn try_linear_algebra(
    rem: &mut Poly,
    k_acc: &mut BTreeMap<usize, Poly>,
    basis: &[TrackedPoly],
    p: &BigInt,
    deadline: Instant,
) -> bool {
    if rem.is_zero() || basis.is_empty() || basis.len() > MAX_LINALG_EQS {
        return rem.is_zero();
    }
    let mut monom_map: HashMap<Monom, usize> = HashMap::new();
    for (m, _) in &rem.terms {
        let next = monom_map.len();
        monom_map.entry(m.clone()).or_insert(next);
    }
    for b in basis {
        for (m, _) in &b.poly.terms {
            let next = monom_map.len();
            monom_map.entry(m.clone()).or_insert(next);
        }
        if monom_map.len() > MAX_LINALG_MONOMS {
            return false;
        }
    }
    let nrows = monom_map.len();
    let ncols = basis.len();
    if nrows == 0 || nrows > MAX_LINALG_MONOMS {
        return false;
    }

    // Augmented matrix `[A | b]` of size `nrows x (ncols + 1)`.
    let mut mat = vec![vec![BigRat::zero(); ncols + 1]; nrows];
    for (col, b) in basis.iter().enumerate() {
        for (m, c) in &b.poly.terms {
            let row = monom_map[m];
            mat[row][col] = BigRat::from_int(c.clone());
        }
    }
    for (m, c) in &rem.terms {
        let row = monom_map[m];
        mat[row][ncols] = BigRat::from_int(c.clone());
    }

    // Reduced row echelon form.
    let mut pivot_cols = Vec::new();
    let mut cur_row = 0usize;
    for col in 0..ncols {
        if Instant::now() >= deadline {
            return false;
        }
        let Some(piv_row) = (cur_row..nrows).find(|&r| !mat[r][col].is_zero()) else {
            continue;
        };
        mat.swap(cur_row, piv_row);
        let piv_val = mat[cur_row][col].clone();
        for c_idx in col..=ncols {
            if !mat[cur_row][c_idx].is_zero() {
                mat[cur_row][c_idx] = &mat[cur_row][c_idx] / &piv_val;
            }
        }
        for r in 0..nrows {
            if r == cur_row || mat[r][col].is_zero() {
                continue;
            }
            let factor = mat[r][col].clone();
            for c_idx in col..=ncols {
                if !mat[cur_row][c_idx].is_zero() {
                    let sub = &factor * &mat[cur_row][c_idx];
                    mat[r][c_idx] = &mat[r][c_idx] - &sub;
                }
            }
        }
        pivot_cols.push((cur_row, col));
        cur_row += 1;
        if cur_row == nrows {
            break;
        }
    }

    // Check consistency on zero rows.
    for row in mat.iter().take(nrows).skip(cur_row) {
        if !row[ncols].is_zero() {
            return false;
        }
    }

    // Extract particular solution (free variables = 0).
    let mut sol = vec![BigInt::zero(); ncols];
    for &(r, col) in &pivot_cols {
        let val = &mat[r][ncols];
        if val.is_zero() {
            continue;
        }
        if val.is_int() {
            sol[col] = if p.is_pos() { balanced_div_rem(&val.num, p).1 } else { val.num.clone() };
        } else if p.is_pos() {
            let Some(den_inv) = mod_inv(&val.den, p) else {
                return false;
            };
            sol[col] = balanced_div_rem(&(&val.num * &den_inv), p).1;
        } else {
            return false;
        }
    }

    // Apply solution and confirm cancellation.
    let mut new_rem = rem.clone();
    let one_m = Monom::one();
    for (col, alpha) in sol.iter().enumerate() {
        if !alpha.is_zero() {
            new_rem.add_mul_term(&basis[col].poly, &one_m, &(-alpha));
        }
    }
    if p.is_pos() {
        new_rem = new_rem.mod_balanced(p);
    }
    if !new_rem.is_zero() {
        return false;
    }

    *rem = new_rem;
    for (col, alpha) in sol.iter().enumerate() {
        if alpha.is_zero() {
            continue;
        }
        for (&idx, k) in &basis[col].cofactors {
            let entry = k_acc.entry(idx).or_insert_with(Poly::zero);
            entry.add_mul_term(k, &one_m, alpha);
            if p.is_pos() {
                *entry = entry.mod_balanced(p);
            }
        }
    }
    true
}

/// Bounded S-polynomial completion for small nonlinear ideals.
fn try_bounded_spoly_completion(
    rem: &mut Poly,
    k_acc: &mut BTreeMap<usize, Poly>,
    basis: &mut Vec<TrackedPoly>,
    p: &BigInt,
    deadline: Instant,
) -> Result<(), String> {
    if rem.is_zero() || basis.is_empty() || basis.len() > MAX_SPOLY_BASIS {
        return Ok(());
    }
    let mut pairs_tried = 0usize;
    let mut i = 0usize;
    while i < basis.len() && !rem.is_zero() && pairs_tried < MAX_SPOLY_PAIRS {
        let mut j = i + 1;
        while j < basis.len() && !rem.is_zero() && pairs_tried < MAX_SPOLY_PAIRS {
            if Instant::now() >= deadline {
                return Ok(());
            }
            pairs_tried += 1;
            let (Some((lm1, lc1)), Some((lm2, lc2))) =
                (basis[i].poly.leading_term(), basis[j].poly.leading_term())
            else {
                j += 1;
                continue;
            };
            // Skip coprime leading monomials (Buchberger's first criterion).
            let lcm_m = lm1.lcm(lm2);
            if lcm_m.total_degree() == lm1.total_degree() + lm2.total_degree() {
                j += 1;
                continue;
            }
            let (Some(m1), Some(m2)) = (lcm_m.div_exact(lm1), lcm_m.div_exact(lm2)) else {
                j += 1;
                continue;
            };
            let g = lc1.gcd(lc2);
            let (Some(s1), Some(s2)) = (exact_div(lc2, &g), exact_div(lc1, &g)) else {
                j += 1;
                continue;
            };
            let mut sp = TrackedPoly { poly: Poly::zero(), cofactors: BTreeMap::new() };
            sp.add_mul_term(&basis[i], &m1, &s1, p);
            sp.add_mul_term(&basis[j], &m2, &(-&s2), p);
            if sp.poly.terms.len() <= MAX_SPOLY_TERMS {
                let _ = reduce_tracked_by_basis(&mut sp, basis, None, p, MAX_SPOLY_TERMS, deadline);
                if !sp.poly.is_zero() && sp.poly.terms.len() <= MAX_SPOLY_TERMS {
                    if basis.len() < MAX_SPOLY_BASIS {
                        basis.push(sp);
                        let _ = reduce_rem_by_basis(rem, k_acc, basis, p, deadline)?;
                    }
                }
            }
            j += 1;
        }
        i += 1;
    }
    Ok(())
}

/// Acyclic leaf-peeling elimination.
///
/// Repeatedly removes dead equations (containing a count-1 unit variable absent from `rem`)
/// and peels active equations that have a count-1 linear pivot variable occurring in `rem`.
/// `arith_mod` is `0` during the exact-Z pre-pass and `p` during the modular pass; `check_mod`
/// is the problem modulus `p` used to detect early completion.
fn run_leaf_peeling(
    rem: &mut Poly,
    k_acc: &mut BTreeMap<usize, Poly>,
    active: &mut Vec<TrackedPoly>,
    arith_mod: &BigInt,
    check_mod: &BigInt,
    deadline: Instant,
) -> Result<(), String> {
    let mut peeling_rounds = 0usize;
    while !active.is_empty() && peeling_rounds < MAX_REDUCE_PASSES * 4 {
        let solved = if check_mod.is_zero() {
            rem.is_zero()
        } else {
            rem.mod_balanced(check_mod).is_zero()
        };
        if solved {
            break;
        }
        if Instant::now() >= deadline {
            return Err("timeout during leaf peeling".into());
        }
        peeling_rounds += 1;

        let mut var_eq_count: HashMap<u32, usize> = HashMap::new();
        for eq in active.iter() {
            for v in eq.poly.vars() {
                *var_eq_count.entry(v).or_insert(0) += 1;
            }
        }
        let rem_vars = rem.vars();

        // Drop dead equations: a count-1 unit variable absent from `rem` forces cofactor 0.
        let mut dead_idx = None;
        for (ei, eq) in active.iter().enumerate() {
            for (v, c) in eq.poly.linear_pivots() {
                if var_eq_count.get(&v).copied() == Some(1)
                    && !rem_vars.contains(&v)
                    && is_unit(&c, arith_mod)
                {
                    dead_idx = Some(ei);
                    break;
                }
            }
            if dead_idx.is_some() {
                break;
            }
        }
        if let Some(di) = dead_idx {
            active.swap_remove(di);
            continue;
        }

        // Pick the best count-1 pivot occurring in `rem`.
        // Priority (lower tuple is better):
        //   tier 0: |c| == 1 (exact monic)
        //   tier 1: exact divisibility of all `v`-terms in `rem`
        //   tier 2: arith_mod > 0 and gcd(|c|, arith_mod) == 1 (modularly invertible)
        let mut best: Option<((u8, usize, std::cmp::Reverse<u32>), usize, u32, BigInt)> = None;
        for (ei, eq) in active.iter().enumerate() {
            for (v, c) in eq.poly.linear_pivots() {
                if var_eq_count.get(&v).copied() != Some(1) || !rem_vars.contains(&v) {
                    continue;
                }
                let tier = if c.abs() == BigInt::one() {
                    0u8
                } else if rem
                    .terms
                    .iter()
                    .all(|(m, a)| m.exp_of(v) == 0 || exact_div(a, &c).is_some())
                {
                    1u8
                } else if arith_mod.is_pos() && c.gcd(arith_mod) == BigInt::one() {
                    2u8
                } else {
                    continue;
                };
                let key = (tier, eq.poly.terms.len(), std::cmp::Reverse(v));
                if best.as_ref().is_none_or(|b| key < b.0) {
                    best = Some((key, ei, v, c));
                }
            }
        }

        let Some((_, ei, var, coeff)) = best else {
            break;
        };
        let eq = active.swap_remove(ei);
        reduce_rem_by_var(rem, k_acc, &eq, var, &coeff, arith_mod, deadline)?;
    }
    Ok(())
}

/// Solve a multi-limb polynomial identity or modular congruence request.
pub fn solve_limb(req: &LimbRequest) -> LimbResponse {
    let deadline = Instant::now() + Duration::from_millis(req.timeout_ms.max(1));
    let neg_mod = req.modulus.is_neg();
    let p = req.modulus.abs();

    // Parse and canonicalize target and hypotheses.
    let lhs_poly = match Poly::eval_expr(&req.lhs, Some(deadline), MAX_POLY_TERMS) {
        Ok(poly) => poly,
        Err(reason) => return LimbResponse::Unknown { reason },
    };
    let rhs_poly = match Poly::eval_expr(&req.rhs, Some(deadline), MAX_POLY_TERMS) {
        Ok(poly) => poly,
        Err(reason) => return LimbResponse::Unknown { reason },
    };
    let target = lhs_poly.sub(&rhs_poly);

    let mut exact_eqs = Vec::with_capacity(req.hyps.len());
    for hyp in &req.hyps {
        let hl = match Poly::eval_expr(&hyp.lhs, Some(deadline), MAX_POLY_TERMS) {
            Ok(poly) => poly,
            Err(reason) => return LimbResponse::Unknown { reason },
        };
        let hr = match Poly::eval_expr(&hyp.rhs, Some(deadline), MAX_POLY_TERMS) {
            Ok(poly) => poly,
            Err(reason) => return LimbResponse::Unknown { reason },
        };
        exact_eqs.push(hl.sub(&hr));
    }

    // Trivial modulus `p == 1`: every polynomial is `0 mod 1`.
    if p == BigInt::one() {
        let q = if neg_mod { target.neg() } else { target };
        return finalize_and_verify(req, q, vec![Poly::zero(); req.hyps.len()]);
    }

    let mut rem = target.clone();
    let mut k_acc: BTreeMap<usize, Poly> = BTreeMap::new();
    let mut used_mod_reduction = false;

    let zero = BigInt::zero();
    let is_solved = |r: &Poly, modulus: &BigInt| -> bool {
        if modulus.is_zero() { r.is_zero() } else { r.mod_balanced(modulus).is_zero() }
    };

    if !is_solved(&rem, &p) {
        // Step 1A-exact: Acyclic exact leaf-peeling over `Z` before touching `mod p`.
        // Keeps carry-chain cofactors as exact powers of 2 and keeps `quotient` minimal.
        let mut active: Vec<TrackedPoly> = Vec::new();
        for (idx, eq) in exact_eqs.iter().enumerate() {
            if eq.is_zero() {
                continue;
            }
            let neg_eq = eq.neg();
            if active.iter().any(|b| b.poly == *eq || b.poly == neg_eq) {
                continue;
            }
            active.push(TrackedPoly::from_hyp(idx, eq.clone()));
        }

        if let Err(reason) =
            run_leaf_peeling(&mut rem, &mut k_acc, &mut active, &zero, &p, deadline)
        {
            return LimbResponse::Unknown { reason };
        }

        // If `p > 0` and exact peeling did not already leave `rem` divisible by `p`,
        // switch to modular reduction mod `p` (handles modularly-invertible pivots like
        // `R * u = a * b + m * p` with target `u == R^{-1} * a * b (mod p)`).
        if p.is_pos() && !is_solved(&rem, &p) {
            used_mod_reduction = true;
            rem = rem.mod_balanced(&p);
            for k in k_acc.values_mut() {
                *k = k.mod_balanced(&p);
            }
            let mut mod_active: Vec<TrackedPoly> = Vec::new();
            for mut eq in active {
                eq.poly = eq.poly.mod_balanced(&p);
                if eq.poly.is_zero() {
                    continue;
                }
                let neg_poly = eq.poly.neg();
                if mod_active.iter().any(|b| b.poly == eq.poly || b.poly == neg_poly) {
                    continue;
                }
                mod_active.push(eq);
            }
            active = mod_active;

            if let Err(reason) =
                run_leaf_peeling(&mut rem, &mut k_acc, &mut active, &p, &p, deadline)
            {
                return LimbResponse::Unknown { reason };
            }
        }

        // Step 1B: Multi-pass oriented linear elimination + multivariate leading-monomial division.
        let p_eff = if used_mod_reduction { &p } else { &zero };
        if !is_solved(&rem, &p) && !active.is_empty() {
            if p.is_pos() && !used_mod_reduction {
                used_mod_reduction = true;
                rem = rem.mod_balanced(&p);
                for k in k_acc.values_mut() {
                    *k = k.mod_balanced(&p);
                }
                for eq in &mut active {
                    eq.poly = eq.poly.mod_balanced(&p);
                }
                active.retain(|b| !b.poly.is_zero());
            }
            let p_eff = if p.is_pos() { &p } else { p_eff };

            // Sort active equations preferring unit leading coeff, smaller degree, smaller terms.
            active.sort_by(|a, b| {
                let da = a.poly.leading_term().map(|(m, _)| m.total_degree()).unwrap_or(0);
                let db = b.poly.leading_term().map(|(m, _)| m.total_degree()).unwrap_or(0);
                let ua = a.poly.leading_term().is_some_and(|(_, c)| is_unit(c, p_eff));
                let ub = b.poly.leading_term().is_some_and(|(_, c)| is_unit(c, p_eff));
                ub.cmp(&ua)
                    .then_with(|| da.cmp(&db))
                    .then_with(|| a.poly.terms.len().cmp(&b.poly.terms.len()))
            });

            // Acyclic oriented pass over any remaining linear equations.
            let mut eliminated_vars: BTreeSet<u32> = BTreeSet::new();
            for _ in 0..MAX_REDUCE_PASSES {
                if rem.is_zero() {
                    break;
                }
                if Instant::now() >= deadline {
                    return LimbResponse::Unknown {
                        reason: "timeout during oriented reduction".into(),
                    };
                }
                let mut progress = false;

                let rem_vars = rem.vars();
                let mut best_lin: Option<((u8, std::cmp::Reverse<u32>, usize), usize, u32, BigInt)> =
                    None;
                for (ei, eq) in active.iter().enumerate() {
                    let eq_vars = eq.poly.vars();
                    if eq_vars.iter().any(|v| eliminated_vars.contains(v)) {
                        continue;
                    }
                    for (v, c) in eq.poly.linear_pivots() {
                        if !rem_vars.contains(&v) || !can_fully_reduce_var(&rem, v, &c, p_eff) {
                            continue;
                        }
                        let tier = if c.abs() == BigInt::one() {
                            0u8
                        } else if rem
                            .terms
                            .iter()
                            .all(|(m, a)| m.exp_of(v) == 0 || exact_div(a, &c).is_some())
                        {
                            1u8
                        } else {
                            2u8
                        };
                        let key = (tier, std::cmp::Reverse(v), eq.poly.terms.len());
                        if best_lin.as_ref().is_none_or(|b| key < b.0) {
                            best_lin = Some((key, ei, v, c));
                        }
                    }
                }
                if let Some((_, ei, v, c)) = best_lin {
                    let eq_clone = active[ei].clone();
                    match reduce_rem_by_var(&mut rem, &mut k_acc, &eq_clone, v, &c, p_eff, deadline)
                    {
                        Ok(changed) => {
                            if changed {
                                eliminated_vars.insert(v);
                                progress = true;
                            }
                        }
                        Err(reason) => return LimbResponse::Unknown { reason },
                    }
                }

                match reduce_rem_by_basis(&mut rem, &mut k_acc, &active, p_eff, deadline) {
                    Ok(changed) => progress |= changed,
                    Err(reason) => return LimbResponse::Unknown { reason },
                }

                if !progress {
                    break;
                }
            }

            // Step 1C: Inter-reduce active basis and retry.
            if !rem.is_zero() && !active.is_empty() {
                let max_inter_terms = MAX_SPOLY_TERMS * 4;
                for _ in 0..8 {
                    if Instant::now() >= deadline {
                        break;
                    }
                    let mut changed = false;
                    for idx in 0..active.len() {
                        let mut cur = active[idx].clone();
                        if let Ok(c) = reduce_tracked_by_basis(
                            &mut cur,
                            &active,
                            Some(idx),
                            p_eff,
                            max_inter_terms,
                            deadline,
                        ) && c
                        {
                            active[idx] = cur;
                            changed = true;
                        }
                    }
                    active.retain(|b| !b.poly.is_zero());
                    if let Ok(c) =
                        reduce_rem_by_basis(&mut rem, &mut k_acc, &active, p_eff, deadline)
                    {
                        if rem.is_zero() {
                            break;
                        }
                        changed |= c;
                    }
                    if !changed {
                        break;
                    }
                }
            }

            // Step 2A: Exact linear algebra fallback (`sum alpha_i * basis[i] == rem`).
            if !rem.is_zero() && !active.is_empty() {
                let _ = try_linear_algebra(&mut rem, &mut k_acc, &active, p_eff, deadline);
            }

            // Step 2B: Bounded S-polynomial completion for small nonlinear ideals.
            if !rem.is_zero() && !active.is_empty() {
                if let Err(reason) = try_bounded_spoly_completion(
                    &mut rem,
                    &mut k_acc,
                    &mut active,
                    p_eff,
                    deadline,
                ) {
                    return LimbResponse::Unknown { reason };
                }
                if !rem.is_zero() {
                    let _ = try_linear_algebra(&mut rem, &mut k_acc, &active, p_eff, deadline);
                }
            }
        }
    }

    if !is_solved(&rem, &p) {
        let shown = if p.is_pos() { rem.mod_balanced(&p) } else { rem };
        return LimbResponse::Unknown {
            reason: format!(
                "unable to eliminate remainder ({} nonzero term(s))",
                shown.terms.len()
            ),
        };
    }

    // Step 3: Build dense cofactor vector and compute exact quotient over `Z[x_0, ...]`.
    let mut cofactors = vec![Poly::zero(); req.hyps.len()];
    for (idx, k) in k_acc {
        if idx < cofactors.len() {
            cofactors[idx] = if used_mod_reduction && p.is_pos() { k.mod_balanced(&p) } else { k };
        }
    }

    let mut diff = target.clone();
    for (k, eq) in cofactors.iter().zip(exact_eqs.iter()) {
        if !k.is_zero() && !eq.is_zero() {
            let prod = match k.mul_checked(eq, MAX_POLY_TERMS) {
                Ok(pr) => pr,
                Err(reason) => return LimbResponse::Unknown { reason },
            };
            diff = diff.sub(&prod);
        }
    }

    let quotient = if p.is_zero() {
        if !diff.is_zero() {
            return LimbResponse::Unknown {
                reason: "exact ring remainder nonzero after witness reconstruction".into(),
            };
        }
        Poly::zero()
    } else {
        let Some(q) = diff.exact_div_const(&p) else {
            return LimbResponse::Unknown {
                reason: "remainder not exactly divisible by modulus".into(),
            };
        };
        if neg_mod { q.neg() } else { q }
    };

    finalize_and_verify(req, quotient, cofactors)
}

/// Emit `PolyExpr` witnesses and run Step 4 mandatory independent self-verification.
fn finalize_and_verify(req: &LimbRequest, quotient: Poly, cofactors: Vec<Poly>) -> LimbResponse {
    let q_expr = quotient.to_poly_expr();
    let k_exprs: Vec<PolyExpr> = cofactors.iter().map(Poly::to_poly_expr).collect();

    if !verify_witness(req, &q_expr, &k_exprs) {
        return LimbResponse::Unknown {
            reason: "internal error: emitted witness failed self-verification".into(),
        };
    }

    LimbResponse::Proved { quotient: q_expr, cofactors: k_exprs }
}

/// Independently verify `eval(lhs) - eval(rhs) == eval(q) * modulus + sum_i eval(k_i) * (eval(h_i.lhs) - eval(h_i.rhs))`.
pub fn verify_witness(req: &LimbRequest, quotient: &PolyExpr, cofactors: &[PolyExpr]) -> bool {
    if cofactors.len() != req.hyps.len() {
        return false;
    }
    let Ok(lhs) = Poly::eval_expr(&req.lhs, None, MAX_POLY_TERMS * 4) else {
        return false;
    };
    let Ok(rhs) = Poly::eval_expr(&req.rhs, None, MAX_POLY_TERMS * 4) else {
        return false;
    };
    let Ok(q) = Poly::eval_expr(quotient, None, MAX_POLY_TERMS * 4) else {
        return false;
    };

    let mut check = lhs.sub(&rhs).sub(&q.scale(&req.modulus));
    for (k_expr, hyp) in cofactors.iter().zip(req.hyps.iter()) {
        let Ok(k) = Poly::eval_expr(k_expr, None, MAX_POLY_TERMS * 4) else {
            return false;
        };
        if k.is_zero() {
            continue;
        }
        let Ok(hl) = Poly::eval_expr(&hyp.lhs, None, MAX_POLY_TERMS * 4) else {
            return false;
        };
        let Ok(hr) = Poly::eval_expr(&hyp.rhs, None, MAX_POLY_TERMS * 4) else {
            return false;
        };
        let eq = hl.sub(&hr);
        let Ok(prod) = k.mul_checked(&eq, MAX_POLY_TERMS * 4) else {
            return false;
        };
        check = check.sub(&prod);
    }
    check.is_zero()
}
