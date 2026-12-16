// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Localized fixed-width `QF_BV` Tseitin bit-blaster and CaDiCaL SAT leaf runner.
//!
//! Feeds DIMACS directly to CaDiCaL over `stdin` (zero temporary files), performs
//! deletion-based UNSAT core shrinking on small leaves, and decodes bitvector SAT models.

use crate::ast::{Lit, Sort, TermDb, TermId, TermKind};
use crate::bigint::BigInt;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Minimum remaining wall-clock budget required to run deletion-based UNSAT core shrinking.
const SHRINK_MIN_REMAINING: Duration = Duration::from_millis(150);

/// Result of checking a localized fixed-width `QF_BV` leaf via bit-blasting + CaDiCaL.
#[derive(Clone, Debug)]
pub enum BitblastResult {
    Sat(HashMap<TermId, BigInt>),
    Unsat(Vec<Lit>),
    Timeout,
    Unknown,
}

/// Locate the `cadical` binary (`override_path`, `$CADICAL`, `PATH`, or `~/.elan/toolchains/*/bin/cadical`).
pub fn find_cadical(override_path: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = override_path {
        if !p.is_empty() {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                return Some(pb);
            }
        }
    }
    if let Ok(env_p) = std::env::var("CADICAL") {
        if !env_p.is_empty() {
            let pb = PathBuf::from(env_p);
            if pb.is_file() {
                return Some(pb);
            }
        }
    }
    if let Some(path_os) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_os) {
            let cand = dir.join("cadical");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let toolchains = PathBuf::from(home).join(".elan").join("toolchains");
        if let Ok(entries) = std::fs::read_dir(toolchains) {
            let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            dirs.sort();
            dirs.reverse();
            for tc in dirs {
                let cand = tc.join("bin").join("cadical");
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// True iff `lit.term` is a pure fixed-width `QF_BV`/`Bool` formula with all BV widths `<= 128`
/// (no `Int`, `Bv2Nat`, `Int2Bv`, `UfApp`, or unsupported BV division/remainder ops).
pub fn is_bitblastable_lit(db: &TermDb, lit: Lit) -> bool {
    if *db.sort(lit.term) != Sort::Bool {
        return false;
    }
    let mut visited = HashSet::new();
    is_bitblastable_term(db, lit.term, &mut visited)
}

fn is_bitblastable_term(db: &TermDb, id: TermId, visited: &mut HashSet<TermId>) -> bool {
    if !visited.insert(id) {
        return true;
    }
    match db.sort(id) {
        Sort::Bool => {}
        Sort::Bv(w) if *w <= 128 => {}
        Sort::Bv(_) | Sort::Int => return false,
    }
    match db.kind(id) {
        TermKind::BoolConst(_) | TermKind::BvConst { .. } | TermKind::Var { .. } => true,
        TermKind::IntConst(_)
        | TermKind::UfApp { .. }
        | TermKind::IntAdd(_)
        | TermKind::IntSub(_, _)
        | TermKind::IntNeg(_)
        | TermKind::IntMul(_)
        | TermKind::IntDiv(_, _)
        | TermKind::IntMod(_, _)
        | TermKind::IntLt(_, _)
        | TermKind::IntLe(_, _)
        | TermKind::BvUDiv(_, _)
        | TermKind::BvURem(_, _)
        | TermKind::BvSDiv(_, _)
        | TermKind::BvSRem(_, _)
        | TermKind::BvSMod(_, _)
        | TermKind::Bv2Nat(_)
        | TermKind::Int2Bv { .. } => false,
        TermKind::Not(a)
        | TermKind::BvNeg(a)
        | TermKind::BvNot(a)
        | TermKind::BvExtract { x: a, .. }
        | TermKind::BvZeroExt { x: a, .. }
        | TermKind::BvSignExt { x: a, .. }
        | TermKind::BvRotL { x: a, .. }
        | TermKind::BvRotR { x: a, .. } => is_bitblastable_term(db, *a, visited),
        TermKind::And(xs) | TermKind::Or(xs) => {
            xs.iter().all(|&x| is_bitblastable_term(db, x, visited))
        }
        TermKind::Implies(a, b)
        | TermKind::Xor(a, b)
        | TermKind::Eq(a, b)
        | TermKind::BvAdd(a, b)
        | TermKind::BvSub(a, b)
        | TermKind::BvMul(a, b)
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
            is_bitblastable_term(db, *a, visited) && is_bitblastable_term(db, *b, visited)
        }
        TermKind::Ite { cond, then_br, else_br } => {
            is_bitblastable_term(db, *cond, visited)
                && is_bitblastable_term(db, *then_br, visited)
                && is_bitblastable_term(db, *else_br, visited)
        }
    }
}

// ============================================================================
// Tseitin CNF Bit-Blaster
// ============================================================================

const CNF_TRUE: i32 = 1;
const CNF_FALSE: i32 = -1;

struct Bitblaster<'a> {
    db: &'a TermDb,
    next_var: i32,
    clauses: Vec<Vec<i32>>,
    bool_cache: HashMap<TermId, i32>,
    bv_cache: HashMap<TermId, Vec<i32>>,
    bv_vars: Vec<(TermId, Vec<i32>)>,
}

impl<'a> Bitblaster<'a> {
    fn new(db: &'a TermDb) -> Self {
        Self {
            db,
            next_var: 2, // var 1 is reserved for constant `CNF_TRUE`
            clauses: vec![vec![CNF_TRUE]],
            bool_cache: HashMap::new(),
            bv_cache: HashMap::new(),
            bv_vars: Vec::new(),
        }
    }

    fn num_vars(&self) -> i32 {
        self.next_var - 1
    }

    fn fresh_var(&mut self) -> i32 {
        let v = self.next_var;
        self.next_var += 1;
        v
    }

    fn add_clause(&mut self, lits: &[i32]) {
        let mut out = Vec::with_capacity(lits.len());
        for &l in lits {
            if l == CNF_TRUE {
                return;
            }
            if l != CNF_FALSE {
                out.push(l);
            }
        }
        self.clauses.push(out);
    }

    fn mk_and(&mut self, a: i32, b: i32) -> i32 {
        if a == CNF_FALSE || b == CNF_FALSE {
            return CNF_FALSE;
        }
        if a == CNF_TRUE {
            return b;
        }
        if b == CNF_TRUE {
            return a;
        }
        if a == b {
            return a;
        }
        if a == -b {
            return CNF_FALSE;
        }
        let z = self.fresh_var();
        self.add_clause(&[-z, a]);
        self.add_clause(&[-z, b]);
        self.add_clause(&[z, -a, -b]);
        z
    }

    fn mk_or(&mut self, a: i32, b: i32) -> i32 {
        if a == CNF_TRUE || b == CNF_TRUE {
            return CNF_TRUE;
        }
        if a == CNF_FALSE {
            return b;
        }
        if b == CNF_FALSE {
            return a;
        }
        if a == b {
            return a;
        }
        if a == -b {
            return CNF_TRUE;
        }
        let z = self.fresh_var();
        self.add_clause(&[z, -a]);
        self.add_clause(&[z, -b]);
        self.add_clause(&[-z, a, b]);
        z
    }

    fn mk_xor(&mut self, a: i32, b: i32) -> i32 {
        if a == CNF_FALSE {
            return b;
        }
        if a == CNF_TRUE {
            return -b;
        }
        if b == CNF_FALSE {
            return a;
        }
        if b == CNF_TRUE {
            return -a;
        }
        if a == b {
            return CNF_FALSE;
        }
        if a == -b {
            return CNF_TRUE;
        }
        let z = self.fresh_var();
        self.add_clause(&[-z, -a, -b]);
        self.add_clause(&[-z, a, b]);
        self.add_clause(&[z, -a, b]);
        self.add_clause(&[z, a, -b]);
        z
    }

    fn mk_iff(&mut self, a: i32, b: i32) -> i32 {
        self.mk_xor(a, -b)
    }

    fn mk_ite(&mut self, c: i32, t: i32, e: i32) -> i32 {
        if c == CNF_TRUE {
            return t;
        }
        if c == CNF_FALSE {
            return e;
        }
        if t == e {
            return t;
        }
        if t == CNF_TRUE && e == CNF_FALSE {
            return c;
        }
        if t == CNF_FALSE && e == CNF_TRUE {
            return -c;
        }
        if t == CNF_TRUE {
            return self.mk_or(c, e);
        }
        if t == CNF_FALSE {
            return self.mk_and(-c, e);
        }
        if e == CNF_TRUE {
            return self.mk_or(-c, t);
        }
        if e == CNF_FALSE {
            return self.mk_and(c, t);
        }
        let z = self.fresh_var();
        self.add_clause(&[-c, -t, z]);
        self.add_clause(&[-c, t, -z]);
        self.add_clause(&[c, -e, z]);
        self.add_clause(&[c, e, -z]);
        self.add_clause(&[-t, -e, z]);
        self.add_clause(&[t, e, -z]);
        z
    }

    fn mk_and_many(&mut self, xs: &[i32]) -> i32 {
        let mut filtered = Vec::with_capacity(xs.len());
        for &x in xs {
            if x == CNF_FALSE {
                return CNF_FALSE;
            }
            if x != CNF_TRUE {
                filtered.push(x);
            }
        }
        if filtered.is_empty() {
            return CNF_TRUE;
        }
        if filtered.len() == 1 {
            return filtered[0];
        }
        let z = self.fresh_var();
        let mut big = Vec::with_capacity(filtered.len() + 1);
        big.push(z);
        for &x in &filtered {
            self.add_clause(&[-z, x]);
            big.push(-x);
        }
        self.add_clause(&big);
        z
    }

    fn mk_or_many(&mut self, xs: &[i32]) -> i32 {
        let mut filtered = Vec::with_capacity(xs.len());
        for &x in xs {
            if x == CNF_TRUE {
                return CNF_TRUE;
            }
            if x != CNF_FALSE {
                filtered.push(x);
            }
        }
        if filtered.is_empty() {
            return CNF_FALSE;
        }
        if filtered.len() == 1 {
            return filtered[0];
        }
        let z = self.fresh_var();
        let mut big = Vec::with_capacity(filtered.len() + 1);
        big.push(-z);
        for &x in &filtered {
            self.add_clause(&[z, -x]);
            big.push(x);
        }
        self.add_clause(&big);
        z
    }

    fn full_adder(&mut self, a: i32, b: i32, cin: i32) -> (i32, i32) {
        let p = self.mk_xor(a, b);
        let sum = self.mk_xor(p, cin);
        let ab = self.mk_and(a, b);
        let cp = self.mk_and(cin, p);
        let cout = self.mk_or(ab, cp);
        (sum, cout)
    }

    fn bv_add_carry(&mut self, a: &[i32], b: &[i32], mut carry: i32) -> (Vec<i32>, i32) {
        let w = a.len();
        let mut sum = Vec::with_capacity(w);
        for i in 0..w {
            let (s, c) = self.full_adder(a[i], b[i], carry);
            sum.push(s);
            carry = c;
        }
        (sum, carry)
    }

    fn bv_ult(&mut self, a: &[i32], b: &[i32]) -> i32 {
        if a.is_empty() {
            return CNF_FALSE;
        }
        let nb: Vec<i32> = b.iter().map(|&x| -x).collect();
        let (_, cout) = self.bv_add_carry(a, &nb, CNF_TRUE);
        -cout
    }

    fn bv_ule(&mut self, a: &[i32], b: &[i32]) -> i32 {
        -self.bv_ult(b, a)
    }

    fn bv_mul(&mut self, a: &[i32], b: &[i32]) -> Vec<i32> {
        let w = a.len();
        let (lhs, rhs) = {
            let a_active = a.iter().filter(|&&x| x != CNF_FALSE).count();
            let b_active = b.iter().filter(|&&x| x != CNF_FALSE).count();
            if a_active < b_active { (b, a) } else { (a, b) }
        };
        let mut acc = vec![CNF_FALSE; w];
        for (i, &bi) in rhs.iter().enumerate() {
            if bi == CNF_FALSE {
                continue;
            }
            let mut pp = vec![CNF_FALSE; w];
            for j in i..w {
                pp[j] = self.mk_and(lhs[j - i], bi);
            }
            acc = self.bv_add_carry(&acc, &pp, CNF_FALSE).0;
        }
        acc
    }

    fn try_const_shift(bits: &[i32]) -> Option<u128> {
        let mut acc = 0u128;
        for (i, &b) in bits.iter().enumerate() {
            if b == CNF_TRUE {
                if i >= 128 {
                    return Some(u128::MAX);
                }
                acc |= 1u128 << i;
            } else if b != CNF_FALSE {
                return None;
            }
        }
        Some(acc)
    }

    fn bv_shift(&mut self, a: &[i32], b: &[i32], is_left: bool, is_arith: bool) -> Vec<i32> {
        let w = a.len();
        if w == 0 {
            return Vec::new();
        }
        let fill = if is_arith { a[w - 1] } else { CNF_FALSE };

        // Fast constant-shift path (zero gates).
        if let Some(k_u128) = Self::try_const_shift(b) {
            if k_u128 >= w as u128 {
                return vec![fill; w];
            }
            let k = k_u128 as usize;
            return if is_left {
                (0..w).map(|i| if i >= k { a[i - k] } else { CNF_FALSE }).collect()
            } else {
                (0..w).map(|i| if i + k < w { a[i + k] } else { fill }).collect()
            };
        }

        // Exact barrel shifter for variable shift amount `b`.
        let mut k_bits = 0usize;
        while (1usize << k_bits) < w {
            k_bits += 1;
        }
        let mut cur = a.to_vec();
        for s in 0..k_bits {
            let shift = 1usize << s;
            let ctrl = b[s];
            let mut next = Vec::with_capacity(w);
            for i in 0..w {
                let shifted = if is_left {
                    if i >= shift { cur[i - shift] } else { CNF_FALSE }
                } else if i + shift < w {
                    cur[i + shift]
                } else {
                    fill
                };
                next.push(self.mk_ite(ctrl, shifted, cur[i]));
            }
            cur = next;
        }
        if k_bits < w {
            let overflow = self.mk_or_many(&b[k_bits..w]);
            if overflow != CNF_FALSE {
                for bit in &mut cur {
                    *bit = self.mk_ite(overflow, fill, *bit);
                }
            }
        }
        cur
    }

    fn blast_bv(&mut self, id: TermId) -> Vec<i32> {
        if let Some(cached) = self.bv_cache.get(&id) {
            return cached.clone();
        }
        let bits = match self.db.kind(id) {
            TermKind::BvConst { width, val } => (0..*width)
                .map(|i| if val.test_bit(i) { CNF_TRUE } else { CNF_FALSE })
                .collect(),
            TermKind::Var { sort: Sort::Bv(w), .. } => {
                let vars: Vec<i32> = (0..*w).map(|_| self.fresh_var()).collect();
                self.bv_vars.push((id, vars.clone()));
                vars
            }
            TermKind::BvNot(a) => self.blast_bv(*a).into_iter().map(|x| -x).collect(),
            TermKind::BvAnd(a, b) => {
                let ba = self.blast_bv(*a);
                let bb = self.blast_bv(*b);
                ba.iter().zip(bb.iter()).map(|(&x, &y)| self.mk_and(x, y)).collect()
            }
            TermKind::BvOr(a, b) => {
                let ba = self.blast_bv(*a);
                let bb = self.blast_bv(*b);
                ba.iter().zip(bb.iter()).map(|(&x, &y)| self.mk_or(x, y)).collect()
            }
            TermKind::BvXor(a, b) => {
                let ba = self.blast_bv(*a);
                let bb = self.blast_bv(*b);
                ba.iter().zip(bb.iter()).map(|(&x, &y)| self.mk_xor(x, y)).collect()
            }
            TermKind::BvAdd(a, b) => {
                let ba = self.blast_bv(*a);
                let bb = self.blast_bv(*b);
                self.bv_add_carry(&ba, &bb, CNF_FALSE).0
            }
            TermKind::BvSub(a, b) => {
                let ba = self.blast_bv(*a);
                let nb: Vec<i32> = self.blast_bv(*b).into_iter().map(|x| -x).collect();
                self.bv_add_carry(&ba, &nb, CNF_TRUE).0
            }
            TermKind::BvNeg(a) => {
                let na: Vec<i32> = self.blast_bv(*a).into_iter().map(|x| -x).collect();
                let zeros = vec![CNF_FALSE; na.len()];
                self.bv_add_carry(&zeros, &na, CNF_TRUE).0
            }
            TermKind::BvMul(a, b) => {
                let ba = self.blast_bv(*a);
                let bb = self.blast_bv(*b);
                self.bv_mul(&ba, &bb)
            }
            TermKind::BvShl(a, b) => {
                let ba = self.blast_bv(*a);
                let bb = self.blast_bv(*b);
                self.bv_shift(&ba, &bb, true, false)
            }
            TermKind::BvLShr(a, b) => {
                let ba = self.blast_bv(*a);
                let bb = self.blast_bv(*b);
                self.bv_shift(&ba, &bb, false, false)
            }
            TermKind::BvAShr(a, b) => {
                let ba = self.blast_bv(*a);
                let bb = self.blast_bv(*b);
                self.bv_shift(&ba, &bb, false, true)
            }
            TermKind::BvExtract { hi, lo, x } => {
                let bx = self.blast_bv(*x);
                bx[*lo as usize..=*hi as usize].to_vec()
            }
            TermKind::BvConcat(a, b) => {
                let ba = self.blast_bv(*a);
                let mut res = self.blast_bv(*b);
                res.extend_from_slice(&ba);
                res
            }
            TermKind::BvZeroExt { k, x } => {
                let mut res = self.blast_bv(*x);
                res.resize(res.len() + *k as usize, CNF_FALSE);
                res
            }
            TermKind::BvSignExt { k, x } => {
                let mut res = self.blast_bv(*x);
                let sign = res.last().copied().unwrap_or(CNF_FALSE);
                res.resize(res.len() + *k as usize, sign);
                res
            }
            TermKind::BvRotL { r, x } => {
                let bx = self.blast_bv(*x);
                let w = bx.len();
                if w == 0 {
                    Vec::new()
                } else {
                    let s = (*r as usize) % w;
                    (0..w).map(|i| bx[(i + w - s) % w]).collect()
                }
            }
            TermKind::BvRotR { r, x } => {
                let bx = self.blast_bv(*x);
                let w = bx.len();
                if w == 0 {
                    Vec::new()
                } else {
                    let s = (*r as usize) % w;
                    (0..w).map(|i| bx[(i + s) % w]).collect()
                }
            }
            TermKind::Ite { cond, then_br, else_br } => {
                let c = self.blast_bool(*cond);
                let bt = self.blast_bv(*then_br);
                let be = self.blast_bv(*else_br);
                bt.iter().zip(be.iter()).map(|(&t, &e)| self.mk_ite(c, t, e)).collect()
            }
            other => panic!("unexpected BV term in bitblaster: {:?}", other),
        };
        self.bv_cache.insert(id, bits.clone());
        bits
    }

    fn blast_bool(&mut self, id: TermId) -> i32 {
        if let Some(&cached) = self.bool_cache.get(&id) {
            return cached;
        }
        let lit = match self.db.kind(id) {
            TermKind::BoolConst(b) => {
                if *b {
                    CNF_TRUE
                } else {
                    CNF_FALSE
                }
            }
            TermKind::Var { sort: Sort::Bool, .. } => self.fresh_var(),
            TermKind::Not(a) => -self.blast_bool(*a),
            TermKind::And(xs) => {
                let ls: Vec<i32> = xs.iter().map(|&x| self.blast_bool(x)).collect();
                self.mk_and_many(&ls)
            }
            TermKind::Or(xs) => {
                let ls: Vec<i32> = xs.iter().map(|&x| self.blast_bool(x)).collect();
                self.mk_or_many(&ls)
            }
            TermKind::Implies(a, b) => {
                let la = self.blast_bool(*a);
                let lb = self.blast_bool(*b);
                self.mk_or(-la, lb)
            }
            TermKind::Xor(a, b) => {
                let la = self.blast_bool(*a);
                let lb = self.blast_bool(*b);
                self.mk_xor(la, lb)
            }
            TermKind::Eq(a, b) => match self.db.sort(*a) {
                Sort::Bool => {
                    let la = self.blast_bool(*a);
                    let lb = self.blast_bool(*b);
                    self.mk_iff(la, lb)
                }
                Sort::Bv(_) => {
                    let ba = self.blast_bv(*a);
                    let bb = self.blast_bv(*b);
                    let eq_bits: Vec<i32> =
                        ba.iter().zip(bb.iter()).map(|(&x, &y)| self.mk_iff(x, y)).collect();
                    self.mk_and_many(&eq_bits)
                }
                Sort::Int => panic!("unexpected Int equality in bitblaster"),
            },
            TermKind::Ite { cond, then_br, else_br } => {
                let c = self.blast_bool(*cond);
                let t = self.blast_bool(*then_br);
                let e = self.blast_bool(*else_br);
                self.mk_ite(c, t, e)
            }
            TermKind::BvULt(a, b) => {
                let ba = self.blast_bv(*a);
                let bb = self.blast_bv(*b);
                self.bv_ult(&ba, &bb)
            }
            TermKind::BvULe(a, b) => {
                let ba = self.blast_bv(*a);
                let bb = self.blast_bv(*b);
                self.bv_ule(&ba, &bb)
            }
            TermKind::BvSLt(a, b) => {
                let mut ba = self.blast_bv(*a);
                let mut bb = self.blast_bv(*b);
                if let (Some(la), Some(lb)) = (ba.last_mut(), bb.last_mut()) {
                    *la = -*la;
                    *lb = -*lb;
                }
                self.bv_ult(&ba, &bb)
            }
            TermKind::BvSLe(a, b) => {
                let mut ba = self.blast_bv(*a);
                let mut bb = self.blast_bv(*b);
                if let (Some(la), Some(lb)) = (ba.last_mut(), bb.last_mut()) {
                    *la = -*la;
                    *lb = -*lb;
                }
                self.bv_ule(&ba, &bb)
            }
            other => panic!("unexpected Bool term in bitblaster: {:?}", other),
        };
        self.bool_cache.insert(id, lit);
        lit
    }

    fn format_base_body(&self) -> String {
        let mut s = String::with_capacity(self.clauses.len() * 14);
        for cl in &self.clauses {
            for &l in cl {
                let _ = write!(s, "{} ", l);
            }
            s.push_str("0\n");
        }
        s
    }
}

enum CadicalOut {
    Sat(Vec<bool>),
    Unsat,
    Timeout,
    Unknown,
}

#[inline]
fn deadline_exceeded(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

#[inline]
fn has_shrink_budget(deadline: Option<Instant>) -> bool {
    match deadline {
        None => true,
        Some(d) => d.saturating_duration_since(Instant::now()) > SHRINK_MIN_REMAINING,
    }
}

fn run_cadical_stdin(
    cadical_bin: &Path,
    num_vars: i32,
    base_clauses: usize,
    base_body: &str,
    unit_lits: &[i32],
    deadline: Option<Instant>,
) -> CadicalOut {
    if deadline_exceeded(deadline) {
        return CadicalOut::Timeout;
    }

    let total_clauses = base_clauses + unit_lits.len();
    let mut dimacs = String::with_capacity(base_body.len() + unit_lits.len() * 10 + 32);
    let _ = writeln!(dimacs, "p cnf {} {}", num_vars, total_clauses);
    dimacs.push_str(base_body);
    for &l in unit_lits {
        let _ = writeln!(dimacs, "{} 0", l);
    }

    let mut child = match Command::new(cadical_bin)
        .arg("-q")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return CadicalOut::Unknown,
    };

    // Feed `stdin` and drain `stdout` on dedicated threads so pipe buffers can never deadlock
    // while the main thread enforces `deadline` via `try_wait()`.
    let stdin_thread = child.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || stdin.write_all(dimacs.as_bytes()).is_ok())
    });
    let stdout_thread = child.stdout.take().map(|mut stdout| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            buf
        })
    });

    let cleanup_threads = |stdin_h: Option<std::thread::JoinHandle<bool>>,
                           stdout_h: Option<std::thread::JoinHandle<Vec<u8>>>| {
        if let Some(h) = stdin_h {
            let _ = h.join();
        }
        if let Some(h) = stdout_h {
            let _ = h.join();
        }
    };

    let status = if let Some(d) = deadline {
        let mut poll_ms = 1u64;
        loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    let now = Instant::now();
                    if now >= d {
                        let _ = child.kill();
                        let _ = child.wait();
                        cleanup_threads(stdin_thread, stdout_thread);
                        return CadicalOut::Timeout;
                    }
                    let rem = d.saturating_duration_since(now);
                    std::thread::sleep(rem.min(Duration::from_millis(poll_ms)));
                    poll_ms = (poll_ms * 2).min(10);
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    cleanup_threads(stdin_thread, stdout_thread);
                    return CadicalOut::Unknown;
                }
            }
        }
    } else {
        match child.wait() {
            Ok(st) => st,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                cleanup_threads(stdin_thread, stdout_thread);
                return CadicalOut::Unknown;
            }
        }
    };

    let stdin_ok = stdin_thread.map(|h| h.join().unwrap_or(false)).unwrap_or(true);
    let stdout_bytes = stdout_thread.map(|h| h.join().unwrap_or_default()).unwrap_or_default();
    if !stdin_ok {
        return CadicalOut::Unknown;
    }

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let mut is_sat = false;
    let mut is_unsat = false;
    let mut assignment = vec![false; (num_vars as usize) + 1];

    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("s ") {
            let tok = rest.trim();
            if tok == "SATISFIABLE" {
                is_sat = true;
            } else if tok == "UNSATISFIABLE" {
                is_unsat = true;
            }
        } else if let Some(rest) = line.strip_prefix("v ") {
            for tok in rest.split_whitespace() {
                if let Ok(lit) = tok.parse::<i32>() {
                    if lit == 0 {
                        break;
                    }
                    let var = lit.unsigned_abs() as usize;
                    if var < assignment.len() {
                        assignment[var] = lit > 0;
                    }
                }
            }
        }
    }

    if is_unsat || status.code() == Some(20) {
        CadicalOut::Unsat
    } else if is_sat || status.code() == Some(10) {
        CadicalOut::Sat(assignment)
    } else {
        CadicalOut::Unknown
    }
}

