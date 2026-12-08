// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Word-level BitVector reasoning engine and lazy Int-blasting lemma generator.
//!
//! Mirrors the verified Lean 4 reflective leaf checkers (`ProofLib/BV/CertCheck.lean`
//! and `ProofLib/BV/BitSliceCert.lean`) 1-to-1:
//! - Known-bits abstract domain (`KnownBits`) with exact carry-monotonic addition
//! - Modular `2^w` linear identity checker (`check_mod_lin`)
//! - Width-parametric bitwise identity checker (`check_bitwise_eq`)
//! - Fixed-width bit-slice identity checker (`check_bit_slice`)
//! - On-demand algebraic rewrites, constant folding, and `bv2nat` Int-blasting axioms

use crate::ast::{Lit, Sort, TermDb, TermId, TermKind};
use crate::bigint::BigInt;
use crate::proof::{BvRewriteRule, ProofLog, ProofRule, StepId};
use std::collections::{HashMap, HashSet};

/// Recursively fold a ground BitVector term (e.g. `bvnot 7#64`, `zero_extend 32 #x51eb851f`)
/// into `(width, unsigned_val)` if all leaves are constants.
pub fn eval_const_bv(db: &TermDb, id: TermId) -> Option<(u32, BigInt)> {
    match db.kind(id) {
        TermKind::BvConst { width, val } => Some((*width, val.mod_pow2(*width))),
        TermKind::BvNot(a) => {
            let (w, v) = eval_const_bv(db, *a)?;
            Some((w, &BigInt::mask(w) - &v))
        }
        TermKind::BvNeg(a) => {
            let (w, v) = eval_const_bv(db, *a)?;
            Some((w, (-&v).mod_pow2(w)))
        }
        TermKind::BvZeroExt { k, x } => {
            let (w, v) = eval_const_bv(db, *x)?;
            Some((w + *k, v))
        }
        TermKind::BvSignExt { k, x } => {
            let (wx, v) = eval_const_bv(db, *x)?;
            let w_out = wx + *k;
            let res = if wx > 0 && v.test_bit(wx - 1) {
                v.bitor(&(&BigInt::mask(w_out) - &BigInt::mask(wx)))
            } else {
                v
            };
            Some((w_out, res))
        }
        TermKind::BvExtract { hi, lo, x } => {
            let (_, v) = eval_const_bv(db, *x)?;
            let len = hi - lo + 1;
            Some((len, v.shr(*lo).mod_pow2(len)))
        }
        TermKind::BvConcat(a, b) => {
            let (wa, va) = eval_const_bv(db, *a)?;
            let (wb, vb) = eval_const_bv(db, *b)?;
            Some((wa + wb, va.shl(wb).bitor(&vb)))
        }
        TermKind::BvAdd(a, b) => {
            let (w, va) = eval_const_bv(db, *a)?;
            let (_, vb) = eval_const_bv(db, *b)?;
            Some((w, (&va + &vb).mod_pow2(w)))
        }
        TermKind::BvSub(a, b) => {
            let (w, va) = eval_const_bv(db, *a)?;
            let (_, vb) = eval_const_bv(db, *b)?;
            Some((w, (&va - &vb).mod_pow2(w)))
        }
        TermKind::BvMul(a, b) => {
            let (w, va) = eval_const_bv(db, *a)?;
            let (_, vb) = eval_const_bv(db, *b)?;
            Some((w, (&va * &vb).mod_pow2(w)))
        }
        TermKind::BvAnd(a, b) => {
            let (w, va) = eval_const_bv(db, *a)?;
            let (_, vb) = eval_const_bv(db, *b)?;
            Some((w, va.bitand(&vb)))
        }
        TermKind::BvOr(a, b) => {
            let (w, va) = eval_const_bv(db, *a)?;
            let (_, vb) = eval_const_bv(db, *b)?;
            Some((w, va.bitor(&vb)))
        }
        TermKind::BvXor(a, b) => {
            let (w, va) = eval_const_bv(db, *a)?;
            let (_, vb) = eval_const_bv(db, *b)?;
            Some((w, va.bitxor(&vb)))
        }
        _ => None,
    }
}

/// Known-bits abstract domain for a BitVector:
/// bit `i` of `z` is 1 if bit `i` is known to be 0;
/// bit `i` of `o` is 1 if bit `i` is known to be 1.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct KnownBits {
    pub z: BigInt,
    pub o: BigInt,
}

impl KnownBits {
    pub fn unknown() -> Self {
        Self { z: BigInt::zero(), o: BigInt::zero() }
    }

    pub fn from_const(w: u32, val: &BigInt) -> Self {
        let m = BigInt::mask(w);
        let v = val.mod_pow2(w);
        Self { z: m.bitxor(&v), o: v }
    }

    pub fn from_align_pow2(k: u32) -> Self {
        Self { z: BigInt::mask(k), o: BigInt::zero() }
    }

    pub fn mask_to(&self, w: u32) -> Self {
        let m = BigInt::mask(w);
        Self { z: self.z.bitand(&m), o: self.o.bitand(&m) }
    }

    pub fn and(a: &Self, b: &Self) -> Self {
        Self { z: a.z.bitor(&b.z), o: a.o.bitand(&b.o) }
    }

    pub fn or(a: &Self, b: &Self) -> Self {
        Self { z: a.z.bitand(&b.z), o: a.o.bitor(&b.o) }
    }

    pub fn xor(a: &Self, b: &Self) -> Self {
        let z = a.z.bitand(&b.z).bitor(&a.o.bitand(&b.o));
        let o = a.z.bitand(&b.o).bitor(&a.o.bitand(&b.z));
        Self { z, o }
    }

    pub fn not(a: &Self) -> Self {
        Self { z: a.o.clone(), o: a.z.clone() }
    }

    pub fn shl(w: u32, a: &Self, k: u32) -> Self {
        let m = BigInt::mask(w);
        if k >= w {
            return Self { z: m, o: BigInt::zero() };
        }
        let lo_zeros = BigInt::mask(k);
        let z = a.z.shl(k).bitor(&lo_zeros).bitand(&m);
        let o = a.o.shl(k).bitand(&m);
        Self { z, o }
    }

    pub fn lshr(w: u32, a: &Self, k: u32) -> Self {
        let m = BigInt::mask(w);
        if k >= w {
            return Self { z: m, o: BigInt::zero() };
        }
        let hi_zeros = BigInt::mask(k).shl(w - k);
        let z = a.z.bitand(&m).shr(k).bitor(&hi_zeros);
        let o = a.o.bitand(&m).shr(k);
        Self { z, o }
    }

    /// Exact carry-monotonic known-bits transfer function for `w`-bit addition (LLVM formula).
    pub fn add(w: u32, a: &Self, b: &Self) -> Self {
        let m = BigInt::mask(w);
        let az = a.z.bitand(&m);
        let ao = a.o.bitand(&m);
        let bz = b.z.bitand(&m);
        let bo = b.o.bitand(&m);

        let a_min = ao.clone();
        let a_max = &m - &az;
        let b_min = bo.clone();
        let b_max = &m - &bz;

        let sum_min = &a_min + &b_min;
        let sum_max = &a_max + &b_max;

        let carry_min = sum_min.bitxor(&a_min).bitxor(&b_min);
        let carry_max = sum_max.bitxor(&a_max).bitxor(&b_max);

        let known_carry_zero = &m - &carry_max.bitand(&m);
        let known_carry_one = carry_min.bitand(&m);

        let a_masked = Self { z: az, o: ao };
        let b_masked = Self { z: bz, o: bo };
        let carry_kb = Self { z: known_carry_zero, o: known_carry_one };

        Self::xor(&Self::xor(&a_masked, &b_masked), &carry_kb).mask_to(w)
    }

    pub fn is_contra(&self, w: u32) -> bool {
        let m = BigInt::mask(w);
        !self.z.bitand(&self.o).bitand(&m).is_zero()
    }

    pub fn is_const(&self, w: u32) -> Option<BigInt> {
        if self.is_contra(w) {
            return None;
        }
        let m = BigInt::mask(w);
        if self.z.bitor(&self.o).bitand(&m) == m {
            Some(self.o.bitand(&m))
        } else {
            None
        }
    }
}

/// Evaluate known bits of a `width`-bit BV term under environment `env`.
pub fn eval_kb(
    db: &TermDb,
    width: u32,
    env: &HashMap<TermId, KnownBits>,
    t: TermId,
) -> KnownBits {
    let mut used = HashSet::new();
    eval_kb_tracked(db, width, env, t, &mut used)
}

fn eval_kb_tracked(
    db: &TermDb,
    width: u32,
    env: &HashMap<TermId, KnownBits>,
    t: TermId,
    used: &mut HashSet<TermId>,
) -> KnownBits {
    if let TermKind::BvConst { width: w, val } = db.kind(t) {
        if *w == width {
            return KnownBits::from_const(width, val);
        }
    }
    if let Some(kb) = env.get(&t) {
        used.insert(t);
        return kb.mask_to(width);
    }
    match db.kind(t) {
        TermKind::BvAnd(a, b) => {
            let ka = eval_kb_tracked(db, width, env, *a, used);
            let kb = eval_kb_tracked(db, width, env, *b, used);
            KnownBits::and(&ka, &kb).mask_to(width)
        }
        TermKind::BvOr(a, b) => {
            let ka = eval_kb_tracked(db, width, env, *a, used);
            let kb = eval_kb_tracked(db, width, env, *b, used);
            KnownBits::or(&ka, &kb).mask_to(width)
        }
        TermKind::BvXor(a, b) => {
            let ka = eval_kb_tracked(db, width, env, *a, used);
            let kb = eval_kb_tracked(db, width, env, *b, used);
            KnownBits::xor(&ka, &kb).mask_to(width)
        }
        TermKind::BvNot(a) => {
            let ka = eval_kb_tracked(db, width, env, *a, used);
            KnownBits::not(&ka).mask_to(width)
        }
        TermKind::BvShl(a, b) => {
            if let TermKind::BvConst { val, .. } = db.kind(*b) {
                let k = val.to_u64().map(|v| v.min(width as u64) as u32).unwrap_or(width);
                let ka = eval_kb_tracked(db, width, env, *a, used);
                KnownBits::shl(width, &ka, k)
            } else {
                KnownBits::unknown()
            }
        }
        TermKind::BvLShr(a, b) => {
            if let TermKind::BvConst { val, .. } = db.kind(*b) {
                let k = val.to_u64().map(|v| v.min(width as u64) as u32).unwrap_or(width);
                let ka = eval_kb_tracked(db, width, env, *a, used);
                KnownBits::lshr(width, &ka, k)
            } else {
                KnownBits::unknown()
            }
        }
        TermKind::BvAdd(a, b) => {
            let ka = eval_kb_tracked(db, width, env, *a, used);
            let kb = eval_kb_tracked(db, width, env, *b, used);
            KnownBits::add(width, &ka, &kb)
        }
        _ => KnownBits::unknown(),
    }
}

/// True iff every bit position in `0..width` is known 0 in `a` or known 0 in `b`.
pub fn kb_disjoint(width: u32, a: &KnownBits, b: &KnownBits) -> bool {
    let m = BigInt::mask(width);
    a.z.bitor(&b.z).bitand(&m) == m
}

// ============================================================================
// Modular 2^w Linear Identity Checker
// ============================================================================

#[derive(Clone, Eq, PartialEq)]
struct ModLinForm {
    coeffs: HashMap<TermId, BigInt>,
    constant: BigInt,
}

impl ModLinForm {
    fn from_const(w: u32, v: &BigInt) -> Self {
        Self { coeffs: HashMap::new(), constant: v.mod_pow2(w) }
    }

