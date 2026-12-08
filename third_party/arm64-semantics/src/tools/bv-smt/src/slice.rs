// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Proof-producing byte-slice / read-over-write theory solver (`bv-smt --solve-slice`).
//!
//! Normalizes `readSlice`, `writeSlice`, `append`, `take`, `drop`, and little-endian
//! word/byte conversions against an SMT-LIB2 arithmetic context, emitting an explicit
//! `SliceProof` tree whose rules correspond 1-to-1 to kernel-checked lemmas in
//! `ProofLib/Pure/Bytes.lean`.

use crate::parser::parse_smt2;
use crate::solver::{SolveResult, SolverConfig, solve_problem};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_MS: u64 = 2000;
const PER_QUERY_TIMEOUT_MS: u64 = 200;
const PER_QUERY_MAX_CONFLICTS: u64 = 5000;
const MAX_NORM_DEPTH: usize = 64;

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

/// Byte-list (`List (BitVec 8)`) expression AST for `bv-smt --solve-slice`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum SliceExpr {
    /// Symbolic byte buffer variable with known SMT-LIB2 `Int` length expression.
    Var { id: u32, len: String },
    /// `readSlice base off len`
    ReadSlice { base: Box<SliceExpr>, off: String, len: String },
    /// `writeSlice base off patch`
    WriteSlice { base: Box<SliceExpr>, off: String, patch: Box<SliceExpr> },
    /// `left ++ right`
    Append { left: Box<SliceExpr>, right: Box<SliceExpr> },
    /// `base.take n`
    Take { base: Box<SliceExpr>, n: String },
    /// `base.drop n`
    Drop { base: Box<SliceExpr>, n: String },
    /// `leBytes<width> w_<word_id>` (`width` in `{16, 32, 64, 128}`).
    LeBytes {
        width: u32,
        word_id: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        word_smt: Option<String>,
    },
    /// `leBytes<width> (word<width>OfBytesLE base off)` (`width` in `{16, 32, 64, 128}`).
    WordOfBytes { width: u32, base: Box<SliceExpr>, off: String },
    /// `List.replicate len 0#8`
    RepeatZero { len: String },
    /// Concrete byte literal `[b_0, b_1, ...]`.
    LitBytes { bytes: Vec<u8> },
}

/// JSON request accepted by `bv-smt --solve-slice`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SliceRequest {
    #[serde(default)]
    pub smt_context: String,
    pub lhs: SliceExpr,
    pub rhs: SliceExpr,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

/// Explicit proof tree witnessing `lhs = rhs`, replayable 1-to-1 against `ProofLib/Pure/Bytes.lean`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "rule")]
pub enum SliceProof {
    /// Reflexivity `e = e`.
    Refl,
    /// Transitivity `e1 = e2` and `e2 = e3` => `e1 = e3`.
    Trans { p1: Box<SliceProof>, p2: Box<SliceProof> },
    /// Symmetry `e1 = e2` => `e2 = e1`.
    Symm { p: Box<SliceProof> },
    /// Congruence on `ReadSlice` base.
    CongRead { base_p: Box<SliceProof> },
    /// Congruence on `WriteSlice` base and patch.
    CongWrite { base_p: Box<SliceProof>, patch_p: Box<SliceProof> },
    /// Congruence on `Append` left and right.
    CongAppend { left_p: Box<SliceProof>, right_p: Box<SliceProof> },
    /// `bs.take n = readSlice bs 0 n`.
    TakeToReadSlice,
    /// `bs.drop n = readSlice bs n (bs.length - n)`.
    DropToReadSlice,
    /// `(bs.drop off).take len = readSlice bs off len`.
    DropTakeToReadSlice,
    /// `readSlice (writeSlice base wOff patch) rOff rLen = patch`
    /// when `rOff = wOff`, `rLen = patch.length`, and `wOff + patch.length <= base.length`.
    ReadWriteSame,
    /// `readSlice (writeSlice base wOff patch) rOff rLen = readSlice base rOff rLen`
    /// when `wOff + patch.length <= base.length` and disjoint.
    ReadWriteDisjoint,
    /// `readSlice (writeSlice base wOff patch) rOff rLen = readSlice patch (rOff - wOff) rLen`
    /// when `wOff <= rOff`, `rOff + rLen <= wOff + patch.length`, `wOff + patch.length <= base.length`.
    ReadWriteSub,
    /// `readSlice e rOff rLen = lhs_part ++ rhs_part` by splitting at `k = split_k_smt`
    /// (`0 <= k <= rLen`), proving left with `left_p` and right with `right_p`.
    ReadSplit { split_k_smt: String, left_p: Box<SliceProof>, right_p: Box<SliceProof> },
    /// `readSlice (readSlice bs o1 l1) o2 l2 = readSlice bs (o1 + o2) l2` when `o2 + l2 <= l1`.
    ReadRead,
    /// `readSlice (a ++ b) off len = readSlice a off len` when `off + len <= a.length`.
    ReadAppendLeft,
    /// `readSlice (a ++ b) off len = readSlice b (off - a.length) len` when `a.length <= off`.
    ReadAppendRight,
    /// `readSlice (a ++ b) off len = a.drop off ++ b.take (off + len - a.length)`
    /// when `off <= a.length` and `a.length <= off + len`.
    ReadAppendSpan,
    /// `readSlice bs 0 len = bs` when `rOff = 0` and `rLen = bs.length`.
    ReadFull,
    /// `readSlice bs off 0 = []` when `rLen = 0`.
    ReadZero,
    /// `writeSlice (writeSlice bs o1 p1) o2 p2 = writeSlice bs o2 p2`
    /// when `o1 = o2`, `p1.length = p2.length`, and `o1 + p1.length <= bs.length`.
    WriteWriteSame,
    /// `writeSlice (writeSlice bs o1 p1) o2 p2 = writeSlice bs o1 (p1 ++ p2)`
    /// when `o2 = o1 + p1.length` and `o1 + p1.length + p2.length <= bs.length`.
    WriteWriteAdjacent,
    /// `writeSlice (writeSlice bs o1 p1) o2 p2 = writeSlice (writeSlice bs o2 p2) o1 p1`
    /// when both writes are in bounds and disjoint.
    WriteWriteComm,
    /// `writeSlice bs off (readSlice bs off len) = bs` when `off + len <= bs.length`.
    WriteOfRead,
    /// `leBytes<width> (word<width>OfBytesLE bs off) = readSlice bs off (width / 8)`
    /// when `off + width / 8 <= bs.length`.
    LeBytesWordOfBytes { width: u32 },
    /// `(a ++ b) ++ c = a ++ (b ++ c)`.
    AppendAssoc,
    /// `[] ++ a = a`.
    AppendNilLeft,
    /// `a ++ [] = a`.
    AppendNilRight,
    /// Leaf equality discharged by SMT on index/length/word expressions.
    EqBv,
    /// Leaf equality between equal base expressions (e.g. matching `Var` or zero-byte literal).
    EqBase,
}

/// JSON response emitted by `bv-smt --solve-slice`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum SliceResponse {
    Proved { proof: SliceProof },
    Unknown { reason: String },
}

fn remaining_query_ms(deadline: Instant) -> Option<u64> {
    let now = Instant::now();
    if now >= deadline {
        return None;
    }
    let rem = deadline.saturating_duration_since(now).as_millis() as u64;
    Some(rem.clamp(1, PER_QUERY_TIMEOUT_MS))
}

/// SMT-LIB2 arithmetic oracle with caching and total deadline.
struct SliceOracle<'a> {
    smt_context: &'a str,
    deadline: Instant,
    cache: HashMap<String, bool>,
}

impl<'a> SliceOracle<'a> {
    fn new(smt_context: &'a str, deadline: Instant) -> Self {
        Self { smt_context, deadline, cache: HashMap::new() }
    }

    fn timed_out(&self) -> bool {
        Instant::now() >= self.deadline
    }

    fn check_valid(&mut self, goal_expr: &str) -> bool {
        if let Some(&cached) = self.cache.get(goal_expr) {
            return cached;
        }
        let Some(q_ms) = remaining_query_ms(self.deadline) else {
            return false;
        };
        let mut script = String::with_capacity(self.smt_context.len() + goal_expr.len() + 32);
        script.push_str(self.smt_context);
        script.push_str("\n(assert (not ");
        script.push_str(goal_expr);
        script.push_str("))\n(check-sat)\n");
        let res = match parse_smt2(&script) {
            Ok(mut prob) => {
                let cfg = SolverConfig {
                    max_conflicts: PER_QUERY_MAX_CONFLICTS,
                    timeout_ms: Some(q_ms),
                    enable_bitblast: true,
                    verify_output_proof: false,
                    ..SolverConfig::default()
                };
                matches!(solve_problem(&mut prob, &cfg), Ok(SolveResult::Unsat { .. }))
            }
            Err(_) => false,
        };
        self.cache.insert(goal_expr.to_string(), res);
        res
    }