/// Bit-blast all fixed-width `QF_BV` literals on `trail` and check satisfiability via CaDiCaL.
pub fn check_qf_bv_leaf(
    db: &TermDb,
    trail: &[Lit],
    cadical_path: Option<&str>,
    deadline: Option<Instant>,
) -> BitblastResult {
    if deadline_exceeded(deadline) {
        return BitblastResult::Timeout;
    }

    let mut bv_lits: Vec<Lit> = Vec::new();
    let mut seen: HashSet<Lit> = HashSet::new();
    for &lit in trail {
        if is_bitblastable_lit(db, lit) && seen.insert(lit) {
            bv_lits.push(lit);
        }
    }
    if bv_lits.is_empty() {
        return BitblastResult::Unknown;
    }

    let mut bb = Bitblaster::new(db);
    let mut root_lits: Vec<i32> = Vec::with_capacity(bv_lits.len());
    for &lit in &bv_lits {
        if deadline_exceeded(deadline) {
            return BitblastResult::Timeout;
        }
        let base = bb.blast_bool(lit.term);
        let signed = if lit.pos { base } else { -base };
        // Immediate syntactic contradiction (`Lit` evaluates to constant `false`).
        if signed == CNF_FALSE {
            return BitblastResult::Unsat(vec![lit.invert()]);
        }
        root_lits.push(signed);
    }

    if deadline_exceeded(deadline) {
        return BitblastResult::Timeout;
    }

    let Some(cadical_bin) = find_cadical(cadical_path) else {
        return BitblastResult::Unknown;
    };

    let num_vars = bb.num_vars();
    let base_clauses = bb.clauses.len();
    let base_body = bb.format_base_body();

    match run_cadical_stdin(&cadical_bin, num_vars, base_clauses, &base_body, &root_lits, deadline)
    {
        CadicalOut::Sat(assignment) => {
            let mut model = HashMap::with_capacity(bb.bv_vars.len());
            for (term_id, bits) in &bb.bv_vars {
                let mut val = BigInt::zero();
                for (i, &lit) in bits.iter().enumerate() {
                    let is_true = if lit > 0 {
                        *assignment.get(lit as usize).unwrap_or(&false)
                    } else {
                        !*assignment.get((-lit) as usize).unwrap_or(&false)
                    };
                    if is_true {
                        val.set_bit(i as u32);
                    }
                }
                model.insert(*term_id, val);
            }
            BitblastResult::Sat(model)
        }
        CadicalOut::Unsat => {
            // Deletion-based UNSAT core shrinking for small leaves (skipped near deadline).
            let core: Vec<Lit> =
                if bv_lits.len() <= 24 && bv_lits.len() > 1 && has_shrink_budget(deadline) {
                    let mut active = vec![true; bv_lits.len()];
                    for i in 0..bv_lits.len() {
                        if !has_shrink_budget(deadline) {
                            break;
                        }
                        active[i] = false;
                        let subset: Vec<i32> = root_lits
                            .iter()
                            .enumerate()
                            .filter_map(|(j, &l)| if active[j] { Some(l) } else { None })
                            .collect();
                        match run_cadical_stdin(
                            &cadical_bin,
                            num_vars,
                            base_clauses,
                            &base_body,
                            &subset,
                            deadline,
                        ) {
                            CadicalOut::Unsat => {}
                            CadicalOut::Timeout => {
                                active[i] = true;
                                break;
                            }
                            CadicalOut::Sat(_) | CadicalOut::Unknown => {
                                active[i] = true;
                            }
                        }
                    }
                    bv_lits
                        .iter()
                        .enumerate()
                        .filter_map(|(i, &l)| if active[i] { Some(l) } else { None })
                        .collect()
                } else {
                    bv_lits
                };
            BitblastResult::Unsat(core.into_iter().map(Lit::invert).collect())
        }
        CadicalOut::Timeout => BitblastResult::Timeout,
        CadicalOut::Unknown => BitblastResult::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitblastable_filter_rejects_int_and_wide_bv() {
        let mut db = TermDb::new();
        let x64 = db.mk_var("x", Sort::Bv(64));
        let y64 = db.mk_var("y", Sort::Bv(64));
        let eq64 = db.mk_eq(x64, y64);
        assert!(is_bitblastable_lit(&db, Lit::pos(eq64)));

        let x256 = db.mk_var("w", Sort::Bv(256));
        let eq256 = db.mk_eq(x256, x256);
        assert!(!is_bitblastable_lit(&db, Lit::pos(eq256)));

        let n = db.mk_bv2nat(x64);
        let z = db.mk_int(BigInt::zero());
        let eq_int = db.mk_eq(n, z);
        assert!(!is_bitblastable_lit(&db, Lit::pos(eq_int)));
    }

    #[test]
    fn shrink_budget_respects_150ms_margin() {
        assert!(has_shrink_budget(None));
        assert!(!has_shrink_budget(Some(Instant::now())));
        assert!(!has_shrink_budget(Some(Instant::now() + Duration::from_millis(50))));
        assert!(has_shrink_budget(Some(Instant::now() + Duration::from_millis(500))));
    }

    #[test]
    fn check_qf_bv_leaf_honors_expired_deadline() {
        let mut db = TermDb::new();
        let x = db.mk_var("x", Sort::Bv(16));
        let y = db.mk_var("y", Sort::Bv(16));
        let eq = db.mk_eq(x, y);
        let res = check_qf_bv_leaf(&db, &[Lit::pos(eq)], None, Some(Instant::now()));
        assert!(matches!(res, BitblastResult::Timeout));
    }
}