    fn from_atom(w: u32, t: TermId) -> Self {
        let mut coeffs = HashMap::new();
        let one = BigInt::one().mod_pow2(w);
        if !one.is_zero() {
            coeffs.insert(t, one);
        }
        Self { coeffs, constant: BigInt::zero() }
    }

    fn add_scaled(&mut self, other: &Self, scale: &BigInt, w: u32) {
        let s = scale.mod_pow2(w);
        if s.is_zero() {
            return;
        }
        self.constant = (&self.constant + &(&other.constant * &s)).mod_pow2(w);
        for (&var, coeff) in &other.coeffs {
            let delta = (coeff * &s).mod_pow2(w);
            if delta.is_zero() {
                continue;
            }
            let next = match self.coeffs.get(&var) {
                Some(cur) => (cur + &delta).mod_pow2(w),
                None => delta,
            };
            if next.is_zero() {
                self.coeffs.remove(&var);
            } else {
                self.coeffs.insert(var, next);
            }
        }
    }
}

fn linearize_mod(
    db: &TermDb,
    t: TermId,
    width: u32,
    memo: &mut HashMap<TermId, ModLinForm>,
) -> ModLinForm {
    if let Some(cached) = memo.get(&t) {
        return cached.clone();
    }
    if db.bv_width(t) != Some(width) {
        let f = ModLinForm::from_atom(width, t);
        memo.insert(t, f.clone());
        return f;
    }
    let res = match db.kind(t) {
        TermKind::BvConst { width: w, val } if *w == width => ModLinForm::from_const(width, val),
        TermKind::BvAdd(a, b) => {
            let mut fa = linearize_mod(db, *a, width, memo);
            let fb = linearize_mod(db, *b, width, memo);
            fa.add_scaled(&fb, &BigInt::one(), width);
            fa
        }
        TermKind::BvSub(a, b) => {
            let mut fa = linearize_mod(db, *a, width, memo);
            let fb = linearize_mod(db, *b, width, memo);
            fa.add_scaled(&fb, &(-BigInt::one()), width);
            fa
        }
        TermKind::BvNeg(a) => {
            let fa = linearize_mod(db, *a, width, memo);
            let mut zero = ModLinForm::from_const(width, &BigInt::zero());
            zero.add_scaled(&fa, &(-BigInt::one()), width);
            zero
        }
        TermKind::BvMul(a, b) => {
            if let TermKind::BvConst { width: w, val } = db.kind(*a) {
                if *w == width {
                    let fb = linearize_mod(db, *b, width, memo);
                    let mut out = ModLinForm::from_const(width, &BigInt::zero());
                    out.add_scaled(&fb, val, width);
                    memo.insert(t, out.clone());
                    return out;
                }
            }
            if let TermKind::BvConst { width: w, val } = db.kind(*b) {
                if *w == width {
                    let fa = linearize_mod(db, *a, width, memo);
                    let mut out = ModLinForm::from_const(width, &BigInt::zero());
                    out.add_scaled(&fa, val, width);
                    memo.insert(t, out.clone());
                    return out;
                }
            }
            ModLinForm::from_atom(width, t)
        }
        _ => ModLinForm::from_atom(width, t),
    };
    memo.insert(t, res.clone());
    res
}

/// Check whether `lhs == rhs` holds identically modulo `2^width` over BV linear arithmetic.
pub fn check_mod_lin(db: &TermDb, lhs: TermId, rhs: TermId, width: u32) -> bool {
    if width == 0 {
        return true;
    }
    if db.bv_width(lhs) != Some(width) || db.bv_width(rhs) != Some(width) {
        return false;
    }
    let mut memo = HashMap::new();
    let fl = linearize_mod(db, lhs, width, &mut memo);
    let fr = linearize_mod(db, rhs, width, &mut memo);
    fl == fr
}

// ============================================================================
// Bitwise & Bit-Slice Symbolic Checkers
// ============================================================================

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
struct BitId(u32);

#[derive(Clone, Eq, PartialEq, Hash, Debug)]
enum BitNode {
    False,
    True,
    Atom(u32),
    Not(BitId),
    And(BitId, BitId),
    Or(BitId, BitId),
    Xor(BitId, BitId),
}

struct BitArena {
    nodes: Vec<BitNode>,
    intern: HashMap<BitNode, BitId>,
}

const BIT_FALSE: BitId = BitId(0);
const BIT_TRUE: BitId = BitId(1);

impl BitArena {
    fn new() -> Self {
        let mut a = Self { nodes: Vec::new(), intern: HashMap::new() };
        let f = a.mk_raw(BitNode::False);
        let t = a.mk_raw(BitNode::True);
        debug_assert_eq!(f, BIT_FALSE);
        debug_assert_eq!(t, BIT_TRUE);
        a
    }

    fn mk_raw(&mut self, node: BitNode) -> BitId {
        if let Some(&id) = self.intern.get(&node) {
            return id;
        }
        let id = BitId(self.nodes.len() as u32);
        self.nodes.push(node.clone());
        self.intern.insert(node, id);
        id
    }

    fn mk_const(&self, b: bool) -> BitId {
        if b { BIT_TRUE } else { BIT_FALSE }
    }

    fn mk_atom(&mut self, idx: u32) -> BitId {
        self.mk_raw(BitNode::Atom(idx))
    }

    fn mk_not(&mut self, a: BitId) -> BitId {
        match self.nodes[a.0 as usize] {
            BitNode::False => BIT_TRUE,
            BitNode::True => BIT_FALSE,
            BitNode::Not(x) => x,
            _ => self.mk_raw(BitNode::Not(a)),
        }
    }

    fn mk_and(&mut self, a: BitId, b: BitId) -> BitId {
        if a == BIT_FALSE || b == BIT_FALSE {
            return BIT_FALSE;
        }
        if a == BIT_TRUE {
            return b;
        }
        if b == BIT_TRUE {
            return a;
        }
        if a == b {
            return a;
        }
        let (lo, hi) = if a.0 <= b.0 { (a, b) } else { (b, a) };
        self.mk_raw(BitNode::And(lo, hi))
    }

    fn mk_or(&mut self, a: BitId, b: BitId) -> BitId {
        if a == BIT_TRUE || b == BIT_TRUE {
            return BIT_TRUE;
        }
        if a == BIT_FALSE {
            return b;
        }
        if b == BIT_FALSE {
            return a;
        }
        if a == b {
            return a;
        }
        let (lo, hi) = if a.0 <= b.0 { (a, b) } else { (b, a) };
        self.mk_raw(BitNode::Or(lo, hi))
    }

    fn mk_xor(&mut self, a: BitId, b: BitId) -> BitId {
        if a == BIT_FALSE {
            return b;
        }
        if b == BIT_FALSE {
            return a;
        }
        if a == BIT_TRUE {
            return self.mk_not(b);
        }
        if b == BIT_TRUE {
            return self.mk_not(a);
        }
        if a == b {
            return BIT_FALSE;
        }
        let (lo, hi) = if a.0 <= b.0 { (a, b) } else { (b, a) };
        self.mk_raw(BitNode::Xor(lo, hi))
    }

    /// Collect distinct atom indices reachable from `root` (aborts if `> 4`).
    fn collect_atoms(&self, root: BitId, atoms: &mut Vec<u32>, visited: &mut HashSet<BitId>) -> bool {
        if !visited.insert(root) {
            return true;
        }
        match self.nodes[root.0 as usize] {
            BitNode::False | BitNode::True => true,
            BitNode::Atom(idx) => {
                if !atoms.contains(&idx) {
                    if atoms.len() >= 4 {
                        return false;
                    }
                    atoms.push(idx);
                }
                true
            }
            BitNode::Not(a) => self.collect_atoms(a, atoms, visited),
            BitNode::And(a, b) | BitNode::Or(a, b) | BitNode::Xor(a, b) => {
                self.collect_atoms(a, atoms, visited) && self.collect_atoms(b, atoms, visited)
            }
        }
    }

    /// Evaluate 16-row truth table for up to 4 atoms in parallel using a `u16` bitmask.
    fn eval_tt(&self, root: BitId, atom_tt: &HashMap<u32, u16>, memo: &mut HashMap<BitId, u16>) -> u16 {
        if let Some(&v) = memo.get(&root) {
            return v;
        }
        let v = match self.nodes[root.0 as usize] {
            BitNode::False => 0x0000,
            BitNode::True => 0xFFFF,
            BitNode::Atom(idx) => atom_tt[&idx],
            BitNode::Not(a) => !self.eval_tt(a, atom_tt, memo),
            BitNode::And(a, b) => self.eval_tt(a, atom_tt, memo) & self.eval_tt(b, atom_tt, memo),
            BitNode::Or(a, b) => self.eval_tt(a, atom_tt, memo) | self.eval_tt(b, atom_tt, memo),
            BitNode::Xor(a, b) => self.eval_tt(a, atom_tt, memo) ^ self.eval_tt(b, atom_tt, memo),
        };
        memo.insert(root, v);
        v
    }

    /// Equivalence check matching `BitSliceCert`'s up-to-4-atom truth-table checker.
    fn equiv_up_to_4_atoms(&self, lhs: BitId, rhs: BitId) -> bool {
        let mut atoms = Vec::with_capacity(4);
        let mut visited = HashSet::new();
        if !self.collect_atoms(lhs, &mut atoms, &mut visited)
            || !self.collect_atoms(rhs, &mut atoms, &mut visited)
        {
            return false;
        }
        const ATOM_MASKS: [u16; 4] = [0xAAAA, 0xCCCC, 0xF0F0, 0xFF00];
        let mut atom_tt = HashMap::with_capacity(atoms.len());
        for (i, &a) in atoms.iter().enumerate() {
            atom_tt.insert(a, ATOM_MASKS[i]);
        }
        let mut memo = HashMap::new();
        self.eval_tt(lhs, &atom_tt, &mut memo) == self.eval_tt(rhs, &atom_tt, &mut memo)
    }
}

fn build_bitwise_form(
    db: &TermDb,
    width: u32,
    all_ones: &BigInt,
    t: TermId,
    arena: &mut BitArena,
    atoms: &mut HashMap<TermId, u32>,
    memo: &mut HashMap<TermId, BitId>,
) -> BitId {
    if let Some(&id) = memo.get(&t) {
        return id;
    }
    let id = match db.kind(t) {
        TermKind::BvConst { width: w, val } if *w == width => {
            if val.is_zero() {
                BIT_FALSE
            } else if val == all_ones {
                BIT_TRUE
            } else {
                let next_idx = atoms.len() as u32;
                let idx = *atoms.entry(t).or_insert(next_idx);
                arena.mk_atom(idx)
            }
        }
        TermKind::BvAnd(a, b) => {
            let fa = build_bitwise_form(db, width, all_ones, *a, arena, atoms, memo);
            let fb = build_bitwise_form(db, width, all_ones, *b, arena, atoms, memo);
            arena.mk_and(fa, fb)
        }
        TermKind::BvOr(a, b) => {
            let fa = build_bitwise_form(db, width, all_ones, *a, arena, atoms, memo);
            let fb = build_bitwise_form(db, width, all_ones, *b, arena, atoms, memo);
            arena.mk_or(fa, fb)
        }
        TermKind::BvXor(a, b) => {
            let fa = build_bitwise_form(db, width, all_ones, *a, arena, atoms, memo);
            let fb = build_bitwise_form(db, width, all_ones, *b, arena, atoms, memo);
            arena.mk_xor(fa, fb)
        }
        TermKind::BvNot(a) => {
            let fa = build_bitwise_form(db, width, all_ones, *a, arena, atoms, memo);
            arena.mk_not(fa)
        }
        _ => {
            let next_idx = atoms.len() as u32;
            let idx = *atoms.entry(t).or_insert(next_idx);
            arena.mk_atom(idx)
        }
    };
    memo.insert(t, id);
    id
}

