// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Spatial-carving and interval-offset planner (`bv-smt --plan-spatial`).
//!
//! Given an SMT-LIB2 arithmetic context, a list of available LHS memory chunks
//! (`base : (_ BitVec 64)`, `len : Int`, `kind`, `frac`), and target memory chunks,
//! plans exact matches, single-chunk sub-slice carvings (constant or symbolic offset),
//! and minimal multi-chunk contiguous coalescings.

use crate::bigint::BigInt;
use crate::parser::parse_smt2;
use crate::solver::{SolveResult, SolverConfig, solve_problem};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_MS: u64 = 1500;
const PER_QUERY_TIMEOUT_MS: u64 = 200;
const PER_QUERY_MAX_CONFLICTS: u64 = 5000;

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

/// One available LHS memory chunk (`ptsTo` or `ptsToUninit`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LhsChunk {
    pub slot: usize,
    pub base: String,
    pub len: String,
    pub kind: String,
    pub frac: String,
}

/// One target memory chunk to match or carve from the LHS.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TargetChunk {
    pub target_idx: usize,
    pub base: String,
    pub len: String,
    pub kind: String,
    pub frac: String,
}

/// JSON request accepted by `bv-smt --plan-spatial`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpatialRequest {
    #[serde(default)]
    pub smt_context: String,
    pub lhs: Vec<LhsChunk>,
    pub targets: Vec<TargetChunk>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

/// One verified spatial-carving / coalescing plan for a target chunk.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpatialPlan {
    pub target_idx: usize,
    pub src_slots: Vec<usize>,
    pub rel_offset_const: Option<u64>,
    pub exact_match: bool,
    pub prefix_zero: bool,
    pub suffix_zero: bool,
}

/// JSON response emitted by `bv-smt --plan-spatial`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpatialResponse {
    pub plans: Vec<SpatialPlan>,
}

/// Concrete model values extracted once from a SAT model of `smt_context`.
struct ConcreteModel {
    lhs_base: Vec<BigInt>,
    lhs_len: Vec<BigInt>,
    dst_base: Vec<BigInt>,
    dst_len: Vec<BigInt>,
}

/// Parse `(_ bv<N> 64)` or `#x...` or `#b...` from a `bv-smt` model string.
fn parse_model_bv(s: &str) -> Option<BigInt> {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix("(_ bv") {
        let num_str = rest.split_whitespace().next()?;
        return BigInt::parse_dec(num_str);
    }
    if let Some(hex) = trimmed.strip_prefix("#x") {
        return BigInt::parse_hex(hex);
    }
    if let Some(bin) = trimmed.strip_prefix("#b") {
        return BigInt::parse_bin(bin);
    }
    None
}

/// Parse an `Int` value (including `(- N)`) from a `bv-smt` model string.
fn parse_model_int(s: &str) -> Option<BigInt> {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix("(- ") {
        let inner = rest.strip_suffix(')')?.trim();
        let pos = BigInt::parse_dec(inner)?;
        return Some(-&pos);
    }
    if let Some(neg) = trimmed.strip_prefix('-') {
        let pos = BigInt::parse_dec(neg.trim())?;
        return Some(-&pos);
    }
    BigInt::parse_dec(trimmed)
}

fn remaining_query_ms(deadline: Instant) -> Option<u64> {
    let now = Instant::now();
    if now >= deadline {
        return None;
    }
    let rem = deadline.saturating_duration_since(now).as_millis() as u64;
    Some(rem.clamp(1, PER_QUERY_TIMEOUT_MS))
}

/// Cached SMT validity checker backed by `bv-smt`.
struct SmtChecker<'a> {
    smt_context: &'a str,
    deadline: Instant,
    cache: HashMap<String, bool>,
}

impl<'a> SmtChecker<'a> {
    fn new(smt_context: &'a str, deadline: Instant) -> Self {
        Self { smt_context, deadline, cache: HashMap::new() }
    }

