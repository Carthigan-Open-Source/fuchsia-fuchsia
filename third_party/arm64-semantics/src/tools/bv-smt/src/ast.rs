// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Hash-consed `QF_UFBVLIA` term arena (`TermDb`), sorts, and SMT-LIB2 printer.

use crate::bigint::BigInt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Interned term handle inside `TermDb`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug, Serialize, Deserialize)]
pub struct TermId(pub u32);

/// Signed Boolean literal `(term, polarity)`: `pos = true` asserts `term = true`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug, Serialize, Deserialize)]
pub struct Lit {
    pub term: TermId,
    pub pos: bool,
}

impl Lit {
    pub fn pos(term: TermId) -> Self {
        Self { term, pos: true }
    }
    pub fn neg(term: TermId) -> Self {
        Self { term, pos: false }
    }
    pub fn invert(self) -> Self {
        Self { term: self.term, pos: !self.pos }
    }
}

/// Supported SMT-LIB2 sorts in the `QF_UFBVLIA` subset.
#[derive(Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
pub enum Sort {
    Bool,
    Int,
    Bv(u32),
}

/// Hash-consed term kinds matching `ProofLib/BV/SmtOracle.lean`'s dialect.
#[derive(Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
pub enum TermKind {
    // Constants
    BoolConst(bool),
    IntConst(BigInt),
    BvConst { width: u32, val: BigInt },

    // Variables & Uninterpreted Functions
    Var { name: String, sort: Sort },
    UfApp { name: String, args: Vec<TermId>, sort: Sort },

    // Core / Boolean
    Not(TermId),
    And(Vec<TermId>),
    Or(Vec<TermId>),
    Implies(TermId, TermId),
    Xor(TermId, TermId),
    Eq(TermId, TermId),
    Ite { cond: TermId, then_br: TermId, else_br: TermId },

    // Integer Arithmetic
    IntAdd(Vec<TermId>),
    IntSub(TermId, TermId),
    IntNeg(TermId),
    IntMul(Vec<TermId>),
    IntDiv(TermId, TermId),
    IntMod(TermId, TermId),
    IntLt(TermId, TermId),
    IntLe(TermId, TermId),

    // BitVector Arithmetic
    BvAdd(TermId, TermId),
    BvSub(TermId, TermId),
    BvNeg(TermId),
    BvMul(TermId, TermId),
    BvUDiv(TermId, TermId),
    BvURem(TermId, TermId),
    BvSDiv(TermId, TermId),
    BvSRem(TermId, TermId),
    BvSMod(TermId, TermId),

    // BitVector Bitwise & Shifts
    BvAnd(TermId, TermId),
    BvOr(TermId, TermId),
    BvXor(TermId, TermId),
    BvNot(TermId),
    BvShl(TermId, TermId),
    BvLShr(TermId, TermId),
    BvAShr(TermId, TermId),

    // BitVector Structural
    BvConcat(TermId, TermId),
    BvExtract { hi: u32, lo: u32, x: TermId },
    BvZeroExt { k: u32, x: TermId },
    BvSignExt { k: u32, x: TermId },
    BvRotL { r: u32, x: TermId },
    BvRotR { r: u32, x: TermId },

    // BitVector Comparisons
    BvULt(TermId, TermId),
    BvULe(TermId, TermId),
    BvSLt(TermId, TermId),
    BvSLe(TermId, TermId),

    // BV <-> Int Bridges
    Bv2Nat(TermId),
    Int2Bv { width: u32, x: TermId },
}

/// Hash-consed term database.
#[derive(Clone, Debug)]
pub struct TermDb {
    terms: Vec<TermKind>,
    sorts: Vec<Sort>,
    intern: HashMap<TermKind, TermId>,
    pub true_id: TermId,
    pub false_id: TermId,
}

impl Default for TermDb {
    fn default() -> Self {
        Self::new()
    }
}

impl TermDb {
    pub fn new() -> Self {
        let mut db = Self {
            terms: Vec::new(),
            sorts: Vec::new(),
            intern: HashMap::new(),
            true_id: TermId(0),
            false_id: TermId(1),
        };
        db.true_id = db.mk_raw(TermKind::BoolConst(true), Sort::Bool);
        db.false_id = db.mk_raw(TermKind::BoolConst(false), Sort::Bool);
        db
    }