    fn int_eq(&mut self, a: &str, b: &str) -> bool {
        if a.trim() == b.trim() {
            return true;
        }
        if let (Some(va), Some(vb)) = (parse_const_i128(a), parse_const_i128(b)) {
            return va == vb;
        }
        self.check_valid(&format!("(= {a} {b})"))
    }

    fn int_le(&mut self, a: &str, b: &str) -> bool {
        if a.trim() == b.trim() {
            return true;
        }
        if let (Some(va), Some(vb)) = (parse_const_i128(a), parse_const_i128(b)) {
            return va <= vb;
        }
        self.check_valid(&format!("(<= {a} {b})"))
    }

    fn int_lt(&mut self, a: &str, b: &str) -> bool {
        if let (Some(va), Some(vb)) = (parse_const_i128(a), parse_const_i128(b)) {
            return va < vb;
        }
        self.check_valid(&format!("(< {a} {b})"))
    }

    /// Compute an exact SMT-LIB2 `Int` expression for `e.length`.
    fn expr_len(&mut self, e: &SliceExpr) -> String {
        match e {
            SliceExpr::Var { len, .. } | SliceExpr::RepeatZero { len } => len.clone(),
            SliceExpr::LeBytes { width, .. } | SliceExpr::WordOfBytes { width, .. } => {
                (width / 8).to_string()
            }
            SliceExpr::LitBytes { bytes } => bytes.len().to_string(),
            SliceExpr::Append { left, right } => {
                let l = self.expr_len(left);
                let r = self.expr_len(right);
                smt_add_simp(&l, &r)
            }
            SliceExpr::ReadSlice { base, off, len } => {
                let bl = self.expr_len(base);
                let end = smt_add_simp(off, len);
                if self.int_eq(len, "0") || self.int_le(&end, &bl) {
                    len.clone()
                } else {
                    format!("(ite (<= {end} {bl}) {len} (ite (<= {off} {bl}) (- {bl} {off}) 0))")
                }
            }
            SliceExpr::WriteSlice { base, off, patch } => {
                let bl = self.expr_len(base);
                let pl = self.expr_len(patch);
                let end = smt_add_simp(off, &pl);
                if self.int_le(&end, &bl) {
                    bl
                } else {
                    format!(
                        "(+ (ite (<= {off} {bl}) {off} {bl}) (+ {pl} (ite (<= {end} {bl}) (- {bl} {end}) 0)))"
                    )
                }
            }
            SliceExpr::Take { base, n } => {
                let bl = self.expr_len(base);
                if self.int_le(n, &bl) {
                    n.clone()
                } else {
                    format!("(ite (<= {n} {bl}) {n} {bl})")
                }
            }
            SliceExpr::Drop { base, n } => {
                let bl = self.expr_len(base);
                if self.int_le(n, &bl) {
                    smt_sub_simp(&bl, n)
                } else {
                    format!("(ite (<= {n} {bl}) (- {bl} {n}) 0)")
                }
            }
        }
    }
}

fn parse_const_i128(s: &str) -> Option<i128> {
    s.trim().parse::<i128>().ok()
}

/// Raw algebraic addition matching Lean's `a + b`.
fn smt_add_raw(a: &str, b: &str) -> String {
    format!("(+ {a} {b})")
}

/// Raw algebraic subtraction matching Lean's `a - b`.
fn smt_sub_raw(a: &str, b: &str) -> String {
    format!("(- {a} {b})")
}

/// Constant-folded addition for internal SMT queries and `split_k_smt` parameters.
fn smt_add_simp(a: &str, b: &str) -> String {
    match (parse_const_i128(a), parse_const_i128(b)) {
        (Some(x), Some(y)) => (x + y).to_string(),
        (Some(0), _) => b.trim().to_string(),
        (_, Some(0)) => a.trim().to_string(),
        _ => format!("(+ {a} {b})"),
    }
}

/// Constant-folded subtraction for internal SMT queries and `split_k_smt` parameters.
fn smt_sub_simp(a: &str, b: &str) -> String {
    if a.trim() == b.trim() {
        return "0".to_string();
    }
    match (parse_const_i128(a), parse_const_i128(b)) {
        (Some(x), Some(y)) => (x - y).to_string(),
        (_, Some(0)) => a.trim().to_string(),
        _ => format!("(- {a} {b})"),
    }
}

fn mk_trans(p1: SliceProof, p2: SliceProof) -> SliceProof {
    match (p1, p2) {
        (SliceProof::Refl, q) | (q, SliceProof::Refl) => q,
        (a, b) => SliceProof::Trans { p1: Box::new(a), p2: Box::new(b) },
    }
}

fn mk_symm(p: SliceProof) -> SliceProof {
    match p {
        SliceProof::Refl => SliceProof::Refl,
        SliceProof::Symm { p: inner } => *inner,
        other => SliceProof::Symm { p: Box::new(other) },
    }
}

fn mk_cong_read(base_p: SliceProof) -> SliceProof {
    match base_p {
        SliceProof::Refl => SliceProof::Refl,
        other => SliceProof::CongRead { base_p: Box::new(other) },
    }
}

fn mk_cong_write(base_p: SliceProof, patch_p: SliceProof) -> SliceProof {
    match (base_p, patch_p) {
        (SliceProof::Refl, SliceProof::Refl) => SliceProof::Refl,
        (b, p) => SliceProof::CongWrite { base_p: Box::new(b), patch_p: Box::new(p) },
    }
}

fn mk_cong_append(left_p: SliceProof, right_p: SliceProof) -> SliceProof {
    match (left_p, right_p) {
        (SliceProof::Refl, SliceProof::Refl) => SliceProof::Refl,
        (l, r) => SliceProof::CongAppend { left_p: Box::new(l), right_p: Box::new(r) },
    }
}

fn is_empty_lit(e: &SliceExpr) -> bool {
    matches!(e, SliceExpr::LitBytes { bytes } if bytes.is_empty())
}

fn valid_word_width(width: u32) -> bool {
    matches!(width, 16 | 32 | 64 | 128)
}

/// Forward normalizer returning `(normalized_expr, forward_proof)` where `forward_proof`
/// proves `input = normalized_expr` using ONLY deterministic forward rewrite rules.
fn normalize(oracle: &mut SliceOracle<'_>, e: &SliceExpr, depth: usize) -> (SliceExpr, SliceProof) {
    if depth >= MAX_NORM_DEPTH || oracle.timed_out() {
        return (e.clone(), SliceProof::Refl);
    }

    match e {
        SliceExpr::Var { .. }
        | SliceExpr::LeBytes { .. }
        | SliceExpr::RepeatZero { .. }
        | SliceExpr::LitBytes { .. } => (e.clone(), SliceProof::Refl),

        SliceExpr::WordOfBytes { width, base, off } => {
            if valid_word_width(*width) {
                let bytes = (width / 8).to_string();
                let bl = oracle.expr_len(base);
                let end = smt_add_simp(off, &bytes);
                if oracle.int_le(&end, &bl) {
                    let read_e = SliceExpr::ReadSlice {
                        base: base.clone(),
                        off: off.clone(),
                        len: bytes,
                    };
                    let p_step = SliceProof::LeBytesWordOfBytes { width: *width };
                    let (norm_r, p_rest) = normalize(oracle, &read_e, depth + 1);
                    return (norm_r, mk_trans(p_step, p_rest));
                }
            }
            (e.clone(), SliceProof::Refl)
        }

        SliceExpr::Take { base, n } => {
            if let SliceExpr::Drop { base: inner, n: off } = base.as_ref() {
                let read_e = SliceExpr::ReadSlice {
                    base: inner.clone(),
                    off: off.clone(),
                    len: n.clone(),
                };
                let (norm_r, p_rest) = normalize(oracle, &read_e, depth + 1);
                return (norm_r, mk_trans(SliceProof::DropTakeToReadSlice, p_rest));
            }
            let read_e = SliceExpr::ReadSlice {
                base: base.clone(),
                off: "0".to_string(),
                len: n.clone(),
            };
            let (norm_r, p_rest) = normalize(oracle, &read_e, depth + 1);
            (norm_r, mk_trans(SliceProof::TakeToReadSlice, p_rest))
        }

        SliceExpr::Drop { base, n } => {
            let bl = oracle.expr_len(base);
            let read_e = SliceExpr::ReadSlice {
                base: base.clone(),
                off: n.clone(),
                len: smt_sub_raw(&bl, n),
            };
            let (norm_r, p_rest) = normalize(oracle, &read_e, depth + 1);
            (norm_r, mk_trans(SliceProof::DropToReadSlice, p_rest))
        }

        SliceExpr::Append { left, right } => {
            let (nl, pl) = normalize(oracle, left, depth + 1);
            let (nr, pr) = normalize(oracle, right, depth + 1);
            let p_cong = mk_cong_append(pl, pr);
            let (res, p_app) = norm_append(oracle, nl, nr, depth + 1);
            (res, mk_trans(p_cong, p_app))
        }

        SliceExpr::ReadSlice { base, off, len } => {
            norm_read(oracle, base, off, len, depth + 1)
        }

        SliceExpr::WriteSlice { base, off, patch } => {
            let (nb, pb) = normalize(oracle, base, depth + 1);
            let (np, pp) = normalize(oracle, patch, depth + 1);
            let p_cong = mk_cong_write(pb, pp);
            let (res, p_wr) = norm_write(oracle, nb, off.clone(), np, depth + 1);
            (res, mk_trans(p_cong, p_wr))
        }
    }
}