    fn timed_out(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// Return `true` iff `smt_context |= goal_expr` (i.e. `smt_context ∧ ¬goal_expr` is UNSAT).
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
}

/// Solve `smt_context` once with proxy constants for every LHS and target `(base, len)`
/// to obtain a concrete model for O(N) filtering and candidate offset extraction.
fn sample_model(req: &SpatialRequest, deadline: Instant) -> Option<ConcreteModel> {
    let q_ms = remaining_query_ms(deadline)?;
    let mut script = String::with_capacity(req.smt_context.len() + 256);
    script.push_str(&req.smt_context);
    script.push('\n');
    for (i, c) in req.lhs.iter().enumerate() {
        script.push_str(&format!(
            "(declare-const __sp_lb_{i} (_ BitVec 64))\n(assert (= __sp_lb_{i} {}))\n",
            c.base
        ));
        script.push_str(&format!(
            "(declare-const __sp_ll_{i} Int)\n(assert (= __sp_ll_{i} {}))\n",
            c.len
        ));
    }
    for (j, t) in req.targets.iter().enumerate() {
        script.push_str(&format!(
            "(declare-const __sp_tb_{j} (_ BitVec 64))\n(assert (= __sp_tb_{j} {}))\n",
            t.base
        ));
        script.push_str(&format!(
            "(declare-const __sp_tl_{j} Int)\n(assert (= __sp_tl_{j} {}))\n",
            t.len
        ));
    }
    script.push_str("(check-sat)\n(get-model)\n");

    let mut prob = parse_smt2(&script).ok()?;
    let cfg = SolverConfig {
        max_conflicts: PER_QUERY_MAX_CONFLICTS,
        timeout_ms: Some(q_ms),
        enable_bitblast: true,
        verify_output_proof: false,
        ..SolverConfig::default()
    };
    let SolveResult::Sat { model } = solve_problem(&mut prob, &cfg).ok()? else {
        return None;
    };

    let mut lhs_base = Vec::with_capacity(req.lhs.len());
    let mut lhs_len = Vec::with_capacity(req.lhs.len());
    for i in 0..req.lhs.len() {
        lhs_base.push(parse_model_bv(model.get(&format!("__sp_lb_{i}"))?)?.mod_pow2(64));
        lhs_len.push(parse_model_int(model.get(&format!("__sp_ll_{i}"))?)?);
    }
    let mut dst_base = Vec::with_capacity(req.targets.len());
    let mut dst_len = Vec::with_capacity(req.targets.len());
    for j in 0..req.targets.len() {
        dst_base.push(parse_model_bv(model.get(&format!("__sp_tb_{j}"))?)?.mod_pow2(64));
        dst_len.push(parse_model_int(model.get(&format!("__sp_tl_{j}"))?)?);
    }

    Some(ConcreteModel { lhs_base, lhs_len, dst_base, dst_len })
}

/// Format an SMT-LIB2 `(_ BitVec 64)` offset expression for an `Int` length.
fn int_len_to_bv64(len_expr: &str) -> String {
    if let Ok(n) = len_expr.trim().parse::<u128>() {
        let masked = (n & u64::MAX as u128) as u64;
        format!("(_ bv{masked} 64)")
    } else {
        format!("((_ int2bv 64) {len_expr})")
    }
}

/// Format the sum of one or more `Int` length expressions, folding pure literals.
fn sum_len_exprs(lens: &[&str]) -> String {
    assert!(!lens.is_empty());
    let mut const_sum: Option<i128> = Some(0);
    for l in lens {
        if let Some(acc) = const_sum {
            if let Ok(v) = l.trim().parse::<i128>() {
                const_sum = acc.checked_add(v);
            } else {
                const_sum = None;
            }
        }
    }
    if let Some(total) = const_sum {
        return total.to_string();
    }
    let mut acc = lens[0].to_string();
    for l in &lens[1..] {
        acc = format!("(+ {acc} {l})");
    }
    acc
}

/// Result of checking whether a target fits inside a source `(base, len)`.
#[derive(Clone, Debug)]
struct MatchInfo {
    rel_offset_const: Option<u64>,
    exact_match: bool,
    prefix_zero: bool,
    suffix_zero: bool,
}

/// Compute `(dst - src) mod 2^64` as a `BigInt` in `[0, 2^64)`.
fn bv64_sub_mod(dst: &BigInt, src: &BigInt) -> BigInt {
    (dst - src).mod_pow2(64)
}

/// Check exact match: `src_base = dst_base ∧ src_len = dst_len`.
fn check_exact_match(
    checker: &mut SmtChecker<'_>,
    src_base: &str,
    src_len: &str,
    dst_base: &str,
    dst_len: &str,
    model_hint: Option<(&BigInt, &BigInt, &BigInt, &BigInt)>,
) -> bool {
    if let Some((sb, sl, db, dl)) = model_hint
        && (sb != db || sl != dl)
    {
        return false;
    }
    let base_eq = src_base.trim() == dst_base.trim()
        || checker.check_valid(&format!("(= {dst_base} {src_base})"));
    if !base_eq {
        return false;
    }
    src_len.trim() == dst_len.trim() || checker.check_valid(&format!("(= {dst_len} {src_len})"))
}

/// Check containment of `(dst_base, dst_len)` inside `(src_base, src_len)` via constant or
/// symbolic offset verification.
fn check_containment(
    checker: &mut SmtChecker<'_>,
    src_base: &str,
    src_len: &str,
    dst_base: &str,
    dst_len: &str,
    model_hint: Option<(&BigInt, &BigInt, &BigInt, &BigInt)>,
) -> Option<MatchInfo> {
    let mut candidate_const: Option<u64> = None;
    if let Some((sb, sl, db, dl)) = model_hint {
        let diff = bv64_sub_mod(db, sb);
        // Sound model filter: if `bv2nat(dst - src) + dst_len > src_len` in ANY model of
        // `smt_context`, containment cannot be valid.
        if &(&diff + dl) > sl {
            return None;
        }
        candidate_const = diff.to_u64();
    }

    // 1. Check zero-offset (either from model hint `0`, syntactic base equality, or no model).
    let try_zero =
        candidate_const == Some(0) || candidate_const.is_none() || src_base.trim() == dst_base.trim();
    if try_zero {
        let base_eq = src_base.trim() == dst_base.trim()
            || checker.check_valid(&format!("(= {dst_base} {src_base})"));
        if base_eq {
            let exact_len = src_len.trim() == dst_len.trim()
                || checker.check_valid(&format!("(= {dst_len} {src_len})"));
            if exact_len {
                return Some(MatchInfo {
                    rel_offset_const: Some(0),
                    exact_match: true,
                    prefix_zero: true,
                    suffix_zero: true,
                });
            }
            if checker.check_valid(&format!("(<= {dst_len} {src_len})")) {
                return Some(MatchInfo {
                    rel_offset_const: Some(0),
                    exact_match: false,
                    prefix_zero: true,
                    suffix_zero: false,
                });
            }
            return None;
        }
    }

    // 2. Check positive constant offset `c` suggested by the concrete model.
    if let Some(c) = candidate_const
        && c > 0
    {
        let base_ok =
            checker.check_valid(&format!("(= {dst_base} (bvadd {src_base} (_ bv{c} 64)))"));
        if base_ok {
            let fits = checker.check_valid(&format!("(<= (+ {c} {dst_len}) {src_len})"));
            if fits {
                let suffix_zero =
                    checker.check_valid(&format!("(= (+ {c} {dst_len}) {src_len})"));
                return Some(MatchInfo {
                    rel_offset_const: Some(c),
                    exact_match: false,
                    prefix_zero: false,
                    suffix_zero,
                });
            }
            // Offset is provably constant `c`, so symbolic offset cannot fit either.
            return None;
        }
    }

    // 3. Symbolic offset: `rel_off = (bv2nat (bvsub dst_base src_base))`.
    // Note: in `BitVec 64`, `bv2nat(bvsub dst src) < 2^64` and
    // `bvadd src ((_ int2bv 64) (bv2nat (bvsub dst src))) = dst` are identities.
    let rel_off = format!("(bv2nat (bvsub {dst_base} {src_base}))");
    if !checker.check_valid(&format!("(<= (+ {rel_off} {dst_len}) {src_len})")) {
        return None;
    }
    let prefix_zero =
        src_base.trim() == dst_base.trim() || checker.check_valid(&format!("(= {dst_base} {src_base})"));
    let suffix_zero = checker.check_valid(&format!("(= (+ {rel_off} {dst_len}) {src_len})"));
    let rel_offset_const = if prefix_zero { Some(0) } else { None };
    let exact_match = prefix_zero && suffix_zero;
    Some(MatchInfo { rel_offset_const, exact_match, prefix_zero, suffix_zero })
}

/// Which `(kind, frac)` groups are compatible with a target, in preference order.
fn compatible_groups(dst: &TargetChunk) -> Vec<(&str, &str)> {
    let mut groups = vec![(dst.kind.as_str(), dst.frac.as_str())];
    if dst.kind == "ptsToUninit" && dst.frac == "full" {
        groups.push(("ptsTo", "full"));
    }
    groups
}

/// Discover maximal contiguous chains among `group_indices` (indices into `req.lhs`).
fn build_contiguous_chains(
    req: &SpatialRequest,
    group_indices: &[usize],
    model: Option<&ConcreteModel>,
    checker: &mut SmtChecker<'_>,
) -> Vec<Vec<usize>> {
    if group_indices.len() < 2 {
        return Vec::new();
    }

    // Group candidate targets by their concrete model base address for O(N) adjacency discovery.
    let mut by_addr: HashMap<BigInt, Vec<usize>> = HashMap::new();
    if let Some(m) = model {
        for &idx in group_indices {
            by_addr.entry(m.lhs_base[idx].clone()).or_default().push(idx);
        }
    }

    let mut next_edge: HashMap<usize, usize> = HashMap::new();
    let mut has_prev: HashSet<usize> = HashSet::new();

    for &i in group_indices {
        if checker.timed_out() {
            break;
        }
        let candidates: Vec<usize> = if let Some(m) = model {
            let end_addr = (&m.lhs_base[i] + &m.lhs_len[i]).mod_pow2(64);
            by_addr
                .get(&end_addr)
                .map(|v| v.iter().copied().filter(|&j| j != i).collect())
                .unwrap_or_default()
        } else if group_indices.len() <= 16 {
            group_indices.iter().copied().filter(|&j| j != i).collect()
        } else {
            Vec::new()
        };

        let len_bv = int_len_to_bv64(&req.lhs[i].len);
        for j in candidates {
            if has_prev.contains(&j) {
                continue;
            }
            // Prevent cycles back to `i`.
            let mut cur = j;
            let mut creates_cycle = false;
            while let Some(&nxt) = next_edge.get(&cur) {
                if nxt == i {
                    creates_cycle = true;
                    break;
                }
                cur = nxt;
            }
            if creates_cycle {
                continue;
            }
            let goal = format!("(= {} (bvadd {} {}))", req.lhs[j].base, req.lhs[i].base, len_bv);
            if checker.check_valid(&goal) {
                next_edge.insert(i, j);
                has_prev.insert(j);
                break;
            }
        }
    }

    let mut chains = Vec::new();
    let mut visited = HashSet::new();
    for &start in group_indices {
        if has_prev.contains(&start) || visited.contains(&start) {
            continue;
        }
        let mut chain = Vec::new();
        let mut cur = Some(start);
        while let Some(node) = cur {
            if !visited.insert(node) {
                break;
            }
            chain.push(node);
            cur = next_edge.get(&node).copied();
        }
        if chain.len() >= 2 {
            chains.push(chain);
        }
    }
    chains
}

/// Test containment in a contiguous chain and prune it to the minimal covering sub-range `[a..=b]`.
fn match_and_prune_chain(
    req: &SpatialRequest,
    chain: &[usize],
    target_pos: usize,
    model: Option<&ConcreteModel>,
    checker: &mut SmtChecker<'_>,
) -> Option<(Vec<usize>, MatchInfo)> {
    let dst = &req.targets[target_pos];

    let check_subchain = |a: usize, b: usize, checker: &mut SmtChecker<'_>| -> Option<MatchInfo> {
        let base = &req.lhs[chain[a]].base;
        let lens: Vec<&str> = chain[a..=b].iter().map(|&idx| req.lhs[idx].len.as_str()).collect();
        let total_len = sum_len_exprs(&lens);
        let hint_storage = model.map(|m| {
            let mut sum = BigInt::zero();
            for &idx in &chain[a..=b] {
                sum = &sum + &m.lhs_len[idx];
            }
            (m.lhs_base[chain[a]].clone(), sum, m.dst_base[target_pos].clone(), m.dst_len[target_pos].clone())
        });
        let hint_ref = hint_storage.as_ref().map(|(sb, sl, db, dl)| (sb, sl, db, dl));
        check_containment(checker, base, &total_len, &dst.base, &dst.len, hint_ref)
    };