/// Width-parametric uniform bitwise identity checker (exact mirror of `BitSliceCert.checkBitwiseEq`).
pub fn check_bitwise_eq(db: &TermDb, lhs: TermId, rhs: TermId, width: u32) -> bool {
    if width == 0 {
        return true;
    }
    if db.bv_width(lhs) != Some(width) || db.bv_width(rhs) != Some(width) {
        return false;
    }
    let all_ones = BigInt::mask(width);
    let mut arena = BitArena::new();
    let mut atoms = HashMap::new();
    let mut memo = HashMap::new();
    let fl = build_bitwise_form(db, width, &all_ones, lhs, &mut arena, &mut atoms, &mut memo);
    let fr = build_bitwise_form(db, width, &all_ones, rhs, &mut arena, &mut atoms, &mut memo);
    arena.equiv_up_to_4_atoms(fl, fr)
}

fn build_slice_bit(
    db: &TermDb,
    t: TermId,
    bit: u32,
    arena: &mut BitArena,
    atoms: &mut HashMap<(TermId, u32), u32>,
    memo: &mut HashMap<(TermId, u32), BitId>,
) -> BitId {
    if let Some(&id) = memo.get(&(t, bit)) {
        return id;
    }
    let w = match db.bv_width(t) {
        Some(w) if bit < w => w,
        _ => return BIT_FALSE,
    };
    let id = match db.kind(t) {
        TermKind::BvConst { val, .. } => arena.mk_const(val.test_bit(bit)),
        TermKind::BvAnd(a, b) => {
            let fa = build_slice_bit(db, *a, bit, arena, atoms, memo);
            let fb = build_slice_bit(db, *b, bit, arena, atoms, memo);
            arena.mk_and(fa, fb)
        }
        TermKind::BvOr(a, b) => {
            let fa = build_slice_bit(db, *a, bit, arena, atoms, memo);
            let fb = build_slice_bit(db, *b, bit, arena, atoms, memo);
            arena.mk_or(fa, fb)
        }
        TermKind::BvXor(a, b) => {
            let fa = build_slice_bit(db, *a, bit, arena, atoms, memo);
            let fb = build_slice_bit(db, *b, bit, arena, atoms, memo);
            arena.mk_xor(fa, fb)
        }
        TermKind::BvNot(a) => {
            let fa = build_slice_bit(db, *a, bit, arena, atoms, memo);
            arena.mk_not(fa)
        }
        TermKind::BvShl(a, b) => {
            if let TermKind::BvConst { val, .. } = db.kind(*b) {
                let k = val.to_u64().map(|v| v.min(w as u64) as u32).unwrap_or(w);
                if bit < k {
                    BIT_FALSE
                } else {
                    build_slice_bit(db, *a, bit - k, arena, atoms, memo)
                }
            } else {
                let next_idx = atoms.len() as u32;
                let idx = *atoms.entry((t, bit)).or_insert(next_idx);
                arena.mk_atom(idx)
            }
        }
        TermKind::BvLShr(a, b) => {
            if let TermKind::BvConst { val, .. } = db.kind(*b) {
                let k = val.to_u64().map(|v| v.min(w as u64) as u32).unwrap_or(w);
                if bit.saturating_add(k) >= w {
                    BIT_FALSE
                } else {
                    build_slice_bit(db, *a, bit + k, arena, atoms, memo)
                }
            } else {
                let next_idx = atoms.len() as u32;
                let idx = *atoms.entry((t, bit)).or_insert(next_idx);
                arena.mk_atom(idx)
            }
        }
        TermKind::BvAShr(a, b) => {
            if let TermKind::BvConst { val, .. } = db.kind(*b) {
                let k = val.to_u64().map(|v| v.min(w as u64) as u32).unwrap_or(w);
                let src = if bit.saturating_add(k) >= w { w - 1 } else { bit + k };
                build_slice_bit(db, *a, src, arena, atoms, memo)
            } else {
                let next_idx = atoms.len() as u32;
                let idx = *atoms.entry((t, bit)).or_insert(next_idx);
                arena.mk_atom(idx)
            }
        }
        TermKind::BvExtract { lo, x, .. } => build_slice_bit(db, *x, *lo + bit, arena, atoms, memo),
        TermKind::BvConcat(a, b) => {
            let wb = db.bv_width(*b).unwrap_or(0);
            if bit < wb {
                build_slice_bit(db, *b, bit, arena, atoms, memo)
            } else {
                build_slice_bit(db, *a, bit - wb, arena, atoms, memo)
            }
        }
        TermKind::BvZeroExt { x, .. } => {
            let wx = db.bv_width(*x).unwrap_or(0);
            if bit < wx {
                build_slice_bit(db, *x, bit, arena, atoms, memo)
            } else {
                BIT_FALSE
            }
        }
        TermKind::BvSignExt { x, .. } => {
            let wx = db.bv_width(*x).unwrap_or(0);
            if wx == 0 {
                BIT_FALSE
            } else if bit < wx {
                build_slice_bit(db, *x, bit, arena, atoms, memo)
            } else {
                build_slice_bit(db, *x, wx - 1, arena, atoms, memo)
            }
        }
        TermKind::BvRotL { r, x } => {
            let s = *r % w;
            let src = (bit + w - s) % w;
            build_slice_bit(db, *x, src, arena, atoms, memo)
        }
        TermKind::BvRotR { r, x } => {
            let s = *r % w;
            let src = (bit + s) % w;
            build_slice_bit(db, *x, src, arena, atoms, memo)
        }
        _ => {
            let next_idx = atoms.len() as u32;
            let idx = *atoms.entry((t, bit)).or_insert(next_idx);
            arena.mk_atom(idx)
        }
    };
    memo.insert((t, bit), id);
    id
}

/// Fixed-width bit-slice identity checker (exact mirror of `BitSliceCert.checkSliceEq`).
pub fn check_bit_slice(db: &TermDb, lhs: TermId, rhs: TermId, width: u32) -> bool {
    if width == 0 {
        return true;
    }
    if width > 256 {
        return false;
    }
    if db.bv_width(lhs) != Some(width) || db.bv_width(rhs) != Some(width) {
        return false;
    }
    let mut arena = BitArena::new();
    let mut atoms = HashMap::new();
    let mut memo = HashMap::new();
    for bit in 0..width {
        let fl = build_slice_bit(db, lhs, bit, &mut arena, &mut atoms, &mut memo);
        let fr = build_slice_bit(db, rhs, bit, &mut arena, &mut atoms, &mut memo);
        if !arena.equiv_up_to_4_atoms(fl, fr) {
            return false;
        }
    }
    true
}

// ============================================================================
// Word-Level Lemma & Lazy Int-Blasting Generator
// ============================================================================

fn collect_subterms(db: &TermDb, trail: &[Lit]) -> Vec<TermId> {
    let mut visited = HashSet::new();
    let mut out = Vec::new();
    fn dfs(db: &TermDb, id: TermId, visited: &mut HashSet<TermId>, out: &mut Vec<TermId>) {
        if !visited.insert(id) {
            return;
        }
        match db.kind(id) {
            TermKind::BoolConst(_)
            | TermKind::IntConst(_)
            | TermKind::BvConst { .. }
            | TermKind::Var { .. } => {}
            TermKind::UfApp { args, .. }
            | TermKind::And(args)
            | TermKind::Or(args)
            | TermKind::IntAdd(args)
            | TermKind::IntMul(args) => {
                for &a in args {
                    dfs(db, a, visited, out);
                }
            }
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
            | TermKind::Int2Bv { x: a, .. } => {
                dfs(db, *a, visited, out);
            }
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
            | TermKind::BvSLe(a, b) => {
                dfs(db, *a, visited, out);
                dfs(db, *b, visited, out);
            }
            TermKind::Ite { cond, then_br, else_br } => {
                dfs(db, *cond, visited, out);
                dfs(db, *then_br, visited, out);
                dfs(db, *else_br, visited, out);
            }
        }
        out.push(id);
    }
    for lit in trail {
        dfs(db, lit.term, &mut visited, &mut out);
    }
    out
}

fn emit_one(
    key: String,
    clause: Vec<Lit>,
    rule: ProofRule,
    emitted: &mut HashSet<String>,
    proof: &mut ProofLog,
    out: &mut Vec<(Vec<Lit>, StepId)>,
) {
    if emitted.insert(key) {
        let step = proof.add(clause.clone(), rule);
        out.push((clause, step));
    }
}

fn emit_euclid(
    db: &mut TermDb,
    dividend: TermId,
    divisor: &BigInt,
    emitted: &mut HashSet<String>,
    proof: &mut ProofLog,
    out: &mut Vec<(Vec<Lit>, StepId)>,
) {
    if !divisor.is_pos() {
        return;
    }
    let key = format!("euclid:{}:{}", dividend.0, divisor);
    if !emitted.insert(key) {
        return;
    }
    let k_id = db.mk_int(divisor.clone());
    let div_t = db.mk(TermKind::IntDiv(dividend, k_id));
    let mod_t = db.mk(TermKind::IntMod(dividend, k_id));
    let mul_t = db.mk(TermKind::IntMul(vec![k_id, div_t]));
    let sum_t = db.mk(TermKind::IntAdd(vec![mul_t, mod_t]));
    let eq_t = db.mk_eq(dividend, sum_t);
    let zero = db.mk_int(BigInt::zero());
    let k_minus_1 = db.mk_int(divisor - &BigInt::one());
    let lo_t = db.mk_int_le(zero, mod_t);
    let hi_t = db.mk_int_le(mod_t, k_minus_1);

    let rule = ProofRule::IntDivModEuclid { dividend, divisor: divisor.clone() };
    for t in [eq_t, lo_t, hi_t] {
        let cl = vec![Lit::pos(t)];
        let step = proof.add(cl.clone(), rule.clone());
        out.push((cl, step));
    }
}

fn emit_int_split(
    db: &mut TermDb,
    expr: TermId,
    bound: BigInt,
    emitted: &mut HashSet<String>,
    proof: &mut ProofLog,
    out: &mut Vec<(Vec<Lit>, StepId)>,
) {
    let key = format!("int_split:{}:{bound}", expr.0);
    if !emitted.insert(key) {
        return;
    }
    let b_term = db.mk_int(bound.clone());
    let b1_term = db.mk_int(&bound + &BigInt::one());
    let le1 = db.mk_int_le(expr, b_term);
    let le2 = db.mk_int_le(b1_term, expr);
    let cl = vec![Lit::pos(le1), Lit::pos(le2)];
    let step = proof.add(cl.clone(), ProofRule::IntSplit { expr, bound });
    out.push((cl, step));
}