/// Normalize `Append(left, right)` where `left` and `right` are already normalized:
/// eliminate empty `LitBytes([])` and right-associate all appends.
fn norm_append(
    oracle: &mut SliceOracle<'_>,
    left: SliceExpr,
    right: SliceExpr,
    depth: usize,
) -> (SliceExpr, SliceProof) {
    if depth >= MAX_NORM_DEPTH || oracle.timed_out() {
        return (
            SliceExpr::Append { left: Box::new(left), right: Box::new(right) },
            SliceProof::Refl,
        );
    }
    if is_empty_lit(&left) {
        return (right, SliceProof::AppendNilLeft);
    }
    if is_empty_lit(&right) {
        return (left, SliceProof::AppendNilRight);
    }
    if let SliceExpr::Append { left: a, right: b } = left {
        // `(a ++ b) ++ right = a ++ (b ++ right)`
        let (br, p_br) = norm_append(oracle, *b, right, depth + 1);
        let p_step = mk_trans(SliceProof::AppendAssoc, mk_cong_append(SliceProof::Refl, p_br));
        let (res, p_outer) = norm_append(oracle, *a, br, depth + 1);
        return (res, mk_trans(p_step, p_outer));
    }
    (SliceExpr::Append { left: Box::new(left), right: Box::new(right) }, SliceProof::Refl)
}

/// Top-down normalizer for `ReadSlice(base, r_off, r_len)`.
fn norm_read(
    oracle: &mut SliceOracle<'_>,
    base: &SliceExpr,
    r_off: &str,
    r_len: &str,
    depth: usize,
) -> (SliceExpr, SliceProof) {
    if depth >= MAX_NORM_DEPTH || oracle.timed_out() {
        return (
            SliceExpr::ReadSlice {
                base: Box::new(base.clone()),
                off: r_off.to_string(),
                len: r_len.to_string(),
            },
            SliceProof::Refl,
        );
    }

    // 1. Zero-length read -> `[]`.
    if oracle.int_eq(r_len, "0") {
        return (SliceExpr::LitBytes { bytes: Vec::new() }, SliceProof::ReadZero);
    }

    // 2. Reduce head-level `Take` / `Drop` / `WordOfBytes` inside `base` before reading.
    match base {
        SliceExpr::Take { .. } | SliceExpr::Drop { .. } | SliceExpr::WordOfBytes { .. } => {
            let (nb, pb) = normalize(oracle, base, depth + 1);
            if pb != SliceProof::Refl {
                let (res, p_rest) = norm_read(oracle, &nb, r_off, r_len, depth + 1);
                return (res, mk_trans(mk_cong_read(pb), p_rest));
            }
        }
        _ => {}
    }

    // 3. `readSlice (readSlice inner o1 l1) r_off r_len = readSlice inner (o1 + r_off) r_len`
    if let SliceExpr::ReadSlice { base: inner, off: o1, len: l1 } = base {
        let end = smt_add_simp(r_off, r_len);
        if oracle.int_le(&end, l1) {
            let new_off = smt_add_raw(o1, r_off);
            let (res, p_rest) = norm_read(oracle, inner, &new_off, r_len, depth + 1);
            return (res, mk_trans(SliceProof::ReadRead, p_rest));
        }
    }

    // 4. `readSlice (a ++ b) r_off r_len`
    if let SliceExpr::Append { left: a, right: b } = base {
        let a_len = oracle.expr_len(a);
        let r_end = smt_add_simp(r_off, r_len);
        if oracle.int_le(&r_end, &a_len) {
            let (res, p_rest) = norm_read(oracle, a, r_off, r_len, depth + 1);
            return (res, mk_trans(SliceProof::ReadAppendLeft, p_rest));
        }
        if oracle.int_le(&a_len, r_off) {
            let new_off = smt_sub_raw(r_off, &a_len);
            let (res, p_rest) = norm_read(oracle, b, &new_off, r_len, depth + 1);
            return (res, mk_trans(SliceProof::ReadAppendRight, p_rest));
        }
        if oracle.int_le(r_off, &a_len) && oracle.int_le(&a_len, &r_end) {
            // `readSlice (a ++ b) r_off r_len = a.drop r_off ++ b.take (r_off + r_len - a.len)`
            let drop_a = SliceExpr::Drop { base: a.clone(), n: r_off.to_string() };
            let take_b = SliceExpr::Take {
                base: b.clone(),
                n: smt_sub_raw(&smt_add_raw(r_off, r_len), &a_len),
            };
            let spanned = SliceExpr::Append { left: Box::new(drop_a), right: Box::new(take_b) };
            let (res, p_rest) = normalize(oracle, &spanned, depth + 1);
            return (res, mk_trans(SliceProof::ReadAppendSpan, p_rest));
        }
    }

    // 5. `readSlice (writeSlice inner w_off patch) r_off r_len`
    if let SliceExpr::WriteSlice { base: inner, off: w_off, patch } = base {
        let p_len = oracle.expr_len(patch);
        let i_len = oracle.expr_len(inner);
        let w_end = smt_add_simp(w_off, &p_len);
        if oracle.int_le(&w_end, &i_len) {
            let r_end = smt_add_simp(r_off, r_len);

            // 5a. Exact match: `r_off = w_off ∧ r_len = patch.len` -> `patch`.
            if oracle.int_eq(r_off, w_off) && oracle.int_eq(r_len, &p_len) {
                let (res, p_rest) = normalize(oracle, patch, depth + 1);
                return (res, mk_trans(SliceProof::ReadWriteSame, p_rest));
            }

            // 5b. Disjoint: `r_off + r_len <= w_off ∨ w_off + patch.len <= r_off`.
            let disj = format!("(or (<= {r_end} {w_off}) (<= {w_end} {r_off}))");
            if oracle.int_le(&r_end, w_off)
                || oracle.int_le(&w_end, r_off)
                || oracle.check_valid(&disj)
            {
                let (res, p_rest) = norm_read(oracle, inner, r_off, r_len, depth + 1);
                return (res, mk_trans(SliceProof::ReadWriteDisjoint, p_rest));
            }

            // 5c. Sub-slice inside patch: `w_off <= r_off ∧ r_off + r_len <= w_off + patch.len`.
            if oracle.int_le(w_off, r_off) && oracle.int_le(&r_end, &w_end) {
                let sub_off = smt_sub_raw(r_off, w_off);
                let (res, p_rest) = norm_read(oracle, patch, &sub_off, r_len, depth + 1);
                return (res, mk_trans(SliceProof::ReadWriteSub, p_rest));
            }

            // 5d. Straddles left boundary `w_off`: `r_off < w_off < r_off + r_len`.
            if oracle.int_lt(r_off, w_off) && oracle.int_lt(w_off, &r_end) {
                let k = smt_sub_simp(w_off, r_off);
                let (nl, pl) = norm_read(oracle, base, r_off, &k, depth + 1);
                let r_off2 = smt_add_raw(r_off, &k);
                let r_len2 = smt_sub_raw(r_len, &k);
                let (nr, pr) = norm_read(oracle, base, &r_off2, &r_len2, depth + 1);
                let p_split = SliceProof::ReadSplit {
                    split_k_smt: k,
                    left_p: Box::new(pl),
                    right_p: Box::new(pr),
                };
                let (res, p_app) = norm_append(oracle, nl, nr, depth + 1);
                return (res, mk_trans(p_split, p_app));
            }

            // 5e. Straddles right boundary `w_end`: `w_off <= r_off < w_end < r_off + r_len`.
            if oracle.int_le(w_off, r_off)
                && oracle.int_lt(r_off, &w_end)
                && oracle.int_lt(&w_end, &r_end)
            {
                let k = smt_sub_simp(&w_end, r_off);
                let (nl, pl) = norm_read(oracle, base, r_off, &k, depth + 1);
                let r_off2 = smt_add_raw(r_off, &k);
                let r_len2 = smt_sub_raw(r_len, &k);
                let (nr, pr) = norm_read(oracle, base, &r_off2, &r_len2, depth + 1);
                let p_split = SliceProof::ReadSplit {
                    split_k_smt: k,
                    left_p: Box::new(pl),
                    right_p: Box::new(pr),
                };
                let (res, p_app) = norm_append(oracle, nl, nr, depth + 1);
                return (res, mk_trans(p_split, p_app));
            }
        }
    }

    // 6. Full-buffer read: `r_off = 0 ∧ r_len = base.len` -> `base`.
    let base_len = oracle.expr_len(base);
    if oracle.int_eq(r_off, "0") && oracle.int_eq(r_len, &base_len) {
        let (nb, pb) = normalize(oracle, base, depth + 1);
        return (nb, mk_trans(SliceProof::ReadFull, pb));
    }

    // 7. Normalize inner `base` if nothing fired yet, then re-try once if `base` changed.
    let (nb, pb) = normalize(oracle, base, depth + 1);
    if pb != SliceProof::Refl {
        let (res, p_rest) = norm_read(oracle, &nb, r_off, r_len, depth + 1);
        return (res, mk_trans(mk_cong_read(pb), p_rest));
    }

    (
        SliceExpr::ReadSlice {
            base: Box::new(nb),
            off: r_off.to_string(),
            len: r_len.to_string(),
        },
        SliceProof::Refl,
    )
}