    let mut a = 0usize;
    let mut b = chain.len() - 1;
    let mut best = check_subchain(a, b, checker)?;

    // Prune prefix chunks while target remains contained.
    while a < b && !checker.timed_out() {
        if let Some(m_info) = check_subchain(a + 1, b, checker) {
            a += 1;
            best = m_info;
        } else {
            break;
        }
    }

    // Prune suffix chunks while target remains contained.
    while a < b && !checker.timed_out() {
        if let Some(m_info) = check_subchain(a, b - 1, checker) {
            b -= 1;
            best = m_info;
        } else {
            break;
        }
    }

    let indices: Vec<usize> = chain[a..=b].to_vec();
    Some((indices, best))
}

/// Plan exact matches, sub-slice carvings, and multi-chunk coalescings for all targets.
pub fn plan_spatial(req: &SpatialRequest) -> SpatialResponse {
    let timeout_ms = if req.timeout_ms == 0 { DEFAULT_TIMEOUT_MS } else { req.timeout_ms };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    if req.lhs.is_empty() || req.targets.is_empty() {
        return SpatialResponse { plans: Vec::new() };
    }

    let model = sample_model(req, deadline);
    let mut checker = SmtChecker::new(&req.smt_context, deadline);

    let mut used_lhs: HashSet<usize> = HashSet::new();
    let mut matched_targets: Vec<Option<SpatialPlan>> = vec![None; req.targets.len()];

    // Pass 1: Exact single-chunk matches first so exact slots are never consumed by carves.
    for (t_pos, dst) in req.targets.iter().enumerate() {
        if checker.timed_out() {
            break;
        }
        'exact: for (req_kind, req_frac) in compatible_groups(dst) {
            for (i, src) in req.lhs.iter().enumerate() {
                if used_lhs.contains(&i) || src.kind != req_kind || src.frac != req_frac {
                    continue;
                }
                let hint = model.as_ref().map(|m| {
                    (&m.lhs_base[i], &m.lhs_len[i], &m.dst_base[t_pos], &m.dst_len[t_pos])
                });
                if check_exact_match(&mut checker, &src.base, &src.len, &dst.base, &dst.len, hint) {
                    used_lhs.insert(i);
                    matched_targets[t_pos] = Some(SpatialPlan {
                        target_idx: dst.target_idx,
                        src_slots: vec![src.slot],
                        rel_offset_const: Some(0),
                        exact_match: true,
                        prefix_zero: true,
                        suffix_zero: true,
                    });
                    break 'exact;
                }
            }
        }
    }

    // Pass 2: Single-chunk containment carving (constant or symbolic offset).
    for (t_pos, dst) in req.targets.iter().enumerate() {
        if matched_targets[t_pos].is_some() || checker.timed_out() {
            continue;
        }
        'carve: for (req_kind, req_frac) in compatible_groups(dst) {
            for (i, src) in req.lhs.iter().enumerate() {
                if used_lhs.contains(&i) || src.kind != req_kind || src.frac != req_frac {
                    continue;
                }
                let hint = model.as_ref().map(|m| {
                    (&m.lhs_base[i], &m.lhs_len[i], &m.dst_base[t_pos], &m.dst_len[t_pos])
                });
                if let Some(info) =
                    check_containment(&mut checker, &src.base, &src.len, &dst.base, &dst.len, hint)
                {
                    used_lhs.insert(i);
                    matched_targets[t_pos] = Some(SpatialPlan {
                        target_idx: dst.target_idx,
                        src_slots: vec![src.slot],
                        rel_offset_const: info.rel_offset_const,
                        exact_match: info.exact_match,
                        prefix_zero: info.prefix_zero,
                        suffix_zero: info.suffix_zero,
                    });
                    break 'carve;
                }
            }
        }
    }

    // Pass 3: Multi-chunk contiguous coalescing + minimal sub-range carving.
    let has_unmatched = matched_targets.iter().any(Option::is_none);
    if has_unmatched && !checker.timed_out() {
        // Cache discovered chains per `(kind, frac)` group; rebuild only if a slot gets consumed.
        for (t_pos, dst) in req.targets.iter().enumerate() {
            if matched_targets[t_pos].is_some() || checker.timed_out() {
                continue;
            }
            'coalesce: for (req_kind, req_frac) in compatible_groups(dst) {
                let avail: Vec<usize> = req
                    .lhs
                    .iter()
                    .enumerate()
                    .filter(|(i, s)| {
                        !used_lhs.contains(i) && s.kind == req_kind && s.frac == req_frac
                    })
                    .map(|(i, _)| i)
                    .collect();
                if avail.len() < 2 {
                    continue;
                }
                let chains = build_contiguous_chains(req, &avail, model.as_ref(), &mut checker);
                for chain in &chains {
                    if checker.timed_out() {
                        break;
                    }
                    if let Some((indices, info)) =
                        match_and_prune_chain(req, chain, t_pos, model.as_ref(), &mut checker)
                    {
                        for &idx in &indices {
                            used_lhs.insert(idx);
                        }
                        let slots: Vec<usize> =
                            indices.iter().map(|&idx| req.lhs[idx].slot).collect();
                        matched_targets[t_pos] = Some(SpatialPlan {
                            target_idx: dst.target_idx,
                            src_slots: slots,
                            rel_offset_const: info.rel_offset_const,
                            exact_match: info.exact_match,
                            prefix_zero: info.prefix_zero,
                            suffix_zero: info.suffix_zero,
                        });
                        break 'coalesce;
                    }
                }
            }
        }
    }

    let plans = matched_targets.into_iter().flatten().collect();
    SpatialResponse { plans }
}