    pub fn len(&self) -> usize {
        self.terms.len()
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn kind(&self, id: TermId) -> &TermKind {
        &self.terms[id.0 as usize]
    }

    pub fn sort(&self, id: TermId) -> &Sort {
        &self.sorts[id.0 as usize]
    }

    pub fn bv_width(&self, id: TermId) -> Option<u32> {
        match self.sort(id) {
            Sort::Bv(w) => Some(*w),
            _ => None,
        }
    }

    pub fn all_ids(&self) -> impl Iterator<Item = TermId> {
        (0..self.terms.len() as u32).map(TermId)
    }

    fn mk_raw(&mut self, kind: TermKind, sort: Sort) -> TermId {
        if let Some(&id) = self.intern.get(&kind) {
            return id;
        }
        let id = TermId(self.terms.len() as u32);
        self.terms.push(kind.clone());
        self.sorts.push(sort);
        self.intern.insert(kind, id);
        id
    }

    pub fn mk(&mut self, kind: TermKind) -> TermId {
        let sort = self.infer_sort(&kind);
        self.mk_raw(kind, sort)
    }

    fn infer_sort(&self, kind: &TermKind) -> Sort {
        match kind {
            TermKind::BoolConst(_)
            | TermKind::Not(_)
            | TermKind::And(_)
            | TermKind::Or(_)
            | TermKind::Implies(_, _)
            | TermKind::Xor(_, _)
            | TermKind::Eq(_, _)
            | TermKind::IntLt(_, _)
            | TermKind::IntLe(_, _)
            | TermKind::BvULt(_, _)
            | TermKind::BvULe(_, _)
            | TermKind::BvSLt(_, _)
            | TermKind::BvSLe(_, _) => Sort::Bool,

            TermKind::IntConst(_)
            | TermKind::IntAdd(_)
            | TermKind::IntSub(_, _)
            | TermKind::IntNeg(_)
            | TermKind::IntMul(_)
            | TermKind::IntDiv(_, _)
            | TermKind::IntMod(_, _)
            | TermKind::Bv2Nat(_) => Sort::Int,

            TermKind::BvConst { width, .. } | TermKind::Int2Bv { width, .. } => Sort::Bv(*width),

            TermKind::Var { sort, .. } | TermKind::UfApp { sort, .. } => sort.clone(),

            TermKind::Ite { then_br, .. } => self.sort(*then_br).clone(),

            TermKind::BvAdd(a, _)
            | TermKind::BvSub(a, _)
            | TermKind::BvNeg(a)
            | TermKind::BvMul(a, _)
            | TermKind::BvUDiv(a, _)
            | TermKind::BvURem(a, _)
            | TermKind::BvSDiv(a, _)
            | TermKind::BvSRem(a, _)
            | TermKind::BvSMod(a, _)
            | TermKind::BvAnd(a, _)
            | TermKind::BvOr(a, _)
            | TermKind::BvXor(a, _)
            | TermKind::BvNot(a)
            | TermKind::BvShl(a, _)
            | TermKind::BvLShr(a, _)
            | TermKind::BvAShr(a, _)
            | TermKind::BvRotL { x: a, .. }
            | TermKind::BvRotR { x: a, .. } => self.sort(*a).clone(),

            TermKind::BvConcat(a, b) => {
                let wa = self.bv_width(*a).expect("bvconcat lhs must be bv");
                let wb = self.bv_width(*b).expect("bvconcat rhs must be bv");
                Sort::Bv(wa + wb)
            }
            TermKind::BvExtract { hi, lo, .. } => Sort::Bv(hi - lo + 1),
            TermKind::BvZeroExt { k, x } | TermKind::BvSignExt { k, x } => {
                let wx = self.bv_width(*x).expect("extend arg must be bv");
                Sort::Bv(wx + *k)
            }
        }
    }

    pub fn mk_var(&mut self, name: impl Into<String>, sort: Sort) -> TermId {
        self.mk(TermKind::Var { name: name.into(), sort })
    }

    pub fn mk_int(&mut self, v: BigInt) -> TermId {
        self.mk(TermKind::IntConst(v))
    }

    pub fn mk_bv(&mut self, width: u32, val: BigInt) -> TermId {
        let masked = val.mod_pow2(width);
        self.mk(TermKind::BvConst { width, val: masked })
    }

    pub fn mk_eq(&mut self, a: TermId, b: TermId) -> TermId {
        self.mk(TermKind::Eq(a, b))
    }

    pub fn mk_not(&mut self, a: TermId) -> TermId {
        self.mk(TermKind::Not(a))
    }

    pub fn mk_int_le(&mut self, a: TermId, b: TermId) -> TermId {
        self.mk(TermKind::IntLe(a, b))
    }

    pub fn mk_int_lt(&mut self, a: TermId, b: TermId) -> TermId {
        self.mk(TermKind::IntLt(a, b))
    }

    pub fn mk_bv2nat(&mut self, x: TermId) -> TermId {
        self.mk(TermKind::Bv2Nat(x))
    }

    /// Format a `TermId` as valid SMT-LIB2 syntax.
    pub fn fmt_smt(&self, id: TermId) -> String {
        match self.kind(id) {
            TermKind::BoolConst(b) => if *b { "true" } else { "false" }.to_string(),
            TermKind::IntConst(n) => {
                if n.is_neg() {
                    format!("(- {})", n.abs())
                } else {
                    n.to_string()
                }
            }
            TermKind::BvConst { width, val } => format!("(_ bv{} {})", val, width),
            TermKind::Var { name, .. } => name.clone(),
            TermKind::UfApp { name, args, .. } => {
                if args.is_empty() {
                    name.clone()
                } else {
                    let s: Vec<_> = args.iter().map(|&a| self.fmt_smt(a)).collect();
                    format!("({} {})", name, s.join(" "))
                }
            }
            TermKind::Not(a) => format!("(not {})", self.fmt_smt(*a)),
            TermKind::And(xs) => self.fmt_nary("and", xs),
            TermKind::Or(xs) => self.fmt_nary("or", xs),
            TermKind::Implies(a, b) => format!("(=> {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::Xor(a, b) => format!("(xor {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::Eq(a, b) => format!("(= {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::Ite { cond, then_br, else_br } => format!(
                "(ite {} {} {})",
                self.fmt_smt(*cond),
                self.fmt_smt(*then_br),
                self.fmt_smt(*else_br)
            ),
            TermKind::IntAdd(xs) => self.fmt_nary("+", xs),
            TermKind::IntSub(a, b) => format!("(- {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::IntNeg(a) => format!("(- {})", self.fmt_smt(*a)),
            TermKind::IntMul(xs) => self.fmt_nary("*", xs),
            TermKind::IntDiv(a, b) => format!("(div {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::IntMod(a, b) => format!("(mod {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::IntLt(a, b) => format!("(< {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::IntLe(a, b) => format!("(<= {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvAdd(a, b) => format!("(bvadd {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvSub(a, b) => format!("(bvsub {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvNeg(a) => format!("(bvneg {})", self.fmt_smt(*a)),
            TermKind::BvMul(a, b) => format!("(bvmul {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvUDiv(a, b) => format!("(bvudiv {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvURem(a, b) => format!("(bvurem {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvSDiv(a, b) => format!("(bvsdiv {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvSRem(a, b) => format!("(bvsrem {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvSMod(a, b) => format!("(bvsmod {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvAnd(a, b) => format!("(bvand {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvOr(a, b) => format!("(bvor {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvXor(a, b) => format!("(bvxor {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvNot(a) => format!("(bvnot {})", self.fmt_smt(*a)),
            TermKind::BvShl(a, b) => format!("(bvshl {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvLShr(a, b) => format!("(bvlshr {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvAShr(a, b) => format!("(bvashr {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvConcat(a, b) => format!("(concat {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvExtract { hi, lo, x } => {
                format!("((_ extract {} {}) {})", hi, lo, self.fmt_smt(*x))
            }
            TermKind::BvZeroExt { k, x } => format!("((_ zero_extend {}) {})", k, self.fmt_smt(*x)),
            TermKind::BvSignExt { k, x } => format!("((_ sign_extend {}) {})", k, self.fmt_smt(*x)),
            TermKind::BvRotL { r, x } => format!("((_ rotate_left {}) {})", r, self.fmt_smt(*x)),
            TermKind::BvRotR { r, x } => format!("((_ rotate_right {}) {})", r, self.fmt_smt(*x)),
            TermKind::BvULt(a, b) => format!("(bvult {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvULe(a, b) => format!("(bvule {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvSLt(a, b) => format!("(bvslt {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::BvSLe(a, b) => format!("(bvsle {} {})", self.fmt_smt(*a), self.fmt_smt(*b)),
            TermKind::Bv2Nat(a) => format!("(bv2nat {})", self.fmt_smt(*a)),
            TermKind::Int2Bv { width, x } => format!("((_ int2bv {}) {})", width, self.fmt_smt(*x)),
        }
    }

    fn fmt_nary(&self, op: &str, xs: &[TermId]) -> String {
        let s: Vec<_> = xs.iter().map(|&a| self.fmt_smt(a)).collect();
        format!("({} {})", op, s.join(" "))
    }

    pub fn children(&self, id: TermId) -> Vec<TermId> {
        match self.kind(id) {
            TermKind::BoolConst(_)
            | TermKind::IntConst(_)
            | TermKind::BvConst { .. }
            | TermKind::Var { .. } => vec![],
            TermKind::UfApp { args, .. }
            | TermKind::And(args)
            | TermKind::Or(args)
            | TermKind::IntAdd(args)
            | TermKind::IntMul(args) => args.clone(),
            TermKind::Not(a)
            | TermKind::IntNeg(a)
            | TermKind::BvNeg(a)
            | TermKind::BvNot(a)
            | TermKind::BvExtract { x: a, .. }
            | TermKind::BvZeroExt { x: a, .. }
            | TermKind::BvSignExt { x: a, .. }
            | TermKind::BvRotL { x: a, .. }
            | TermKind::BvRotR { x: a, .. }
            | TermKind::Bv2Nat(a)
            | TermKind::Int2Bv { x: a, .. } => vec![*a],
            TermKind::Implies(a, b)
            | TermKind::Xor(a, b)
            | TermKind::Eq(a, b)
            | TermKind::IntSub(a, b)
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
            | TermKind::BvSLe(a, b) => vec![*a, *b],
            TermKind::Ite { cond, then_br, else_br } => vec![*cond, *then_br, *else_br],
        }
    }

    pub fn dump_terms(&self) -> Vec<(TermId, Sort, TermKind)> {
        self.terms
            .iter()
            .enumerate()
            .map(|(i, k)| (TermId(i as u32), self.sorts[i].clone(), k.clone()))
            .collect()
    }
}