/// Normalize `WriteSlice(base, off, patch)` where `base` and `patch` are already normalized:
/// - `WriteOfRead` idempotence
/// - `WriteWriteSame` overwrite
/// - `WriteWriteAdjacent` coalescing
/// - `WriteWriteComm` insertion-sort into canonical offset order
fn norm_write(
    oracle: &mut SliceOracle<'_>,
    base: SliceExpr,
    off: String,
    patch: SliceExpr,
    depth: usize,
) -> (SliceExpr, SliceProof) {
    if depth >= MAX_NORM_DEPTH || oracle.timed_out() {
        return (
            SliceExpr::WriteSlice { base: Box::new(base), off, patch: Box::new(patch) },
            SliceProof::Refl,
        );
    }

    let b_len = oracle.expr_len(&base);
    let p_len = oracle.expr_len(&patch);

    // 1. `writeSlice bs off (readSlice bs r_off r_len) = bs` when `off = r_off` and `off + r_len <= bs.len`.
    if let SliceExpr::ReadSlice { base: rb, off: ro, len: rl } = &patch
        && **rb == base
        && oracle.int_eq(&off, ro)
        && oracle.int_le(&smt_add_simp(&off, rl), &b_len)
    {
        return (base, SliceProof::WriteOfRead);
    }

    // 2. Nested `writeSlice (writeSlice inner o1 p1) o2 p2`.
    if let SliceExpr::WriteSlice { base: inner, off: o1, patch: p1 } = base {
        let i_len = oracle.expr_len(&inner);
        let p1_len = oracle.expr_len(&p1);
        let w1_end = smt_add_simp(&o1, &p1_len);
        let w2_end = smt_add_simp(&off, &p_len);

        if oracle.int_le(&w1_end, &i_len) {
            // 2a. Same offset and patch length -> overwrite inner write.
            if oracle.int_eq(&o1, &off) && oracle.int_eq(&p1_len, &p_len) {
                let (res, p_rest) = norm_write(oracle, *inner, off, patch, depth + 1);
                return (res, mk_trans(SliceProof::WriteWriteSame, p_rest));
            }

            // 2b. Adjacent forward: `o2 = o1 + p1.len` and `o1 + p1.len + p2.len <= inner.len`.
            let total_end = smt_add_simp(&w1_end, &p_len);
            if oracle.int_eq(&off, &w1_end) && oracle.int_le(&total_end, &i_len) {
                let (merged_patch, p_app) = norm_append(oracle, *p1, patch, depth + 1);
                let p_step = mk_trans(
                    SliceProof::WriteWriteAdjacent,
                    mk_cong_write(SliceProof::Refl, p_app),
                );
                let (res, p_rest) = norm_write(oracle, *inner, o1, merged_patch, depth + 1);
                return (res, mk_trans(p_step, p_rest));
            }

            // 2c. Disjoint writes: insertion-sort `(off, patch)` inward past `(o1, p1)` if
            // `(off, patch)` precedes `(o1, p1)` in canonical offset order.
            if oracle.int_le(&w2_end, &i_len) {
                let strictly_before = oracle.int_le(&w2_end, &o1) && oracle.int_lt(&off, &o1);
                let strictly_after = oracle.int_le(&w1_end, &off) && oracle.int_lt(&o1, &off);
                let disj_only = !strictly_before
                    && !strictly_after
                    && oracle.check_valid(&format!(
                        "(or (<= {w1_end} {off}) (<= {w2_end} {o1}))"
                    ));
                let should_swap = strictly_before || (disj_only && off < o1);
                if should_swap {
                    // Swap: `write (write inner o1 p1) off patch = write (write inner off patch) o1 p1`
                    let (inner_norm, p_inner) =
                        norm_write(oracle, *inner, off, patch, depth + 1);
                    let p_step = mk_trans(
                        SliceProof::WriteWriteComm,
                        mk_cong_write(p_inner, SliceProof::Refl),
                    );
                    // Now check if `(o1, p1)` coalesces with the top of `inner_norm` (e.g.
                    // reversed adjacent writes `w2` then `w1` where `w2_end = o1`), WITHOUT
                    // re-bubbling `(o1, p1)` inward unless it merges.
                    let (res, p_after) =
                        coalesce_or_keep_write(oracle, inner_norm, o1, *p1, depth + 1);
                    return (res, mk_trans(p_step, p_after));
                }
            }
        }

        return (
            SliceExpr::WriteSlice {
                base: Box::new(SliceExpr::WriteSlice { base: inner, off: o1, patch: p1 }),
                off,
                patch: Box::new(patch),
            },
            SliceProof::Refl,
        );
    }

    (SliceExpr::WriteSlice { base: Box::new(base), off, patch: Box::new(patch) }, SliceProof::Refl)
}

/// After bubbling an earlier write inward, check if the outer write now overwrites or coalesces
/// adjacently with the new inner write (or becomes a `WriteOfRead`), without re-swapping.
fn coalesce_or_keep_write(
    oracle: &mut SliceOracle<'_>,
    base: SliceExpr,
    off: String,
    patch: SliceExpr,
    depth: usize,
) -> (SliceExpr, SliceProof) {
    if depth >= MAX_NORM_DEPTH || oracle.timed_out() {
        return (
            SliceExpr::WriteSlice { base: Box::new(base), off, patch: Box::new(patch) },
            SliceProof::Refl,
        );
    }
    let b_len = oracle.expr_len(&base);
    let p_len = oracle.expr_len(&patch);
    if let SliceExpr::ReadSlice { base: rb, off: ro, len: rl } = &patch
        && **rb == base
        && oracle.int_eq(&off, ro)
        && oracle.int_le(&smt_add_simp(&off, rl), &b_len)
    {
        return (base, SliceProof::WriteOfRead);
    }
    if let SliceExpr::WriteSlice { base: inner, off: o1, patch: p1 } = base {
        let i_len = oracle.expr_len(&inner);
        let p1_len = oracle.expr_len(&p1);
        let w1_end = smt_add_simp(&o1, &p1_len);
        if oracle.int_le(&w1_end, &i_len) {
            if oracle.int_eq(&o1, &off) && oracle.int_eq(&p1_len, &p_len) {
                let (res, p_rest) = coalesce_or_keep_write(oracle, *inner, off, patch, depth + 1);
                return (res, mk_trans(SliceProof::WriteWriteSame, p_rest));
            }
            let total_end = smt_add_simp(&w1_end, &p_len);
            if oracle.int_eq(&off, &w1_end) && oracle.int_le(&total_end, &i_len) {
                let (merged_patch, p_app) = norm_append(oracle, *p1, patch, depth + 1);
                let p_step = mk_trans(
                    SliceProof::WriteWriteAdjacent,
                    mk_cong_write(SliceProof::Refl, p_app),
                );
                let (res, p_rest) =
                    coalesce_or_keep_write(oracle, *inner, o1, merged_patch, depth + 1);
                return (res, mk_trans(p_step, p_rest));
            }
        }
        return (
            SliceExpr::WriteSlice {
                base: Box::new(SliceExpr::WriteSlice { base: inner, off: o1, patch: p1 }),
                off,
                patch: Box::new(patch),
            },
            SliceProof::Refl,
        );
    }
    (SliceExpr::WriteSlice { base: Box::new(base), off, patch: Box::new(patch) }, SliceProof::Refl)
}