/// Emit targeted `IntSplit` lemmas for nested constant-divisor `IntMod`/`IntDiv` terms
/// (both syntactically nested and bridged through positive `Int` equalities on `trail`):
///
/// - **Case A** (`mod(y, B)` / `div(y, B)` where `y = mod(x, A)` with `0 < B < A`, `B | A`,
///   `k = A / B`): splits `d = k * div(x, A) + div(y, B) + (-1) * div(x, B)` at `-1` and `0`
///   so `LiaFarkas` forces `d = 0` (and hence `mod(y, B) = mod(x, B)`) in 2 steps.
/// - **Case B** (`mod(y, B)` / `div(y, B)` where `y = mod(x, A)` or `y = bv2nat(v : BitVec w)`
///   with `0 < A <= B` or `2^w <= B`): splits `q = div(y, B)` at `-1` and `0` so `LiaFarkas`
///   forces `q = 0` (and hence `mod(y, B) = y`) in 2 steps.
fn emit_nested_mod_splits(
    db: &mut TermDb,
    trail: &[Lit],
    subterms: &[TermId],
    emitted: &mut HashSet<String>,
    proof: &mut ProofLog,
    out: &mut Vec<(Vec<Lit>, StepId)>,
) {
    // Union-find over positive `Sort::Int` equalities on `trail`.
    let mut parent: HashMap<TermId, TermId> = HashMap::new();
    fn uf_find(parent: &mut HashMap<TermId, TermId>, x: TermId) -> TermId {
        let Some(&p) = parent.get(&x) else {
            return x;
        };
        if p == x {
            return x;
        }
        let root = uf_find(parent, p);
        parent.insert(x, root);
        root
    }
    let uf_union = |parent: &mut HashMap<TermId, TermId>, a: TermId, b: TermId| {
        parent.entry(a).or_insert(a);
        parent.entry(b).or_insert(b);
        let ra = uf_find(parent, a);
        let rb = uf_find(parent, b);
        if ra != rb {
            if ra.0 < rb.0 {
                parent.insert(rb, ra);
            } else {
                parent.insert(ra, rb);
            }
        }
    };

    for &lit in trail {
        if !lit.pos {
            continue;
        }
        if let TermKind::Eq(a, b) = *db.kind(lit.term) {
            if *db.sort(a) == Sort::Int && *db.sort(b) == Sort::Int {
                uf_union(&mut parent, a, b);
            }
        }
    }

    // Map each Int-equality class representative to all `(x, A)` such that `IntMod(x, A)` is in
    // that class, and to the tightest `2^w` upper bound from any `Bv2Nat(v)` in that class.
    let mut comp_mods: HashMap<TermId, Vec<(TermId, BigInt)>> = HashMap::new();
    let mut comp_bv_bound: HashMap<TermId, BigInt> = HashMap::new();
    for &t in subterms {
        match *db.kind(t) {
            TermKind::IntMod(x, a_id) => {
                if let TermKind::IntConst(a_val) = db.kind(a_id) {
                    if a_val.is_pos() {
                        let rep = uf_find(&mut parent, t);
                        let entry = comp_mods.entry(rep).or_default();
                        if !entry.iter().any(|(ex, ea)| *ex == x && ea == a_val) {
                            entry.push((x, a_val.clone()));
                        }
                    }
                }
            }
            TermKind::Bv2Nat(v) => {
                if let Some(w) = db.bv_width(v) {
                    if w <= 256 {
                        let rep = uf_find(&mut parent, t);
                        let bound = BigInt::pow2(w);
                        match comp_bv_bound.get(&rep) {
                            Some(cur) if *cur <= bound => {}
                            _ => {
                                comp_bv_bound.insert(rep, bound);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if comp_mods.is_empty() && comp_bv_bound.is_empty() {
        return;
    }

    for &t in subterms {
        let (y, b_val) = match *db.kind(t) {
            TermKind::IntMod(y, b_id) | TermKind::IntDiv(y, b_id) => {
                let TermKind::IntConst(b_val) = db.kind(b_id) else { continue };
                if !b_val.is_pos() {
                    continue;
                }
                (y, b_val.clone())
            }
            _ => continue,
        };

        let rep = uf_find(&mut parent, y);
        if let Some(mods) = comp_mods.get(&rep) {
            for (x, a_val) in mods {
                if *a_val <= b_val {
                    // Case B: `0 < A <= B`, so `0 <= y <= A - 1 < B` implies `div(y, B) = 0`.
                    let key = format!("nested_mod_b:{}:{}", y.0, b_val);
                    if emitted.insert(key) {
                        emit_euclid(db, *x, a_val, emitted, proof, out);
                        emit_euclid(db, y, &b_val, emitted, proof, out);
                        let b_term = db.mk_int(b_val.clone());
                        let q = db.mk(TermKind::IntDiv(y, b_term));
                        emit_int_split(db, q, BigInt::from_i64(-1), emitted, proof, out);
                        emit_int_split(db, q, BigInt::zero(), emitted, proof, out);
                    }
                } else {
                    // Case A: `0 < B < A` and `B | A` (`k = A / B`).
                    let (k, rem) = BigInt::div_rem_unsigned(a_val, &b_val);
                    if rem.is_zero() && k > BigInt::one() {
                        let key = format!("nested_mod_a:{}:{}:{}:{}", x.0, y.0, a_val, b_val);
                        if emitted.insert(key) {
                            emit_euclid(db, *x, a_val, emitted, proof, out);
                            emit_euclid(db, y, &b_val, emitted, proof, out);
                            emit_euclid(db, *x, &b_val, emitted, proof, out);
                            let a_term = db.mk_int(a_val.clone());
                            let b_term = db.mk_int(b_val.clone());
                            let q1 = db.mk(TermKind::IntDiv(*x, a_term));
                            let q2 = db.mk(TermKind::IntDiv(y, b_term));
                            let q3 = db.mk(TermKind::IntDiv(*x, b_term));
                            let k_term = db.mk_int(k);
                            let k_q1 = db.mk(TermKind::IntMul(vec![k_term, q1]));
                            let neg_one = db.mk_int(BigInt::from_i64(-1));
                            let neg_q3 = db.mk(TermKind::IntMul(vec![neg_one, q3]));
                            let d = db.mk(TermKind::IntAdd(vec![k_q1, q2, neg_q3]));
                            emit_int_split(db, d, BigInt::from_i64(-1), emitted, proof, out);
                            emit_int_split(db, d, BigInt::zero(), emitted, proof, out);
                        }
                    }
                }
            }
        }

        if let Some(bound) = comp_bv_bound.get(&rep) {
            if *bound <= b_val {
                let key = format!("nested_mod_b:{}:{}", y.0, b_val);
                if emitted.insert(key) {
                    emit_euclid(db, y, &b_val, emitted, proof, out);
                    let b_term = db.mk_int(b_val.clone());
                    let q = db.mk(TermKind::IntDiv(y, b_term));
                    emit_int_split(db, q, BigInt::from_i64(-1), emitted, proof, out);
                    emit_int_split(db, q, BigInt::zero(), emitted, proof, out);
                }
            }
        }
    }
}

/// True iff `t` is treated as an atomic leaf by the Known-Bits AST (`KbExpr.var`),
/// i.e., not a structural operator unfolded by `eval_kb` / certificate reconstruction.
fn is_kb_leaf(db: &TermDb, t: TermId) -> bool {
    match db.kind(t) {
        TermKind::BvConst { .. }
        | TermKind::BvAnd(_, _)
        | TermKind::BvOr(_, _)
        | TermKind::BvXor(_, _)
        | TermKind::BvNot(_)
        | TermKind::BvAdd(_, _) => false,
        TermKind::BvShl(_, b) | TermKind::BvLShr(_, b) => {
            !matches!(db.kind(*b), TermKind::BvConst { .. })
        }
        _ => true,
    }
}

/// Extract positive `(= (mod (bv2nat x) 2^k) 0)` alignment hypotheses on Known-Bits leaves from `trail`.
fn extract_align_hyps(db: &TermDb, trail: &[Lit]) -> HashMap<TermId, (u32, Lit)> {
    let mut map: HashMap<TermId, (u32, Lit)> = HashMap::new();
    for &lit in trail {
        if !lit.pos {
            continue;
        }
        let TermKind::Eq(lhs, rhs) = *db.kind(lit.term) else { continue };
        let mod_term = match (db.kind(lhs), db.kind(rhs)) {
            (TermKind::IntMod(_, _), TermKind::IntConst(z)) if z.is_zero() => lhs,
            (TermKind::IntConst(z), TermKind::IntMod(_, _)) if z.is_zero() => rhs,
            _ => continue,
        };
        let TermKind::IntMod(a, b) = *db.kind(mod_term) else { continue };
        let TermKind::Bv2Nat(x) = *db.kind(a) else { continue };
        if !is_kb_leaf(db, x) {
            continue;
        }
        let TermKind::IntConst(p) = db.kind(b) else { continue };
        if let Some(k) = p.is_pow2() {
            if k > 0 && k <= 1024 {
                let replace = map.get(&x).is_none_or(|&(old_k, _)| k > old_k);
                if replace {
                    map.insert(x, (k, lit));
                }
            }
        }
    }
    map
}

enum ConstEval {
    Int(BigInt),
    Bv(u32, BigInt),
    Bool(bool),
}

fn try_eval_const(db: &TermDb, t: TermId) -> Option<ConstEval> {
    match db.kind(t) {
        TermKind::BoolConst(_) | TermKind::IntConst(_) | TermKind::BvConst { .. } => None,
        TermKind::IntAdd(xs) => {
            let mut acc = BigInt::zero();
            for &x in xs {
                let TermKind::IntConst(v) = db.kind(x) else { return None };
                acc = &acc + v;
            }
            Some(ConstEval::Int(acc))
        }
        TermKind::IntSub(a, b) => {
            let (TermKind::IntConst(va), TermKind::IntConst(vb)) = (db.kind(*a), db.kind(*b)) else {
                return None;
            };
            Some(ConstEval::Int(va - vb))
        }
        TermKind::IntNeg(a) => {
            let TermKind::IntConst(va) = db.kind(*a) else { return None };
            Some(ConstEval::Int(-va))
        }
        TermKind::IntMul(xs) => {
            let mut acc = BigInt::one();
            for &x in xs {
                let TermKind::IntConst(v) = db.kind(x) else { return None };
                acc = &acc * v;
            }
            Some(ConstEval::Int(acc))
        }
        TermKind::IntDiv(a, b) => {
            let (TermKind::IntConst(va), TermKind::IntConst(vb)) = (db.kind(*a), db.kind(*b)) else {
                return None;
            };
            if vb.is_zero() {
                return None;
            }
            Some(ConstEval::Int(va.div_rem_euclid(vb).0))
        }
        TermKind::IntMod(a, b) => {
            let (TermKind::IntConst(va), TermKind::IntConst(vb)) = (db.kind(*a), db.kind(*b)) else {
                return None;
            };
            if vb.is_zero() {
                return None;
            }
            Some(ConstEval::Int(va.div_rem_euclid(vb).1))
        }
        TermKind::IntLt(a, b) => {
            let (TermKind::IntConst(va), TermKind::IntConst(vb)) = (db.kind(*a), db.kind(*b)) else {
                return None;
            };
            Some(ConstEval::Bool(va < vb))
        }
        TermKind::IntLe(a, b) => {
            let (TermKind::IntConst(va), TermKind::IntConst(vb)) = (db.kind(*a), db.kind(*b)) else {
                return None;
            };
            Some(ConstEval::Bool(va <= vb))
        }
        TermKind::BvAdd(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            Some(ConstEval::Bv(*w, (va + vb).mod_pow2(*w)))
        }
        TermKind::BvSub(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            Some(ConstEval::Bv(*w, (va - vb).mod_pow2(*w)))
        }
        TermKind::BvNeg(a) => {
            let TermKind::BvConst { width: w, val: va } = db.kind(*a) else { return None };
            Some(ConstEval::Bv(*w, (-va).mod_pow2(*w)))
        }
        TermKind::BvMul(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            Some(ConstEval::Bv(*w, (va * vb).mod_pow2(*w)))
        }
        TermKind::BvUDiv(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            let ua = va.mod_pow2(*w);
            let ub = vb.mod_pow2(*w);
            let res = if ub.is_zero() {
                BigInt::mask(*w)
            } else {
                BigInt::div_rem_unsigned(&ua, &ub).0.mod_pow2(*w)
            };
            Some(ConstEval::Bv(*w, res))
        }
        TermKind::BvURem(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            let ua = va.mod_pow2(*w);
            let ub = vb.mod_pow2(*w);
            let res = if ub.is_zero() {
                ua
            } else {
                BigInt::div_rem_unsigned(&ua, &ub).1.mod_pow2(*w)
            };
            Some(ConstEval::Bv(*w, res))
        }
        TermKind::BvAnd(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            Some(ConstEval::Bv(*w, va.bitand(vb).mod_pow2(*w)))
        }
        TermKind::BvOr(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            Some(ConstEval::Bv(*w, va.bitor(vb).mod_pow2(*w)))
        }
        TermKind::BvXor(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            Some(ConstEval::Bv(*w, va.bitxor(vb).mod_pow2(*w)))
        }
        TermKind::BvNot(a) => {
            let TermKind::BvConst { width: w, val: va } = db.kind(*a) else { return None };
            Some(ConstEval::Bv(*w, BigInt::mask(*w).bitxor(&va.mod_pow2(*w))))
        }
        TermKind::BvShl(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            let res = match vb.to_u64() {
                Some(k) if k < *w as u64 => va.shl(k as u32).mod_pow2(*w),
                _ => BigInt::zero(),
            };
            Some(ConstEval::Bv(*w, res))
        }
        TermKind::BvLShr(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            let res = match vb.to_u64() {
                Some(k) if k < *w as u64 => va.mod_pow2(*w).shr(k as u32),
                _ => BigInt::zero(),
            };
            Some(ConstEval::Bv(*w, res))
        }
        TermKind::BvAShr(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            let u = va.mod_pow2(*w);
            let neg = *w > 0 && u.test_bit(*w - 1);
            let res = match vb.to_u64() {
                Some(k) if k < *w as u64 => {
                    let s = k as u32;
                    let shifted = u.shr(s);
                    if neg && s > 0 {
                        shifted.bitor(&BigInt::mask(s).shl(*w - s))
                    } else {
                        shifted
                    }
                }
                _ => {
                    if neg {
                        BigInt::mask(*w)
                    } else {
                        BigInt::zero()
                    }
                }
            };
            Some(ConstEval::Bv(*w, res))
        }
        TermKind::BvConcat(a, b) => {
            let (
                TermKind::BvConst { width: wa, val: va },
                TermKind::BvConst { width: wb, val: vb },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            Some(ConstEval::Bv(wa + wb, va.mod_pow2(*wa).shl(*wb).bitor(&vb.mod_pow2(*wb))))
        }
        TermKind::BvExtract { hi, lo, x } => {
            let TermKind::BvConst { val: vx, .. } = db.kind(*x) else { return None };
            let out_w = hi - lo + 1;
            Some(ConstEval::Bv(out_w, vx.shr(*lo).mod_pow2(out_w)))
        }
        TermKind::BvZeroExt { k, x } => {
            let TermKind::BvConst { width: wx, val: vx } = db.kind(*x) else { return None };
            Some(ConstEval::Bv(wx + k, vx.mod_pow2(*wx)))
        }
        TermKind::BvSignExt { k, x } => {
            let TermKind::BvConst { width: wx, val: vx } = db.kind(*x) else { return None };
            let u = vx.mod_pow2(*wx);
            let res = if *wx > 0 && *k > 0 && u.test_bit(*wx - 1) {
                u.bitor(&BigInt::mask(*k).shl(*wx))
            } else {
                u
            };
            Some(ConstEval::Bv(wx + k, res))
        }
        TermKind::BvRotL { r, x } => {
            let TermKind::BvConst { width: w, val: vx } = db.kind(*x) else { return None };
            if *w == 0 {
                return Some(ConstEval::Bv(0, BigInt::zero()));
            }
            let u = vx.mod_pow2(*w);
            let s = r % w;
            let res = if s == 0 { u } else { u.shl(s).mod_pow2(*w).bitor(&u.shr(*w - s)) };
            Some(ConstEval::Bv(*w, res))
        }
        TermKind::BvRotR { r, x } => {
            let TermKind::BvConst { width: w, val: vx } = db.kind(*x) else { return None };
            if *w == 0 {
                return Some(ConstEval::Bv(0, BigInt::zero()));
            }
            let u = vx.mod_pow2(*w);
            let s = r % w;
            let res = if s == 0 { u } else { u.shr(s).bitor(&u.shl(*w - s).mod_pow2(*w)) };
            Some(ConstEval::Bv(*w, res))
        }
        TermKind::Int2Bv { width, x } => {
            let TermKind::IntConst(vx) = db.kind(*x) else { return None };
            Some(ConstEval::Bv(*width, vx.mod_pow2(*width)))
        }
        TermKind::BvULt(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            Some(ConstEval::Bool(va.mod_pow2(*w) < vb.mod_pow2(*w)))
        }
        TermKind::BvULe(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            Some(ConstEval::Bool(va.mod_pow2(*w) <= vb.mod_pow2(*w)))
        }
        TermKind::BvSLt(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            Some(ConstEval::Bool(va.to_signed(*w) < vb.to_signed(*w)))
        }
        TermKind::BvSLe(a, b) => {
            let (
                TermKind::BvConst { width: w, val: va },
                TermKind::BvConst { val: vb, .. },
            ) = (db.kind(*a), db.kind(*b))
            else {
                return None;
            };
            Some(ConstEval::Bool(va.to_signed(*w) <= vb.to_signed(*w)))
        }
        TermKind::Eq(a, b) => match (db.kind(*a), db.kind(*b)) {
            (TermKind::IntConst(va), TermKind::IntConst(vb)) => Some(ConstEval::Bool(va == vb)),
            (
                TermKind::BvConst { width: wa, val: va },
                TermKind::BvConst { width: wb, val: vb },
            ) => Some(ConstEval::Bool(wa == wb && va.mod_pow2(*wa) == vb.mod_pow2(*wb))),
            (TermKind::BoolConst(va), TermKind::BoolConst(vb)) => Some(ConstEval::Bool(va == vb)),
            _ => None,
        },
        _ => None,
    }
}

fn bv_const_pow2(db: &TermDb, id: TermId) -> Option<(u32, u32)> {
    if let TermKind::BvConst { width, val } = db.kind(id) {
        if let Some(k) = val.mod_pow2(*width).is_pow2() {
            if k < *width {
                return Some((*width, k));
            }
        }
    }
    None
}

fn emit_bvor_pow2_split(
    db: &mut TermDb,
    or_t: TermId,
    x: TermId,
    w: u32,
    k: u32,
    emitted: &mut HashSet<String>,
    proof: &mut ProofLog,
    out: &mut Vec<(Vec<Lit>, StepId)>,
) {
    if w == 0 {
        return;
    }
    let key = format!("bvor_pow2_split:{}", or_t.0);
    if !emitted.insert(key) {
        return;
    }
    let or_nat = db.mk_bv2nat(or_t);
    let x_nat = db.mk_bv2nat(x);
    let pow_k_val = BigInt::pow2(k);
    let pow_k = db.mk_int(pow_k_val.clone());
    let sum_t = db.mk(TermKind::IntAdd(vec![x_nat, pow_k]));
    let eq_plus = db.mk_eq(or_nat, sum_t);
    let eq_same = db.mk_eq(or_nat, x_nat);

    let bit_zero = if k == w - 1 {
        db.mk_int_lt(x_nat, pow_k)
    } else {
        let two_val = BigInt::from_u64(2);
        let two = db.mk_int(two_val.clone());
        let zero = db.mk_int(BigInt::zero());
        let div_t = if k == 0 {
            x_nat
        } else {
            let d = db.mk(TermKind::IntDiv(x_nat, pow_k));
            emit_euclid(db, x_nat, &pow_k_val, emitted, proof, out);
            d
        };
        let mod_t = db.mk(TermKind::IntMod(div_t, two));
        emit_euclid(db, div_t, &two_val, emitted, proof, out);
        db.mk_eq(mod_t, zero)
    };

    let rule = ProofRule::BvRewrite { rule: BvRewriteRule::BvOrPow2Split, term: or_t };
    let c1 = vec![Lit::neg(bit_zero), Lit::pos(eq_plus)];
    let s1 = proof.add(c1.clone(), rule.clone());
    out.push((c1, s1));
    let c2 = vec![Lit::pos(bit_zero), Lit::pos(eq_same)];
    let s2 = proof.add(c2.clone(), rule);
    out.push((c2, s2));
}

/// Generate word-level BV lemmas, direct identity refutations, constant folding,
/// and lazy `bv2nat` Int-blasting clauses for the current CDCL(T) `trail`.
pub fn bv_word_lemmas(
    db: &mut TermDb,
    trail: &[Lit],
    emitted: &mut HashSet<String>,
    proof: &mut ProofLog,
) -> Vec<(Vec<Lit>, StepId)> {
    let mut out: Vec<(Vec<Lit>, StepId)> = Vec::new();

    // ------------------------------------------------------------------------
    // A. Direct word-level equality / contradiction checks on `trail`
    // ------------------------------------------------------------------------
    for &lit in trail {
        if lit.pos {
            continue;
        }
        if let TermKind::Eq(a, b) = *db.kind(lit.term) {
            if let Some(w) = db.bv_width(a) {
                if check_mod_lin(db, a, b, w) {
                    emit_one(
                        format!("modlin:{}", lit.term.0),
                        vec![Lit::pos(lit.term)],
                        ProofRule::ModLin { lhs: a, rhs: b, width: w },
                        emitted,
                        proof,
                        &mut out,
                    );
                } else if check_bitwise_eq(db, a, b, w) {
                    emit_one(
                        format!("bitwise:{}", lit.term.0),
                        vec![Lit::pos(lit.term)],
                        ProofRule::BitwiseEq { lhs: a, rhs: b, width: w },
                        emitted,
                        proof,
                        &mut out,
                    );
                } else if check_bit_slice(db, a, b, w) {
                    emit_one(
                        format!("bitslice:{}", lit.term.0),
                        vec![Lit::pos(lit.term)],
                        ProofRule::BitSlice { lhs: a, rhs: b, width: w },
                        emitted,
                        proof,
                        &mut out,
                    );
                }
            }
        }
    }
    if !out.is_empty() {
        return out;
    }

    let subterms = collect_subterms(db, trail);
    let align_map = extract_align_hyps(db, trail);
    let kb_env: HashMap<TermId, KnownBits> =
        align_map.iter().map(|(&x, &(k, _))| (x, KnownBits::from_align_pow2(k))).collect();

    // Track which terms appear inside `Bv2Nat(...)` and which `BvOr` terms fired `KnownBitsDisjoint`.
    let mut bv2nat_args: HashSet<TermId> = HashSet::new();
    let mut disjoint_or_terms: HashSet<TermId> = HashSet::new();
    for &t in &subterms {
        if let TermKind::Bv2Nat(x) = *db.kind(t) {
            bv2nat_args.insert(x);
        }
    }

    for &t in &subterms {
        match *db.kind(t) {
            TermKind::BvOr(a, b) => {
                let Some(w) = db.bv_width(t) else { continue };
                let mut used = HashSet::new();
                let kb_a = eval_kb_tracked(db, w, &kb_env, a, &mut used);
                let kb_b = eval_kb_tracked(db, w, &kb_env, b, &mut used);
                let mut disjoint_fired = false;
                if kb_disjoint(w, &kb_a, &kb_b) {
                    let mut used_sorted: Vec<TermId> = used.into_iter().collect();
                    used_sorted.sort_unstable();
                    let mut align_hyps = Vec::with_capacity(used_sorted.len());
                    let mut clause = Vec::with_capacity(used_sorted.len() + 1);
                    for u in &used_sorted {
                        if let Some(&(k, hyp_lit)) = align_map.get(u) {
                            align_hyps.push((*u, k, hyp_lit));
                            clause.push(hyp_lit.invert());
                        }
                    }
                    let add_t = db.mk(TermKind::BvAdd(a, b));
                    let eq_t = db.mk_eq(t, add_t);
                    clause.push(Lit::pos(eq_t));
                    let key = format!("kb_disjoint:{}:{:?}", t.0, used_sorted);
                    emit_one(
                        key,
                        clause,
                        ProofRule::KnownBitsDisjoint {
                            or_term: t,
                            add_term: add_t,
                            width: w,
                            align_hyps,
                        },
                        emitted,
                        proof,
                        &mut out,
                    );
                    disjoint_fired = true;
                    disjoint_or_terms.insert(t);
                }

                // Single-bit OR split (`BvOrPow2Split`) when `Bv2Nat(or_t)` is active.
                if !disjoint_fired && bv2nat_args.contains(&t) {
                    let pow_split = if let Some((_, k)) = bv_const_pow2(db, b) {
                        Some((a, k))
                    } else if let Some((_, k)) = bv_const_pow2(db, a) {
                        Some((b, k))
                    } else {
                        None
                    };
                    if let Some((x, k)) = pow_split {
                        emit_bvor_pow2_split(db, t, x, w, k, emitted, proof, &mut out);
                    }
                }
            }
            TermKind::BvAdd(lhs, rhs) => {
                // Detect `(bvadd (bvand x y) (bvor x y))` / `(bvadd (bvor x y) (bvand x y))`.
                let pair = match (db.kind(lhs), db.kind(rhs)) {
                    (TermKind::BvAnd(x1, y1), TermKind::BvOr(x2, y2))
                    | (TermKind::BvOr(x1, y1), TermKind::BvAnd(x2, y2))
                        if (x1 == x2 && y1 == y2) || (x1 == y2 && y1 == x2) =>
                    {
                        Some((*x1, *y1))
                    }
                    _ => None,
                };
                if let Some((x, y)) = pair {
                    let key = format!("and_add_or:{}", t.0);
                    if !emitted.contains(&key) {
                        let rhs_add = db.mk(TermKind::BvAdd(x, y));
                        let eq_t = db.mk_eq(t, rhs_add);
                        emit_one(
                            key,
                            vec![Lit::pos(eq_t)],
                            ProofRule::BvRewrite { rule: BvRewriteRule::AndAddOr, term: t },
                            emitted,
                            proof,
                            &mut out,
                        );
                    }
                }
            }
            _ => {}
        }

        // Known-bits constant determination (`KnownBitsLeaf`) for non-constant BV ops.
        if !matches!(db.kind(t), TermKind::BvConst { .. }) && !kb_env.is_empty() {
            if let Some(w) = db.bv_width(t) {
                if w > 0 {
                    let mut used = HashSet::new();
                    let kb = eval_kb_tracked(db, w, &kb_env, t, &mut used);
                    if !used.is_empty() {
                        if let Some(c_val) = kb.is_const(w) {
                            let mut used_sorted: Vec<TermId> = used.into_iter().collect();
                            used_sorted.sort_unstable();
                            let key = format!("kb_const:{}:{:?}", t.0, used_sorted);
                            if !emitted.contains(&key) {
                                let mut align_hyps = Vec::with_capacity(used_sorted.len());
                                let mut clause = Vec::with_capacity(used_sorted.len() + 1);
                                for u in &used_sorted {
                                    if let Some(&(k, hyp_lit)) = align_map.get(u) {
                                        align_hyps.push((*u, k, hyp_lit));
                                        clause.push(hyp_lit.invert());
                                    }
                                }
                                let c_id = db.mk_bv(w, c_val);
                                let eq_t = db.mk_eq(t, c_id);
                                clause.push(Lit::pos(eq_t));
                                emit_one(
                                    key,
                                    clause,
                                    ProofRule::KnownBitsLeaf { term: t, width: w, align_hyps },
                                    emitted,
                                    proof,
                                    &mut out,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------------
    // B. Constant folding (`EvalConst`)
    // ------------------------------------------------------------------------
    for &t in &subterms {
        if let Some(val) = try_eval_const(db, t) {
            let key = format!("eval_const:{}", t.0);
            if !emitted.contains(&key) {
                let lit = match val {
                    ConstEval::Int(v) => {
                        let c = db.mk_int(v);
                        Lit::pos(db.mk_eq(t, c))
                    }
                    ConstEval::Bv(w, v) => {
                        let c = db.mk_bv(w, v);
                        Lit::pos(db.mk_eq(t, c))
                    }
                    ConstEval::Bool(b) => {
                        if b {
                            Lit::pos(t)
                        } else {
                            Lit::neg(t)
                        }
                    }
                };
                emit_one(
                    key,
                    vec![lit],
                    ProofRule::BvRewrite { rule: BvRewriteRule::EvalConst, term: t },
                    emitted,
                    proof,
                    &mut out,
                );
            }
        }
    }

    // ------------------------------------------------------------------------
    // C. Lazy Int-Blasting
    // ------------------------------------------------------------------------
    // 1. Euclidean division / modulo axioms for all constant positive divisors.
    for &t in &subterms {
        match *db.kind(t) {
            TermKind::IntDiv(a, b) | TermKind::IntMod(a, b) => {
                if let TermKind::IntConst(k) = db.kind(b).clone() {
                    if k.is_pos() {
                        emit_euclid(db, a, &k, emitted, proof, &mut out);
                    }
                }
            }
            _ => {}
        }
    }

    // 2. Collect BV terms participating in `Bv2Nat`, `Int2Bv`, BV comparisons, or BV arithmetic.
    let mut bv_worklist: Vec<TermId> = Vec::new();
    let mut bv_seen: HashSet<TermId> = HashSet::new();
    let push_bv = |id: TermId, wl: &mut Vec<TermId>, seen: &mut HashSet<TermId>| {
        if seen.insert(id) {
            wl.push(id);
        }
    };

    let mut has_int_or_bv_arith = !bv2nat_args.is_empty();
    for &t in &subterms {
        match *db.kind(t) {
            TermKind::Bv2Nat(x) => {
                has_int_or_bv_arith = true;
                push_bv(x, &mut bv_worklist, &mut bv_seen);
            }
            TermKind::Int2Bv { .. } => {
                has_int_or_bv_arith = true;
                push_bv(t, &mut bv_worklist, &mut bv_seen);
            }
            TermKind::BvULt(a, b)
            | TermKind::BvULe(a, b)
            | TermKind::BvSLt(a, b)
            | TermKind::BvSLe(a, b) => {
                has_int_or_bv_arith = true;
                push_bv(a, &mut bv_worklist, &mut bv_seen);
                push_bv(b, &mut bv_worklist, &mut bv_seen);
            }
            TermKind::BvAdd(_, _)
            | TermKind::BvSub(_, _)
            | TermKind::BvNeg(_) => {
                has_int_or_bv_arith = true;
                push_bv(t, &mut bv_worklist, &mut bv_seen);
            }
            TermKind::IntConst(_)
            | TermKind::IntAdd(_)
            | TermKind::IntSub(_, _)
            | TermKind::IntNeg(_)
            | TermKind::IntMul(_)
            | TermKind::IntDiv(_, _)
            | TermKind::IntMod(_, _)
            | TermKind::IntLt(_, _)
            | TermKind::IntLe(_, _) => {
                has_int_or_bv_arith = true;
            }
            _ => {}
        }
    }

    // Bridge BV equalities on the trail when Int-blasting is active.
    if has_int_or_bv_arith && !bv_worklist.is_empty() {
        for &lit in trail {
            if let TermKind::Eq(a, b) = *db.kind(lit.term) {
                if db.bv_width(a).is_some() {
                    push_bv(a, &mut bv_worklist, &mut bv_seen);
                    push_bv(b, &mut bv_worklist, &mut bv_seen);
                    let key = format!("bv_eq_bridge:{}", lit.term.0);
                    if emitted.insert(key) {
                        let a_nat = db.mk_bv2nat(a);
                        let b_nat = db.mk_bv2nat(b);
                        let eq_nat = db.mk_eq(a_nat, b_nat);
                        let rule = ProofRule::BvRewrite {
                            rule: BvRewriteRule::BvEqBridge,
                            term: lit.term,
                        };
                        let c1 = vec![Lit::neg(lit.term), Lit::pos(eq_nat)];
                        let s1 = proof.add(c1.clone(), rule.clone());
                        out.push((c1, s1));
                        let c2 = vec![Lit::pos(lit.term), Lit::neg(eq_nat)];
                        let s2 = proof.add(c2.clone(), rule);
                        out.push((c2, s2));
                    }
                }
            }
        }
    }

    // Bridge BV comparisons on the trail (`BvCmpBridge`).
    for &lit in trail {
        match *db.kind(lit.term) {
            TermKind::BvULt(a, b) => {
                push_bv(a, &mut bv_worklist, &mut bv_seen);
                push_bv(b, &mut bv_worklist, &mut bv_seen);
                let key = format!("bv_cmp:{}", lit.term.0);
                if emitted.insert(key) {
                    let a_nat = db.mk_bv2nat(a);
                    let b_nat = db.mk_bv2nat(b);
                    let int_lt = db.mk_int_lt(a_nat, b_nat);
                    let rule = ProofRule::BvRewrite {
                        rule: BvRewriteRule::BvCmpBridge,
                        term: lit.term,
                    };
                    for cl in [
                        vec![Lit::neg(lit.term), Lit::pos(int_lt)],
                        vec![Lit::pos(lit.term), Lit::neg(int_lt)],
                    ] {
                        let s = proof.add(cl.clone(), rule.clone());
                        out.push((cl, s));
                    }
                }
            }
            TermKind::BvULe(a, b) => {
                push_bv(a, &mut bv_worklist, &mut bv_seen);
                push_bv(b, &mut bv_worklist, &mut bv_seen);
                let key = format!("bv_cmp:{}", lit.term.0);
                if emitted.insert(key) {
                    let a_nat = db.mk_bv2nat(a);
                    let b_nat = db.mk_bv2nat(b);
                    let int_le = db.mk_int_le(a_nat, b_nat);
                    let rule = ProofRule::BvRewrite {
                        rule: BvRewriteRule::BvCmpBridge,
                        term: lit.term,
                    };
                    for cl in [
                        vec![Lit::neg(lit.term), Lit::pos(int_le)],
                        vec![Lit::pos(lit.term), Lit::neg(int_le)],
                    ] {
                        let s = proof.add(cl.clone(), rule.clone());
                        out.push((cl, s));
                    }
                }
            }
            TermKind::BvSLt(a, b) | TermKind::BvSLe(a, b) => {
                let is_lt = matches!(db.kind(lit.term), TermKind::BvSLt(_, _));
                let Some(w) = db.bv_width(a) else { continue };
                if w == 0 {
                    continue;
                }
                push_bv(a, &mut bv_worklist, &mut bv_seen);
                push_bv(b, &mut bv_worklist, &mut bv_seen);
                let key = format!("bv_cmp:{}", lit.term.0);
                if emitted.insert(key) {
                    let a_nat = db.mk_bv2nat(a);
                    let b_nat = db.mk_bv2nat(b);
                    let half = db.mk_int(BigInt::pow2(w - 1));
                    let a_neg = db.mk_int_le(half, a_nat);
                    let b_neg = db.mk_int_le(half, b_nat);
                    let int_cmp = if is_lt {
                        db.mk_int_lt(a_nat, b_nat)
                    } else {
                        db.mk_int_le(a_nat, b_nat)
                    };
                    let rule = ProofRule::BvRewrite {
                        rule: BvRewriteRule::BvCmpBridge,
                        term: lit.term,
                    };
                    let clauses = [
                        // a < 0, b >= 0 => a <s b (and a <=s b)
                        vec![Lit::neg(a_neg), Lit::pos(b_neg), Lit::pos(lit.term)],
                        // a >= 0, b < 0 => !(a <s b) (and !(a <=s b))
                        vec![Lit::pos(a_neg), Lit::neg(b_neg), Lit::neg(lit.term)],
                        // both negative: signed cmp <-> unsigned cmp
                        vec![Lit::neg(a_neg), Lit::neg(b_neg), Lit::neg(lit.term), Lit::pos(int_cmp)],
                        vec![Lit::neg(a_neg), Lit::neg(b_neg), Lit::pos(lit.term), Lit::neg(int_cmp)],
                        // both non-negative: signed cmp <-> unsigned cmp
                        vec![Lit::pos(a_neg), Lit::pos(b_neg), Lit::neg(lit.term), Lit::pos(int_cmp)],
                        vec![Lit::pos(a_neg), Lit::pos(b_neg), Lit::pos(lit.term), Lit::neg(int_cmp)],
                    ];
                    for cl in clauses {
                        let s = proof.add(cl.clone(), rule.clone());
                        out.push((cl, s));
                    }
                }
            }
            _ => {}
        }
    }

    // 3. Process the BV Int-blasting worklist, expanding downward through BV operators.
    let mut idx = 0;
    while idx < bv_worklist.len() {
        let t = bv_worklist[idx];
        idx += 1;
        let Some(w) = db.bv_width(t) else { continue };
        let kind = db.kind(t).clone();

        // Range axiom (skip for constants, which get exact `Bv2NatConst`).
        if !matches!(kind, TermKind::BvConst { .. }) {
            let key = format!("bv2nat_range:{}", t.0);
            if emitted.insert(key) {
                let t_nat = db.mk_bv2nat(t);
                let zero = db.mk_int(BigInt::zero());
                let max_v = db.mk_int(BigInt::mask(w));
                let lo = db.mk_int_le(zero, t_nat);
                let hi = db.mk_int_le(t_nat, max_v);
                let rule = ProofRule::BvRewrite { rule: BvRewriteRule::Bv2NatRange, term: t };
                for cl in [vec![Lit::pos(lo)], vec![Lit::pos(hi)]] {
                    let s = proof.add(cl.clone(), rule.clone());
                    out.push((cl, s));
                }
            }
        }

        match kind {
            TermKind::BvConst { width, val } => {
                let key = format!("bv2nat_const:{}", t.0);
                if !emitted.contains(&key) {
                    let t_nat = db.mk_bv2nat(t);
                    let c = db.mk_int(val.mod_pow2(width));
                    let eq = db.mk_eq(t_nat, c);
                    emit_one(
                        key,
                        vec![Lit::pos(eq)],
                        ProofRule::BvRewrite { rule: BvRewriteRule::Bv2NatConst, term: t },
                        emitted,
                        proof,
                        &mut out,
                    );
                }
            }
            TermKind::BvAdd(a, b) => {
                push_bv(a, &mut bv_worklist, &mut bv_seen);
                push_bv(b, &mut bv_worklist, &mut bv_seen);
                let key = format!("bv2nat_add:{}", t.0);
                if emitted.insert(key) {
                    let t_nat = db.mk_bv2nat(t);
                    let a_nat = db.mk_bv2nat(a);
                    let b_nat = db.mk_bv2nat(b);
                    let pow_w = db.mk_int(BigInt::pow2(w));
                    let sum = db.mk(TermKind::IntAdd(vec![a_nat, b_nat]));
                    let nowrap = db.mk_int_lt(sum, pow_w);
                    let wrapped = db.mk(TermKind::IntSub(sum, pow_w));
                    let eq_nowrap = db.mk_eq(t_nat, sum);
                    let eq_wrap = db.mk_eq(t_nat, wrapped);
                    let rule = ProofRule::BvRewrite {
                        rule: BvRewriteRule::Bv2NatAddSplit,
                        term: t,
                    };
                    for cl in [
                        vec![Lit::neg(nowrap), Lit::pos(eq_nowrap)],
                        vec![Lit::pos(nowrap), Lit::pos(eq_wrap)],
                    ] {
                        let s = proof.add(cl.clone(), rule.clone());
                        out.push((cl, s));
                    }
                }
            }
            TermKind::BvSub(a, b) => {
                push_bv(a, &mut bv_worklist, &mut bv_seen);
                push_bv(b, &mut bv_worklist, &mut bv_seen);
                let key = format!("bv2nat_sub:{}", t.0);
                if emitted.insert(key) {
                    let t_nat = db.mk_bv2nat(t);
                    let a_nat = db.mk_bv2nat(a);
                    let b_nat = db.mk_bv2nat(b);
                    let pow_w = db.mk_int(BigInt::pow2(w));
                    let noborrow = db.mk_int_le(b_nat, a_nat);
                    let diff = db.mk(TermKind::IntSub(a_nat, b_nat));
                    let a_plus = db.mk(TermKind::IntAdd(vec![a_nat, pow_w]));
                    let borrow_diff = db.mk(TermKind::IntSub(a_plus, b_nat));
                    let eq_noborrow = db.mk_eq(t_nat, diff);
                    let eq_borrow = db.mk_eq(t_nat, borrow_diff);
                    let rule = ProofRule::BvRewrite {
                        rule: BvRewriteRule::Bv2NatSubSplit,
                        term: t,
                    };
                    for cl in [
                        vec![Lit::neg(noborrow), Lit::pos(eq_noborrow)],
                        vec![Lit::pos(noborrow), Lit::pos(eq_borrow)],
                    ] {
                        let s = proof.add(cl.clone(), rule.clone());
                        out.push((cl, s));
                    }
                }
            }
            TermKind::BvNeg(a) => {
                push_bv(a, &mut bv_worklist, &mut bv_seen);
                let key = format!("bv2nat_neg:{}", t.0);
                if emitted.insert(key) {
                    let t_nat = db.mk_bv2nat(t);
                    let a_nat = db.mk_bv2nat(a);
                    let zero = db.mk_int(BigInt::zero());
                    let pow_w = db.mk_int(BigInt::pow2(w));
                    let is_zero = db.mk_eq(a_nat, zero);
                    let eq_zero = db.mk_eq(t_nat, zero);
                    let sub_t = db.mk(TermKind::IntSub(pow_w, a_nat));
                    let eq_nz = db.mk_eq(t_nat, sub_t);
                    let rule = ProofRule::BvRewrite {
                        rule: BvRewriteRule::Bv2NatNegSplit,
                        term: t,
                    };
                    for cl in [
                        vec![Lit::neg(is_zero), Lit::pos(eq_zero)],
                        vec![Lit::pos(is_zero), Lit::pos(eq_nz)],
                    ] {
                        let s = proof.add(cl.clone(), rule.clone());
                        out.push((cl, s));
                    }
                }
            }
            TermKind::BvZeroExt { x, .. } => {
                push_bv(x, &mut bv_worklist, &mut bv_seen);
                let key = format!("bv2nat_zext:{}", t.0);
                if !emitted.contains(&key) {
                    let t_nat = db.mk_bv2nat(t);
                    let x_nat = db.mk_bv2nat(x);
                    let eq = db.mk_eq(t_nat, x_nat);
                    emit_one(
                        key,
                        vec![Lit::pos(eq)],
                        ProofRule::BvRewrite { rule: BvRewriteRule::Bv2NatZeroExt, term: t },
                        emitted,
                        proof,
                        &mut out,
                    );
                }
            }
            TermKind::BvSignExt { k, x } => {
                push_bv(x, &mut bv_worklist, &mut bv_seen);
                if let Some(wx) = db.bv_width(x) {
                    if wx > 0 {
                        let key = format!("bv2nat_sext:{}", t.0);
                        if emitted.insert(key) {
                            let t_nat = db.mk_bv2nat(t);
                            let x_nat = db.mk_bv2nat(x);
                            let half = db.mk_int(BigInt::pow2(wx - 1));
                            let nonneg = db.mk_int_lt(x_nat, half);
                            let offset_val = &BigInt::pow2(wx + k) - &BigInt::pow2(wx);
                            let offset = db.mk_int(offset_val);
                            let neg_val = db.mk(TermKind::IntAdd(vec![x_nat, offset]));
                            let eq_nonneg = db.mk_eq(t_nat, x_nat);
                            let eq_neg = db.mk_eq(t_nat, neg_val);
                            let rule = ProofRule::BvRewrite {
                                rule: BvRewriteRule::Bv2NatSignExtSplit,
                                term: t,
                            };
                            for cl in [
                                vec![Lit::neg(nonneg), Lit::pos(eq_nonneg)],
                                vec![Lit::pos(nonneg), Lit::pos(eq_neg)],
                            ] {
                                let s = proof.add(cl.clone(), rule.clone());
                                out.push((cl, s));
                            }
                        }
                    }
                }
            }
            TermKind::BvExtract { hi, lo, x } => {
                push_bv(x, &mut bv_worklist, &mut bv_seen);
                let out_w = hi - lo + 1;
                let pow_out_val = BigInt::pow2(out_w);
                if lo == 0 {
                    let key = format!("bv2nat_extlo:{}", t.0);
                    if !emitted.contains(&key) {
                        let t_nat = db.mk_bv2nat(t);
                        let x_nat = db.mk_bv2nat(x);
                        let pow_out = db.mk_int(pow_out_val.clone());
                        let mod_t = db.mk(TermKind::IntMod(x_nat, pow_out));
                        let eq = db.mk_eq(t_nat, mod_t);
                        emit_one(
                            key,
                            vec![Lit::pos(eq)],
                            ProofRule::BvRewrite {
                                rule: BvRewriteRule::Bv2NatExtractLo,
                                term: t,
                            },
                            emitted,
                            proof,
                            &mut out,
                        );
                        emit_euclid(db, x_nat, &pow_out_val, emitted, proof, &mut out);
                    }
                } else {
                    let key = format!("bv2nat_ext:{}", t.0);
                    if !emitted.contains(&key) {
                        let t_nat = db.mk_bv2nat(t);
                        let x_nat = db.mk_bv2nat(x);
                        let pow_lo_val = BigInt::pow2(lo);
                        let pow_lo = db.mk_int(pow_lo_val.clone());
                        let pow_out = db.mk_int(pow_out_val.clone());
                        let div_t = db.mk(TermKind::IntDiv(x_nat, pow_lo));
                        let mod_t = db.mk(TermKind::IntMod(div_t, pow_out));
                        let eq = db.mk_eq(t_nat, mod_t);
                        emit_one(
                            key,
                            vec![Lit::pos(eq)],
                            ProofRule::BvRewrite { rule: BvRewriteRule::Bv2NatExtract, term: t },
                            emitted,
                            proof,
                            &mut out,
                        );
                        emit_euclid(db, x_nat, &pow_lo_val, emitted, proof, &mut out);
                        emit_euclid(db, div_t, &pow_out_val, emitted, proof, &mut out);
                    }
                }
            }
            TermKind::BvConcat(a, b) => {
                push_bv(a, &mut bv_worklist, &mut bv_seen);
                push_bv(b, &mut bv_worklist, &mut bv_seen);
                if let Some(wb) = db.bv_width(b) {
                    let key = format!("bv2nat_concat:{}", t.0);
                    if !emitted.contains(&key) {
                        let t_nat = db.mk_bv2nat(t);
                        let a_nat = db.mk_bv2nat(a);
                        let b_nat = db.mk_bv2nat(b);
                        let pow_wb = db.mk_int(BigInt::pow2(wb));
                        let scaled = db.mk(TermKind::IntMul(vec![pow_wb, a_nat]));
                        let sum = db.mk(TermKind::IntAdd(vec![scaled, b_nat]));
                        let eq = db.mk_eq(t_nat, sum);
                        emit_one(
                            key,
                            vec![Lit::pos(eq)],
                            ProofRule::BvRewrite { rule: BvRewriteRule::Bv2NatConcat, term: t },
                            emitted,
                            proof,
                            &mut out,
                        );
                    }
                }
            }
            TermKind::BvLShr(x, b) => {
                if let Some((_, val)) = eval_const_bv(db, b) {
                    push_bv(x, &mut bv_worklist, &mut bv_seen);
                    let key = format!("bv2nat_lshr:{}", t.0);
                    if !emitted.contains(&key) {
                        let t_nat = db.mk_bv2nat(t);
                        let x_nat = db.mk_bv2nat(x);
                        let rhs = match val.to_u64() {
                            Some(k) if k < w as u64 => {
                                let pow_k_val = BigInt::pow2(k as u32);
                                let pow_k = db.mk_int(pow_k_val.clone());
                                let d = db.mk(TermKind::IntDiv(x_nat, pow_k));
                                emit_euclid(db, x_nat, &pow_k_val, emitted, proof, &mut out);
                                d
                            }
                            _ => db.mk_int(BigInt::zero()),
                        };
                        let eq = db.mk_eq(t_nat, rhs);
                        emit_one(
                            key,
                            vec![Lit::pos(eq)],
                            ProofRule::BvRewrite {
                                rule: BvRewriteRule::Bv2NatLShrConst,
                                term: t,
                            },
                            emitted,
                            proof,
                            &mut out,
                        );
                    }
                }
            }
            TermKind::BvShl(x, b) => {
                if let Some((_, val)) = eval_const_bv(db, b) {
                    push_bv(x, &mut bv_worklist, &mut bv_seen);
                    let key = format!("bv2nat_shl:{}", t.0);
                    if !emitted.contains(&key) {
                        let t_nat = db.mk_bv2nat(t);
                        let x_nat = db.mk_bv2nat(x);
                        let rhs = match val.to_u64() {
                            Some(k) if k < w as u64 => {
                                let pow_k = db.mk_int(BigInt::pow2(k as u32));
                                let pow_w_val = BigInt::pow2(w);
                                let pow_w = db.mk_int(pow_w_val.clone());
                                let mul_t = db.mk(TermKind::IntMul(vec![x_nat, pow_k]));
                                let mod_t = db.mk(TermKind::IntMod(mul_t, pow_w));
                                emit_euclid(db, mul_t, &pow_w_val, emitted, proof, &mut out);
                                mod_t
                            }
                            _ => db.mk_int(BigInt::zero()),
                        };
                        let eq = db.mk_eq(t_nat, rhs);
                        emit_one(
                            key,
                            vec![Lit::pos(eq)],
                            ProofRule::BvRewrite { rule: BvRewriteRule::Bv2NatShlConst, term: t },
                            emitted,
                            proof,
                            &mut out,
                        );
                    }
                }
            }
            TermKind::BvAnd(a, b) => {
                let const_pair = if let Some((width, val)) = eval_const_bv(db, b) {
                    Some((a, width, val))
                } else if let Some((width, val)) = eval_const_bv(db, a) {
                    Some((b, width, val))
                } else {
                    None
                };
                if let Some((x, width, m)) = const_pair {
                    if let Some(k) = (&m + &BigInt::one()).is_pow2() {
                        push_bv(x, &mut bv_worklist, &mut bv_seen);
                        let key = format!("bv2nat_mask:{}", t.0);
                        if !emitted.contains(&key) {
                            let t_nat = db.mk_bv2nat(t);
                            let x_nat = db.mk_bv2nat(x);
                            let pow_k_val = BigInt::pow2(k);
                            let pow_k = db.mk_int(pow_k_val.clone());
                            let mod_t = db.mk(TermKind::IntMod(x_nat, pow_k));
                            let eq = db.mk_eq(t_nat, mod_t);
                            emit_one(
                                key,
                                vec![Lit::pos(eq)],
                                ProofRule::BvRewrite {
                                    rule: BvRewriteRule::Bv2NatMaskPow2,
                                    term: t,
                                },
                                emitted,
                                proof,
                                &mut out,
                            );
                            emit_euclid(db, x_nat, &pow_k_val, emitted, proof, &mut out);
                        }
                    } else {
                        let comp = &BigInt::mask(width) - &m;
                        if let Some(k) = (&comp + &BigInt::one()).is_pow2() {
                            if k > 0 {
                                push_bv(x, &mut bv_worklist, &mut bv_seen);
                                let key = format!("bv2nat_align:{}", t.0);
                                if !emitted.contains(&key) {
                                    let t_nat = db.mk_bv2nat(t);
                                    let x_nat = db.mk_bv2nat(x);
                                    let pow_k_val = BigInt::pow2(k);
                                    let pow_k = db.mk_int(pow_k_val.clone());
                                    let div_t = db.mk(TermKind::IntDiv(x_nat, pow_k));
                                    let mul_t = db.mk(TermKind::IntMul(vec![div_t, pow_k]));
                                    let eq = db.mk_eq(t_nat, mul_t);
                                    emit_one(
                                        key,
                                        vec![Lit::pos(eq)],
                                        ProofRule::BvRewrite {
                                            rule: BvRewriteRule::Bv2NatAlignPow2,
                                            term: t,
                                        },
                                        emitted,
                                        proof,
                                        &mut out,
                                    );
                                    emit_euclid(db, x_nat, &pow_k_val, emitted, proof, &mut out);
                                }
                            }
                        }
                    }
                }
            }
            TermKind::BvNot(x) => {
                push_bv(x, &mut bv_worklist, &mut bv_seen);
                let key = format!("bv2nat_not:{}", t.0);
                if !emitted.contains(&key) {
                    let t_nat = db.mk_bv2nat(t);
                    let x_nat = db.mk_bv2nat(x);
                    let max_v = db.mk_int(BigInt::mask(w));
                    let sub_t = db.mk(TermKind::IntSub(max_v, x_nat));
                    let eq = db.mk_eq(t_nat, sub_t);
                    emit_one(
                        key,
                        vec![Lit::pos(eq)],
                        ProofRule::BvRewrite { rule: BvRewriteRule::Bv2NatNot, term: t },
                        emitted,
                        proof,
                        &mut out,
                    );
                }
            }
            TermKind::BvMul(a, b) => {
                let const_pair = if let Some((width, val)) = eval_const_bv(db, b) {
                    Some((a, width, val))
                } else if let Some((width, val)) = eval_const_bv(db, a) {
                    Some((b, width, val))
                } else {
                    None
                };
                if let Some((x, width, c)) = const_pair {
                    push_bv(x, &mut bv_worklist, &mut bv_seen);
                    let key = format!("bv2nat_mul:{}", t.0);
                    if !emitted.contains(&key) {
                        let t_nat = db.mk_bv2nat(t);
                        let x_nat = db.mk_bv2nat(x);
                        let c_id = db.mk_int(c);
                        let pow_w_val = BigInt::pow2(width);
                        let pow_w = db.mk_int(pow_w_val.clone());
                        let mul_t = db.mk(TermKind::IntMul(vec![x_nat, c_id]));
                        let mod_t = db.mk(TermKind::IntMod(mul_t, pow_w));
                        let eq = db.mk_eq(t_nat, mod_t);
                        emit_one(
                            key,
                            vec![Lit::pos(eq)],
                            ProofRule::BvRewrite { rule: BvRewriteRule::Bv2NatMulConst, term: t },
                            emitted,
                            proof,
                            &mut out,
                        );
                        emit_euclid(db, mul_t, &pow_w_val, emitted, proof, &mut out);
                    }
                }
            }
            TermKind::Int2Bv { width, x } => {
                let key = format!("int2bv_mod:{}", t.0);
                if !emitted.contains(&key) {
                    let t_nat = db.mk_bv2nat(t);
                    let pow_w_val = BigInt::pow2(width);
                    let pow_w = db.mk_int(pow_w_val.clone());
                    let mod_t = db.mk(TermKind::IntMod(x, pow_w));
                    let eq = db.mk_eq(t_nat, mod_t);
                    emit_one(
                        key,
                        vec![Lit::pos(eq)],
                        ProofRule::BvRewrite { rule: BvRewriteRule::Int2BvMod, term: t },
                        emitted,
                        proof,
                        &mut out,
                    );
                    emit_euclid(db, x, &pow_w_val, emitted, proof, &mut out);
                }
            }
            TermKind::BvOr(a, b) => {
                if !disjoint_or_terms.contains(&t) {
                    if let Some((_, k)) = bv_const_pow2(db, b) {
                        push_bv(a, &mut bv_worklist, &mut bv_seen);
                        emit_bvor_pow2_split(db, t, a, w, k, emitted, proof, &mut out);
                    } else if let Some((_, k)) = bv_const_pow2(db, a) {
                        push_bv(b, &mut bv_worklist, &mut bv_seen);
                        emit_bvor_pow2_split(db, t, b, w, k, emitted, proof, &mut out);
                    }
                }
            }
            _ => {}
        }
    }

    // 4. Targeted `IntSplit` lemmas for nested constant-divisor `IntMod`/`IntDiv` terms.
    emit_nested_mod_splits(db, trail, &subterms, emitted, proof, &mut out);

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_bits_add_disjoint() {
        let a = KnownBits::from_align_pow2(3); // low 3 bits are 0
        let b = KnownBits::from_const(64, &BigInt::from_u64(5));
        assert!(kb_disjoint(64, &a, &b));
        let sum = KnownBits::add(64, &a, &b);
        assert!(sum.o.test_bit(0));
        assert!(sum.z.test_bit(1));
        assert!(sum.o.test_bit(2));
    }

    #[test]
    fn extract_align_hyps_only_accepts_kb_leaves() {
        let mut db = TermDb::new();
        let x = db.mk_var("x", Sort::Bv(64));
        let y = db.mk_var("y", Sort::Bv(64));
        let sum = db.mk(TermKind::BvAdd(x, y));
        let p16 = db.mk_int(BigInt::from_u64(16));
        let zero = db.mk_int(BigInt::zero());

        let x_nat = db.mk_bv2nat(x);
        let x_mod = db.mk(TermKind::IntMod(x_nat, p16));
        let x_eq = db.mk_eq(x_mod, zero);

        let sum_nat = db.mk_bv2nat(sum);
        let sum_mod = db.mk(TermKind::IntMod(sum_nat, p16));
        let sum_eq = db.mk_eq(sum_mod, zero);

        let map = extract_align_hyps(&db, &[Lit::pos(x_eq), Lit::pos(sum_eq)]);
        assert_eq!(map.get(&x).map(|&(k, _)| k), Some(4));
        assert!(!map.contains_key(&sum));
    }

    #[test]
    fn mod_lin_and_bitwise_and_slice() {
        let mut db = TermDb::new();
        let x = db.mk_var("x", Sort::Bv(64));
        let y = db.mk_var("y", Sort::Bv(64));
        let c3 = db.mk_bv(64, BigInt::from_u64(3));
        let xx = db.mk(TermKind::BvAdd(x, x));
        let lhs = db.mk(TermKind::BvAdd(x, xx));
        let rhs = db.mk(TermKind::BvMul(c3, x));
        assert!(check_mod_lin(&db, lhs, rhs, 64));

        // De Morgan
        let nx = db.mk(TermKind::BvNot(x));
        let ny = db.mk(TermKind::BvNot(y));
        let xy = db.mk(TermKind::BvAnd(x, y));
        let dm_lhs = db.mk(TermKind::BvNot(xy));
        let dm_rhs = db.mk(TermKind::BvOr(nx, ny));
        assert!(check_bitwise_eq(&db, dm_lhs, dm_rhs, 64));

        // Concat-extract identity
        let hi = db.mk(TermKind::BvExtract { hi: 63, lo: 32, x });
        let lo = db.mk(TermKind::BvExtract { hi: 31, lo: 0, x });
        let cat = db.mk(TermKind::BvConcat(hi, lo));
        assert!(check_bit_slice(&db, cat, x, 64));
    }
}