/// Prove equivalence between two already-normalized expressions `e1` and `e2`.
fn prove_equiv(
    oracle: &mut SliceOracle<'_>,
    e1: &SliceExpr,
    e2: &SliceExpr,
    depth: usize,
) -> Option<SliceProof> {
    if depth >= MAX_NORM_DEPTH || oracle.timed_out() {
        return None;
    }

    if e1 == e2 {
        return Some(SliceProof::Refl);
    }

    match (e1, e2) {
        (SliceExpr::Var { id: i1, .. }, SliceExpr::Var { id: i2, .. }) if i1 == i2 => {
            Some(SliceProof::EqBase)
        }

        (SliceExpr::LitBytes { bytes: b1 }, SliceExpr::LitBytes { bytes: b2 }) if b1 == b2 => {
            Some(SliceProof::Refl)
        }

        (SliceExpr::RepeatZero { len: l1 }, SliceExpr::RepeatZero { len: l2 }) => {
            if oracle.int_eq(l1, l2) {
                Some(SliceProof::EqBv)
            } else {
                None
            }
        }

        (SliceExpr::RepeatZero { len }, SliceExpr::LitBytes { bytes })
        | (SliceExpr::LitBytes { bytes }, SliceExpr::RepeatZero { len }) => {
            if bytes.iter().all(|&b| b == 0) && oracle.int_eq(len, &bytes.len().to_string()) {
                Some(SliceProof::EqBase)
            } else {
                None
            }
        }

        (
            SliceExpr::LeBytes { width: w1, word_id: id1, word_smt: smt1 },
            SliceExpr::LeBytes { width: w2, word_id: id2, word_smt: smt2 },
        ) if w1 == w2 => {
            if id1 == id2 {
                Some(SliceProof::Refl)
            } else if let (Some(s1), Some(s2)) = (smt1, smt2)
                && oracle.check_valid(&format!("(= {s1} {s2})"))
            {
                Some(SliceProof::EqBv)
            } else {
                None
            }
        }

        (
            SliceExpr::ReadSlice { base: b1, off: o1, len: l1 },
            SliceExpr::ReadSlice { base: b2, off: o2, len: l2 },
        ) => {
            if !oracle.int_eq(o1, o2) || !oracle.int_eq(l1, l2) {
                return None;
            }
            let pb = prove_equiv(oracle, b1, b2, depth + 1)?;
            if o1.trim() == o2.trim() && l1.trim() == l2.trim() {
                Some(mk_cong_read(pb))
            } else {
                Some(mk_trans(mk_cong_read(pb), SliceProof::EqBv))
            }
        }

        (
            SliceExpr::WriteSlice { base: b1, off: o1, patch: p1 },
            SliceExpr::WriteSlice { base: b2, off: o2, patch: p2 },
        ) => {
            if !oracle.int_eq(o1, o2) {
                return None;
            }
            let pb = prove_equiv(oracle, b1, b2, depth + 1)?;
            let pp = prove_equiv(oracle, p1, p2, depth + 1)?;
            let cong = mk_cong_write(pb, pp);
            if o1.trim() == o2.trim() {
                Some(cong)
            } else {
                Some(mk_trans(cong, SliceProof::EqBv))
            }
        }

        // Split a single `ReadSlice` to match an `Append(b0, rest)`.
        (
            SliceExpr::ReadSlice { base, off, len },
            SliceExpr::Append { left: b0, right: rest },
        ) => {
            let k = oracle.expr_len(b0);
            if oracle.int_le("0", &k) && oracle.int_le(&k, len) {
                let left_read = SliceExpr::ReadSlice {
                    base: base.clone(),
                    off: off.clone(),
                    len: k.clone(),
                };
                let right_read = SliceExpr::ReadSlice {
                    base: base.clone(),
                    off: smt_add_raw(off, &k),
                    len: smt_sub_raw(len, &k),
                };
                let (nl, pl_norm) = normalize(oracle, &left_read, depth + 1);
                let (nr, pr_norm) = normalize(oracle, &right_read, depth + 1);
                if let (Some(pl_eq), Some(pr_eq)) = (
                    prove_equiv(oracle, &nl, b0, depth + 1),
                    prove_equiv(oracle, &nr, rest, depth + 1),
                ) {
                    return Some(SliceProof::ReadSplit {
                        split_k_smt: k,
                        left_p: Box::new(mk_trans(pl_norm, pl_eq)),
                        right_p: Box::new(mk_trans(pr_norm, pr_eq)),
                    });
                }
            }
            None
        }

        // Symmetric: `Append(a0, rest)` vs single `ReadSlice`.
        (SliceExpr::Append { .. }, SliceExpr::ReadSlice { .. }) => {
            prove_equiv(oracle, e2, e1, depth + 1).map(mk_symm)
        }

        // Both are right-associated `Append` trees.
        (
            SliceExpr::Append { left: a0, right: a_rest },
            SliceExpr::Append { left: b0, right: b_rest },
        ) => {
            // Direct head+tail match first.
            if let (Some(ph), Some(pt)) = (
                prove_equiv(oracle, a0, b0, depth + 1),
                prove_equiv(oracle, a_rest, b_rest, depth + 1),
            ) {
                return Some(mk_cong_append(ph, pt));
            }

            // Re-chunking: if `a0` is a wider `ReadSlice` than `b0`, split `a0` at `len(b0)`.
            if let SliceExpr::ReadSlice { base, off, len } = a0.as_ref() {
                let k = oracle.expr_len(b0);
                if oracle.int_lt("0", &k) && oracle.int_lt(&k, len) {
                    let head_read = SliceExpr::ReadSlice {
                        base: base.clone(),
                        off: off.clone(),
                        len: k.clone(),
                    };
                    let tail_read = SliceExpr::ReadSlice {
                        base: base.clone(),
                        off: smt_add_raw(off, &k),
                        len: smt_sub_raw(len, &k),
                    };
                    let p_split = SliceProof::ReadSplit {
                        split_k_smt: k,
                        left_p: Box::new(SliceProof::Refl),
                        right_p: Box::new(SliceProof::Refl),
                    };
                    // `CongAppend(p_split, Refl)` turns `a0 ++ a_rest` into `(head ++ tail) ++ a_rest`,
                    // then `AppendAssoc` yields `head ++ (tail ++ a_rest)`.
                    let p_reassoc = mk_trans(
                        mk_cong_append(p_split, SliceProof::Refl),
                        SliceProof::AppendAssoc,
                    );
                    let new_tail = SliceExpr::Append {
                        left: Box::new(tail_read),
                        right: a_rest.clone(),
                    };
                    if let (Some(ph), Some(pt)) = (
                        prove_equiv(oracle, &head_read, b0, depth + 1),
                        prove_equiv(oracle, &new_tail, b_rest, depth + 1),
                    ) {
                        return Some(mk_trans(p_reassoc, mk_cong_append(ph, pt)));
                    }
                }
            }

            // Symmetric re-chunking: if `b0` is a wider `ReadSlice` than `a0`, flip and split.
            if let SliceExpr::ReadSlice { len, .. } = b0.as_ref() {
                let k = oracle.expr_len(a0);
                if oracle.int_lt("0", &k) && oracle.int_lt(&k, len) {
                    return prove_equiv(oracle, e2, e1, depth + 1).map(mk_symm);
                }
            }

            None
        }

        // Whole buffer `e1` matched against an `Append(b0, rest)` (e.g. `bs = readSlice bs 0 8 ++ readSlice bs 8 8`
        // when `bs.len = 16`): introduce `Symm(ReadFull)` to turn `e1` into `ReadSlice(e1, 0, e1.len)` and split.
        (other, SliceExpr::Append { left: b0, right: _ }) => {
            let full_len = oracle.expr_len(other);
            let k = oracle.expr_len(b0);
            if oracle.int_lt("0", &k) && oracle.int_lt(&k, &full_len) {
                let wrapped = SliceExpr::ReadSlice {
                    base: Box::new(other.clone()),
                    off: "0".to_string(),
                    len: full_len,
                };
                if let Some(p_split) = prove_equiv(oracle, &wrapped, e2, depth + 1) {
                    return Some(mk_trans(mk_symm(SliceProof::ReadFull), p_split));
                }
            }
            None
        }

        // Symmetric: `Append(a0, rest)` matched against whole buffer `e2`.
        (SliceExpr::Append { .. }, _) => prove_equiv(oracle, e2, e1, depth + 1).map(mk_symm),

        _ => None,
    }
}

/// Solve byte-slice equality `req.lhs = req.rhs`, returning a `SliceProof` tree on success.
pub fn solve_slice(req: &SliceRequest) -> SliceResponse {
    let timeout_ms = if req.timeout_ms == 0 { DEFAULT_TIMEOUT_MS } else { req.timeout_ms };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut oracle = SliceOracle::new(&req.smt_context, deadline);

    let (lhs_norm, p_lhs) = normalize(&mut oracle, &req.lhs, 0);
    let (rhs_norm, p_rhs) = normalize(&mut oracle, &req.rhs, 0);

    if oracle.timed_out() {
        return SliceResponse::Unknown { reason: "timeout".to_string() };
    }

    match prove_equiv(&mut oracle, &lhs_norm, &rhs_norm, 0) {
        Some(p_mid) => {
            let full_proof = mk_trans(p_lhs, mk_trans(p_mid, mk_symm(p_rhs)));
            SliceResponse::Proved { proof: full_proof }
        }
        None => {
            let reason = if oracle.timed_out() {
                "timeout".to_string()
            } else {
                "could not prove slice equality".to_string()
            };
            SliceResponse::Unknown { reason }
        }
    }
}

/// Apply a pure forward proof step to `lhs`, returning the resulting `SliceExpr` if every step
/// is a deterministic forward rewrite (checking every SMT side-condition).
fn apply_forward(
    oracle: &mut SliceOracle<'_>,
    lhs: &SliceExpr,
    proof: &SliceProof,
) -> Result<SliceExpr, String> {
    match proof {
        SliceProof::Refl => Ok(lhs.clone()),
        SliceProof::Trans { p1, p2 } => {
            let mid = apply_forward(oracle, lhs, p1)?;
            apply_forward(oracle, &mid, p2)
        }
        SliceProof::CongRead { base_p } => match lhs {
            SliceExpr::ReadSlice { base, off, len } => {
                let nb = apply_forward(oracle, base, base_p)?;
                Ok(SliceExpr::ReadSlice {
                    base: Box::new(nb),
                    off: off.clone(),
                    len: len.clone(),
                })
            }
            _ => Err("CongRead expects ReadSlice".to_string()),
        },
        SliceProof::CongWrite { base_p, patch_p } => match lhs {
            SliceExpr::WriteSlice { base, off, patch } => {
                let nb = apply_forward(oracle, base, base_p)?;
                let np = apply_forward(oracle, patch, patch_p)?;
                Ok(SliceExpr::WriteSlice {
                    base: Box::new(nb),
                    off: off.clone(),
                    patch: Box::new(np),
                })
            }
            _ => Err("CongWrite expects WriteSlice".to_string()),
        },
        SliceProof::CongAppend { left_p, right_p } => match lhs {
            SliceExpr::Append { left, right } => {
                let nl = apply_forward(oracle, left, left_p)?;
                let nr = apply_forward(oracle, right, right_p)?;
                Ok(SliceExpr::Append { left: Box::new(nl), right: Box::new(nr) })
            }
            _ => Err("CongAppend expects Append".to_string()),
        },
        SliceProof::TakeToReadSlice => match lhs {
            SliceExpr::Take { base, n } => Ok(SliceExpr::ReadSlice {
                base: base.clone(),
                off: "0".to_string(),
                len: n.clone(),
            }),
            _ => Err("TakeToReadSlice expects Take".to_string()),
        },
        SliceProof::DropToReadSlice => match lhs {
            SliceExpr::Drop { base, n } => {
                let bl = oracle.expr_len(base);
                Ok(SliceExpr::ReadSlice {
                    base: base.clone(),
                    off: n.clone(),
                    len: smt_sub_raw(&bl, n),
                })
            }
            _ => Err("DropToReadSlice expects Drop".to_string()),
        },
        SliceProof::DropTakeToReadSlice => match lhs {
            SliceExpr::Take { base, n } => match base.as_ref() {
                SliceExpr::Drop { base: inner, n: off } => Ok(SliceExpr::ReadSlice {
                    base: inner.clone(),
                    off: off.clone(),
                    len: n.clone(),
                }),
                _ => Err("DropTakeToReadSlice expects Take(Drop(..))".to_string()),
            },
            _ => Err("DropTakeToReadSlice expects Take(Drop(..))".to_string()),
        },
        SliceProof::ReadWriteSame => match lhs {
            SliceExpr::ReadSlice { base, off: r_off, len: r_len } => match base.as_ref() {
                SliceExpr::WriteSlice { base: inner, off: w_off, patch } => {
                    let p_len = oracle.expr_len(patch);
                    let i_len = oracle.expr_len(inner);
                    if oracle.int_eq(r_off, w_off)
                        && oracle.int_eq(r_len, &p_len)
                        && oracle.int_le(&smt_add_simp(w_off, &p_len), &i_len)
                    {
                        Ok((**patch).clone())
                    } else {
                        Err("ReadWriteSame side conditions failed".to_string())
                    }
                }
                _ => Err("ReadWriteSame expects ReadSlice(WriteSlice(..))".to_string()),
            },
            _ => Err("ReadWriteSame expects ReadSlice".to_string()),
        },
        SliceProof::ReadWriteDisjoint => match lhs {
            SliceExpr::ReadSlice { base, off: r_off, len: r_len } => match base.as_ref() {
                SliceExpr::WriteSlice { base: inner, off: w_off, patch } => {
                    let p_len = oracle.expr_len(patch);
                    let i_len = oracle.expr_len(inner);
                    let w_end = smt_add_simp(w_off, &p_len);
                    let r_end = smt_add_simp(r_off, r_len);
                    let disj = format!("(or (<= {r_end} {w_off}) (<= {w_end} {r_off}))");
                    if oracle.int_le(&w_end, &i_len) && oracle.check_valid(&disj) {
                        Ok(SliceExpr::ReadSlice {
                            base: inner.clone(),
                            off: r_off.clone(),
                            len: r_len.clone(),
                        })
                    } else {
                        Err("ReadWriteDisjoint side conditions failed".to_string())
                    }
                }
                _ => Err("ReadWriteDisjoint expects ReadSlice(WriteSlice(..))".to_string()),
            },
            _ => Err("ReadWriteDisjoint expects ReadSlice".to_string()),
        },
        SliceProof::ReadWriteSub => match lhs {
            SliceExpr::ReadSlice { base, off: r_off, len: r_len } => match base.as_ref() {
                SliceExpr::WriteSlice { base: inner, off: w_off, patch } => {
                    let p_len = oracle.expr_len(patch);
                    let i_len = oracle.expr_len(inner);
                    let w_end = smt_add_simp(w_off, &p_len);
                    let r_end = smt_add_simp(r_off, r_len);
                    if oracle.int_le(&w_end, &i_len)
                        && oracle.int_le(w_off, r_off)
                        && oracle.int_le(&r_end, &w_end)
                    {
                        Ok(SliceExpr::ReadSlice {
                            base: patch.clone(),
                            off: smt_sub_raw(r_off, w_off),
                            len: r_len.clone(),
                        })
                    } else {
                        Err("ReadWriteSub side conditions failed".to_string())
                    }
                }
                _ => Err("ReadWriteSub expects ReadSlice(WriteSlice(..))".to_string()),
            },
            _ => Err("ReadWriteSub expects ReadSlice".to_string()),
        },
        SliceProof::ReadSplit { split_k_smt, left_p, right_p } => match lhs {
            SliceExpr::ReadSlice { base, off, len } => {
                if !oracle.int_le("0", split_k_smt) || !oracle.int_le(split_k_smt, len) {
                    return Err("ReadSplit bounds failed".to_string());
                }
                let l_in = SliceExpr::ReadSlice {
                    base: base.clone(),
                    off: off.clone(),
                    len: split_k_smt.clone(),
                };
                let r_in = SliceExpr::ReadSlice {
                    base: base.clone(),
                    off: smt_add_raw(off, split_k_smt),
                    len: smt_sub_raw(len, split_k_smt),
                };
                let l_out = apply_forward(oracle, &l_in, left_p)?;
                let r_out = apply_forward(oracle, &r_in, right_p)?;
                Ok(SliceExpr::Append { left: Box::new(l_out), right: Box::new(r_out) })
            }
            _ => Err("ReadSplit expects ReadSlice".to_string()),
        },
        SliceProof::ReadRead => match lhs {
            SliceExpr::ReadSlice { base, off: o2, len: l2 } => match base.as_ref() {
                SliceExpr::ReadSlice { base: inner, off: o1, len: l1 } => {
                    if oracle.int_le(&smt_add_simp(o2, l2), l1) {
                        Ok(SliceExpr::ReadSlice {
                            base: inner.clone(),
                            off: smt_add_raw(o1, o2),
                            len: l2.clone(),
                        })
                    } else {
                        Err("ReadRead side condition failed".to_string())
                    }
                }
                _ => Err("ReadRead expects ReadSlice(ReadSlice(..))".to_string()),
            },
            _ => Err("ReadRead expects ReadSlice".to_string()),
        },
        SliceProof::ReadAppendLeft => match lhs {
            SliceExpr::ReadSlice { base, off, len } => match base.as_ref() {
                SliceExpr::Append { left: a, .. } => {
                    let a_len = oracle.expr_len(a);
                    if oracle.int_le(&smt_add_simp(off, len), &a_len) {
                        Ok(SliceExpr::ReadSlice {
                            base: a.clone(),
                            off: off.clone(),
                            len: len.clone(),
                        })
                    } else {
                        Err("ReadAppendLeft side condition failed".to_string())
                    }
                }
                _ => Err("ReadAppendLeft expects ReadSlice(Append(..))".to_string()),
            },
            _ => Err("ReadAppendLeft expects ReadSlice".to_string()),
        },
        SliceProof::ReadAppendRight => match lhs {
            SliceExpr::ReadSlice { base, off, len } => match base.as_ref() {
                SliceExpr::Append { left: a, right: b } => {
                    let a_len = oracle.expr_len(a);
                    if oracle.int_le(&a_len, off) {
                        Ok(SliceExpr::ReadSlice {
                            base: b.clone(),
                            off: smt_sub_raw(off, &a_len),
                            len: len.clone(),
                        })
                    } else {
                        Err("ReadAppendRight side condition failed".to_string())
                    }
                }
                _ => Err("ReadAppendRight expects ReadSlice(Append(..))".to_string()),
            },
            _ => Err("ReadAppendRight expects ReadSlice".to_string()),
        },
        SliceProof::ReadAppendSpan => match lhs {
            SliceExpr::ReadSlice { base, off, len } => match base.as_ref() {
                SliceExpr::Append { left: a, right: b } => {
                    let a_len = oracle.expr_len(a);
                    let r_end = smt_add_simp(off, len);
                    if oracle.int_le(off, &a_len) && oracle.int_le(&a_len, &r_end) {
                        Ok(SliceExpr::Append {
                            left: Box::new(SliceExpr::Drop { base: a.clone(), n: off.clone() }),
                            right: Box::new(SliceExpr::Take {
                                base: b.clone(),
                                n: smt_sub_raw(&smt_add_raw(off, len), &a_len),
                            }),
                        })
                    } else {
                        Err("ReadAppendSpan side condition failed".to_string())
                    }
                }
                _ => Err("ReadAppendSpan expects ReadSlice(Append(..))".to_string()),
            },
            _ => Err("ReadAppendSpan expects ReadSlice".to_string()),
        },
        SliceProof::ReadFull => match lhs {
            SliceExpr::ReadSlice { base, off, len } => {
                let bl = oracle.expr_len(base);
                if oracle.int_eq(off, "0") && oracle.int_eq(len, &bl) {
                    Ok((**base).clone())
                } else {
                    Err("ReadFull side conditions failed".to_string())
                }
            }
            _ => Err("ReadFull expects ReadSlice".to_string()),
        },
        SliceProof::ReadZero => match lhs {
            SliceExpr::ReadSlice { len, .. } => {
                if oracle.int_eq(len, "0") {
                    Ok(SliceExpr::LitBytes { bytes: Vec::new() })
                } else {
                    Err("ReadZero side condition failed".to_string())
                }
            }
            _ => Err("ReadZero expects ReadSlice".to_string()),
        },
        SliceProof::WriteWriteSame => match lhs {
            SliceExpr::WriteSlice { base, off: o2, patch: p2 } => match base.as_ref() {
                SliceExpr::WriteSlice { base: inner, off: o1, patch: p1 } => {
                    let i_len = oracle.expr_len(inner);
                    let p1_len = oracle.expr_len(p1);
                    let p2_len = oracle.expr_len(p2);
                    if oracle.int_eq(o1, o2)
                        && oracle.int_eq(&p1_len, &p2_len)
                        && oracle.int_le(&smt_add_simp(o1, &p1_len), &i_len)
                    {
                        Ok(SliceExpr::WriteSlice {
                            base: inner.clone(),
                            off: o2.clone(),
                            patch: p2.clone(),
                        })
                    } else {
                        Err("WriteWriteSame side conditions failed".to_string())
                    }
                }
                _ => Err("WriteWriteSame expects WriteSlice(WriteSlice(..))".to_string()),
            },
            _ => Err("WriteWriteSame expects WriteSlice".to_string()),
        },
        SliceProof::WriteWriteAdjacent => match lhs {
            SliceExpr::WriteSlice { base, off: o2, patch: p2 } => match base.as_ref() {
                SliceExpr::WriteSlice { base: inner, off: o1, patch: p1 } => {
                    let i_len = oracle.expr_len(inner);
                    let p1_len = oracle.expr_len(p1);
                    let p2_len = oracle.expr_len(p2);
                    let w1_end = smt_add_simp(o1, &p1_len);
                    let total_end = smt_add_simp(&w1_end, &p2_len);
                    if oracle.int_eq(o2, &w1_end) && oracle.int_le(&total_end, &i_len) {
                        Ok(SliceExpr::WriteSlice {
                            base: inner.clone(),
                            off: o1.clone(),
                            patch: Box::new(SliceExpr::Append {
                                left: p1.clone(),
                                right: p2.clone(),
                            }),
                        })
                    } else {
                        Err("WriteWriteAdjacent side conditions failed".to_string())
                    }
                }
                _ => Err("WriteWriteAdjacent expects WriteSlice(WriteSlice(..))".to_string()),
            },
            _ => Err("WriteWriteAdjacent expects WriteSlice".to_string()),
        },
        SliceProof::WriteWriteComm => match lhs {
            SliceExpr::WriteSlice { base, off: o2, patch: p2 } => match base.as_ref() {
                SliceExpr::WriteSlice { base: inner, off: o1, patch: p1 } => {
                    let i_len = oracle.expr_len(inner);
                    let p1_len = oracle.expr_len(p1);
                    let p2_len = oracle.expr_len(p2);
                    let w1_end = smt_add_simp(o1, &p1_len);
                    let w2_end = smt_add_simp(o2, &p2_len);
                    let disj = format!("(or (<= {w1_end} {o2}) (<= {w2_end} {o1}))");
                    if oracle.int_le(&w1_end, &i_len)
                        && oracle.int_le(&w2_end, &i_len)
                        && oracle.check_valid(&disj)
                    {
                        Ok(SliceExpr::WriteSlice {
                            base: Box::new(SliceExpr::WriteSlice {
                                base: inner.clone(),
                                off: o2.clone(),
                                patch: p2.clone(),
                            }),
                            off: o1.clone(),
                            patch: p1.clone(),
                        })
                    } else {
                        Err("WriteWriteComm side conditions failed".to_string())
                    }
                }
                _ => Err("WriteWriteComm expects WriteSlice(WriteSlice(..))".to_string()),
            },
            _ => Err("WriteWriteComm expects WriteSlice".to_string()),
        },
        SliceProof::WriteOfRead => match lhs {
            SliceExpr::WriteSlice { base, off, patch } => match patch.as_ref() {
                SliceExpr::ReadSlice { base: rb, off: ro, len: rl } => {
                    let bl = oracle.expr_len(base);
                    if rb == base
                        && oracle.int_eq(off, ro)
                        && oracle.int_le(&smt_add_simp(off, rl), &bl)
                    {
                        Ok((**base).clone())
                    } else {
                        Err("WriteOfRead side conditions failed".to_string())
                    }
                }
                _ => Err("WriteOfRead expects WriteSlice(_, _, ReadSlice(..))".to_string()),
            },
            _ => Err("WriteOfRead expects WriteSlice".to_string()),
        },
        SliceProof::LeBytesWordOfBytes { width } => match lhs {
            SliceExpr::WordOfBytes { width: w, base, off } if w == width && valid_word_width(*w) => {
                let bytes = (w / 8).to_string();
                let bl = oracle.expr_len(base);
                if oracle.int_le(&smt_add_simp(off, &bytes), &bl) {
                    Ok(SliceExpr::ReadSlice {
                        base: base.clone(),
                        off: off.clone(),
                        len: bytes,
                    })
                } else {
                    Err("LeBytesWordOfBytes bounds failed".to_string())
                }
            }
            _ => Err("LeBytesWordOfBytes expects matching WordOfBytes".to_string()),
        },
        SliceProof::AppendAssoc => match lhs {
            SliceExpr::Append { left, right: c } => match left.as_ref() {
                SliceExpr::Append { left: a, right: b } => Ok(SliceExpr::Append {
                    left: a.clone(),
                    right: Box::new(SliceExpr::Append { left: b.clone(), right: c.clone() }),
                }),
                _ => Err("AppendAssoc expects (a ++ b) ++ c".to_string()),
            },
            _ => Err("AppendAssoc expects Append".to_string()),
        },
        SliceProof::AppendNilLeft => match lhs {
            SliceExpr::Append { left, right } if is_empty_lit(left) => Ok((**right).clone()),
            _ => Err("AppendNilLeft expects [] ++ a".to_string()),
        },
        SliceProof::AppendNilRight => match lhs {
            SliceExpr::Append { left, right } if is_empty_lit(right) => Ok((**left).clone()),
            _ => Err("AppendNilRight expects a ++ []".to_string()),
        },
        SliceProof::Symm { p } if matches!(p.as_ref(), SliceProof::ReadFull) => {
            let len = oracle.expr_len(lhs);
            Ok(SliceExpr::ReadSlice {
                base: Box::new(lhs.clone()),
                off: "0".to_string(),
                len,
            })
        }
        SliceProof::Symm { .. } | SliceProof::EqBv | SliceProof::EqBase => {
            Err("non-forward rule cannot compute target expression".to_string())
        }
    }
}

/// Independently verify a `SliceProof` against `(smt_context, lhs, rhs)` without external hints.
pub fn verify_slice_proof(
    smt_context: &str,
    lhs: &SliceExpr,
    rhs: &SliceExpr,
    proof: &SliceProof,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut oracle = SliceOracle::new(smt_context, deadline);
    verify_eq(&mut oracle, lhs, rhs, proof)
}

fn verify_eq(
    oracle: &mut SliceOracle<'_>,
    lhs: &SliceExpr,
    rhs: &SliceExpr,
    proof: &SliceProof,
) -> Result<(), String> {
    match proof {
        SliceProof::Refl => {
            if lhs == rhs {
                Ok(())
            } else {
                Err(format!("Refl mismatch: {lhs:?} != {rhs:?}"))
            }
        }
        SliceProof::Symm { p } => verify_eq(oracle, rhs, lhs, p),
        SliceProof::Trans { p1, p2 } => {
            if let Ok(mid) = apply_forward(oracle, lhs, p1) {
                return verify_eq(oracle, &mid, rhs, p2);
            }
            if let SliceProof::Symm { p: q } = p2.as_ref()
                && let Ok(mid) = apply_forward(oracle, rhs, q)
            {
                return verify_eq(oracle, lhs, &mid, p1);
            }
            if matches!(p2.as_ref(), SliceProof::EqBv) {
                match (p1.as_ref(), lhs, rhs) {
                    (
                        SliceProof::CongRead { base_p },
                        SliceExpr::ReadSlice { base: b1, off: o1, len: l1 },
                        SliceExpr::ReadSlice { base: b2, off: o2, len: l2 },
                    ) if oracle.int_eq(o1, o2) && oracle.int_eq(l1, l2) => {
                        return verify_eq(oracle, b1, b2, base_p);
                    }
                    (
                        SliceProof::CongWrite { base_p, patch_p },
                        SliceExpr::WriteSlice { base: b1, off: o1, patch: pa1 },
                        SliceExpr::WriteSlice { base: b2, off: o2, patch: pa2 },
                    ) if oracle.int_eq(o1, o2) => {
                        verify_eq(oracle, b1, b2, base_p)?;
                        return verify_eq(oracle, pa1, pa2, patch_p);
                    }
                    _ => {}
                }
            }
            Err("Trans neither p1 forward nor p2=Symm(forward) succeeded".to_string())
        }
        SliceProof::CongRead { base_p } => match (lhs, rhs) {
            (
                SliceExpr::ReadSlice { base: b1, off: o1, len: l1 },
                SliceExpr::ReadSlice { base: b2, off: o2, len: l2 },
            ) if o1.trim() == o2.trim() && l1.trim() == l2.trim() => {
                verify_eq(oracle, b1, b2, base_p)
            }
            _ => Err("CongRead endpoint mismatch".to_string()),
        },
        SliceProof::CongWrite { base_p, patch_p } => match (lhs, rhs) {
            (
                SliceExpr::WriteSlice { base: b1, off: o1, patch: p1 },
                SliceExpr::WriteSlice { base: b2, off: o2, patch: p2 },
            ) if o1.trim() == o2.trim() => {
                verify_eq(oracle, b1, b2, base_p)?;
                verify_eq(oracle, p1, p2, patch_p)
            }
            _ => Err("CongWrite endpoint mismatch".to_string()),
        },
        SliceProof::CongAppend { left_p, right_p } => match (lhs, rhs) {
            (
                SliceExpr::Append { left: a1, right: b1 },
                SliceExpr::Append { left: a2, right: b2 },
            ) => {
                verify_eq(oracle, a1, a2, left_p)?;
                verify_eq(oracle, b1, b2, right_p)
            }
            _ => Err("CongAppend endpoint mismatch".to_string()),
        },
        SliceProof::ReadSplit { split_k_smt, left_p, right_p } => match (lhs, rhs) {
            (
                SliceExpr::ReadSlice { base, off, len },
                SliceExpr::Append { left: rl, right: rr },
            ) => {
                if !oracle.int_le("0", split_k_smt) || !oracle.int_le(split_k_smt, len) {
                    return Err("ReadSplit bounds failed".to_string());
                }
                let l_in = SliceExpr::ReadSlice {
                    base: base.clone(),
                    off: off.clone(),
                    len: split_k_smt.clone(),
                };
                let r_in = SliceExpr::ReadSlice {
                    base: base.clone(),
                    off: smt_add_raw(off, split_k_smt),
                    len: smt_sub_raw(len, split_k_smt),
                };
                verify_eq(oracle, &l_in, rl, left_p)?;
                verify_eq(oracle, &r_in, rr, right_p)
            }
            _ => Err("ReadSplit endpoint mismatch".to_string()),
        },
        SliceProof::EqBv => match (lhs, rhs) {
            (
                SliceExpr::ReadSlice { base: b1, off: o1, len: l1 },
                SliceExpr::ReadSlice { base: b2, off: o2, len: l2 },
            ) if b1 == b2 && oracle.int_eq(o1, o2) && oracle.int_eq(l1, l2) => Ok(()),
            (
                SliceExpr::WriteSlice { base: b1, off: o1, patch: p1 },
                SliceExpr::WriteSlice { base: b2, off: o2, patch: p2 },
            ) if b1 == b2 && p1 == p2 && oracle.int_eq(o1, o2) => Ok(()),
            (SliceExpr::RepeatZero { len: l1 }, SliceExpr::RepeatZero { len: l2 })
                if oracle.int_eq(l1, l2) =>
            {
                Ok(())
            }
            (
                SliceExpr::LeBytes { width: w1, word_smt: Some(s1), .. },
                SliceExpr::LeBytes { width: w2, word_smt: Some(s2), .. },
            ) if w1 == w2 && oracle.check_valid(&format!("(= {s1} {s2})")) => Ok(()),
            _ => Err(format!("EqBv failed on {lhs:?} vs {rhs:?}")),
        },
        SliceProof::EqBase => match (lhs, rhs) {
            (SliceExpr::Var { id: i1, .. }, SliceExpr::Var { id: i2, .. }) if i1 == i2 => Ok(()),
            (SliceExpr::RepeatZero { len }, SliceExpr::LitBytes { bytes })
            | (SliceExpr::LitBytes { bytes }, SliceExpr::RepeatZero { len })
                if bytes.iter().all(|&b| b == 0)
                    && oracle.int_eq(len, &bytes.len().to_string()) =>
            {
                Ok(())
            }
            _ => Err(format!("EqBase failed on {lhs:?} vs {rhs:?}")),
        },
        other => {
            let out = apply_forward(oracle, lhs, other)?;
            if &out == rhs {
                Ok(())
            } else {
                Err(format!("forward rule {other:?} yielded {out:?}, expected {rhs:?}"))
            }
        }
    }
}
