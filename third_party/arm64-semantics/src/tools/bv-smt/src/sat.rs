// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! CDCL(T) SAT core with exact reverse-unit-propagation (RUP) hint logging.

use crate::ast::{Lit, TermId};
use crate::proof::{ProofLog, ProofRule, StepId};
use std::collections::HashMap;
use std::time::Instant;

/// Result returned by a theory solver callback during CDCL(T) search.
#[derive(Clone, Debug)]
pub enum TheoryResult {
    /// Current trail is theory-consistent (so far).
    Consistent,
    /// Theory conflict clauses, unit propagations, or splitting lemmas to add to the SAT core.
    AddClauses(Vec<(Vec<Lit>, StepId)>),
    /// Theory solver hit a resource limit or encountered an incomplete fragment.
    Unknown(String),
}

/// Outcome of `SatSolver::solve_with_theory`.
#[derive(Clone, Debug)]
pub enum SatOutcome {
    Sat,
    Unsat(StepId),
    Unknown(String),
}

#[derive(Clone, Debug)]
struct Clause {
    lits: Vec<Lit>,
    step_id: StepId,
}

enum ClauseAction {
    Ok,
    Unsat(StepId),
    Conflict(usize),
}

const VAR_DECAY: f64 = 0.95;

/// Proof-producing CDCL(T) SAT solver.
#[derive(Clone, Debug)]
pub struct SatSolver {
    term_to_var: HashMap<TermId, usize>,
    var_to_term: Vec<TermId>,
    assigns: Vec<Option<bool>>,
    level: Vec<usize>,
    reason: Vec<Option<usize>>,
    trail_pos: Vec<usize>,
    activity: Vec<f64>,
    phase: Vec<bool>,
    var_inc: f64,

    trail: Vec<Lit>,
    trail_lim: Vec<usize>,
    qhead: usize,

    clauses: Vec<Clause>,
    watches: Vec<Vec<usize>>,
    unsat_step: Option<StepId>,
}

impl Default for SatSolver {
    fn default() -> Self {
        Self::new()
    }
}

impl SatSolver {
    pub fn new() -> Self {
        Self {
            term_to_var: HashMap::new(),
            var_to_term: Vec::new(),
            assigns: Vec::new(),
            level: Vec::new(),
            reason: Vec::new(),
            trail_pos: Vec::new(),
            activity: Vec::new(),
            phase: Vec::new(),
            var_inc: 1.0,
            trail: Vec::new(),
            trail_lim: Vec::new(),
            qhead: 0,
            clauses: Vec::new(),
            watches: Vec::new(),
            unsat_step: None,
        }
    }

    /// Ensure `term` has a SAT variable index and return it.
    pub fn ensure_var(&mut self, term: TermId) -> usize {
        if let Some(&v) = self.term_to_var.get(&term) {
            return v;
        }
        let v = self.var_to_term.len();
        self.term_to_var.insert(term, v);
        self.var_to_term.push(term);
        self.assigns.push(None);
        self.level.push(0);
        self.reason.push(None);
        self.trail_pos.push(0);
        self.activity.push(0.0);
        self.phase.push(true);
        // Two watch lists per variable: positive at `2*v`, negative at `2*v + 1`.
        self.watches.push(Vec::new());
        self.watches.push(Vec::new());
        v
    }

    #[inline]
    fn var_of(&self, term: TermId) -> usize {
        self.term_to_var[&term]
    }

    #[inline]
    fn lit_code(&self, lit: Lit) -> usize {
        let v = self.var_of(lit.term);
        (v << 1) | usize::from(!lit.pos)
    }

    /// Current truth value of `lit` under the active trail, or `None` if unassigned.
    pub fn value(&self, lit: Lit) -> Option<bool> {
        let &v = self.term_to_var.get(&lit.term)?;
        self.assigns[v].map(|val| if lit.pos { val } else { !val })
    }

    /// Active assignment trail.
    pub fn trail(&self) -> &[Lit] {
        &self.trail
    }

    /// Current decision level (`0` at root).
    pub fn current_level(&self) -> usize {
        self.trail_lim.len()
    }

    fn new_decision_level(&mut self) {
        self.trail_lim.push(self.trail.len());
    }

    fn enqueue(&mut self, lit: Lit, reason: Option<usize>) {
        let v = self.var_of(lit.term);
        debug_assert!(self.assigns[v].is_none(), "double enqueue of var {v}");
        self.assigns[v] = Some(lit.pos);
        self.level[v] = self.current_level();
        self.reason[v] = reason;
        self.trail_pos[v] = self.trail.len();
        self.phase[v] = lit.pos;
        self.trail.push(lit);
    }

    fn backtrack(&mut self, target_level: usize) {
        if self.current_level() <= target_level {
            return;
        }
        let lim = self.trail_lim[target_level];
        while self.trail.len() > lim {
            let lit = self.trail.pop().expect("trail longer than lim");
            let v = self.var_of(lit.term);
            self.assigns[v] = None;
            self.reason[v] = None;
            self.level[v] = 0;
            self.phase[v] = lit.pos;
        }
        self.trail_lim.truncate(target_level);
        self.qhead = self.qhead.min(self.trail.len());
    }

    fn bump_var_activity(&mut self, var: usize) {
        self.activity[var] += self.var_inc;
        if self.activity[var] > 1e100 {
            for a in &mut self.activity {
                *a *= 1e-100;
            }
            self.var_inc *= 1e-100;
        }
    }

    fn decay_var_activity(&mut self) {
        self.var_inc /= VAR_DECAY;
    }

    /// Deduplicate literals, register all variables, and reject tautologies (`l` and `!l`).
    fn normalize_clause(&mut self, clause: Vec<Lit>) -> Option<Vec<Lit>> {
        if clause.len() <= 32 {
            let mut out = Vec::with_capacity(clause.len());
            for lit in clause {
                self.ensure_var(lit.term);
                if out.contains(&lit.invert()) {
                    return None;
                }
                if !out.contains(&lit) {
                    out.push(lit);
                }
            }
            Some(out)
        } else {
            let mut seen: HashMap<TermId, bool> = HashMap::with_capacity(clause.len());
            let mut out = Vec::with_capacity(clause.len());
            for lit in clause {
                self.ensure_var(lit.term);
                if let Some(&prev_pos) = seen.get(&lit.term) {
                    if prev_pos != lit.pos {
                        return None;
                    }
                } else {
                    seen.insert(lit.term, lit.pos);
                    out.push(lit);
                }
            }
            Some(out)
        }
    }

    fn push_clause(&mut self, lits: Vec<Lit>, step_id: StepId, attach_watches: bool) -> usize {
        let cidx = self.clauses.len();
        if attach_watches && lits.len() >= 2 {
            let w0 = self.lit_code(lits[0]);
            let w1 = self.lit_code(lits[1]);
            self.watches[w0].push(cidx);
            self.watches[w1].push(cidx);
        }
        self.clauses.push(Clause { lits, step_id });
        cidx
    }

    /// Add an input or derived clause to the SAT solver.
    ///
    /// At decision level 0, unit clauses are immediately propagated and any contradiction
    /// logs an exact RUP refutation (`[]`) and returns `Err(empty_step_id)`.
    pub fn add_clause(
        &mut self,
        clause: Vec<Lit>,
        step_id: StepId,
        proof: &mut ProofLog,
    ) -> Result<(), StepId> {
        if let Some(empty_id) = self.unsat_step {
            return Err(empty_id);
        }

        match self.add_clause_during_search(clause, step_id, proof) {
            ClauseAction::Ok => {}
            ClauseAction::Unsat(empty_id) => {
                self.unsat_step = Some(empty_id);
                return Err(empty_id);
            }
            ClauseAction::Conflict(confl_idx) => {
                if self.current_level() == 0 {
                    let empty_id = self.analyze_level0_conflict(confl_idx, proof);
                    self.unsat_step = Some(empty_id);
                    return Err(empty_id);
                } else {
                    self.handle_conflict(confl_idx, proof);
                }
            }
        }

        if self.current_level() == 0 {
            if let Some(confl_idx) = self.propagate() {
                let empty_id = self.analyze_level0_conflict(confl_idx, proof);
                self.unsat_step = Some(empty_id);
                return Err(empty_id);
            }
        }

        Ok(())
    }

    /// Add a clause at any decision level while maintaining watched-literal and RUP invariants.
    fn add_clause_during_search(
        &mut self,
        clause: Vec<Lit>,
        step_id: StepId,
        proof: &mut ProofLog,
    ) -> ClauseAction {
        let Some(mut lits) = self.normalize_clause(clause) else {
            return ClauseAction::Ok;
        };

        if lits.is_empty() {
            return ClauseAction::Unsat(step_id);
        }

        if lits.len() == 1 {
            let u = lits[0];
            let uv = self.var_of(u.term);
            if let Some(val) = self.value(u) {
                if self.level[uv] == 0 {
                    if val {
                        // Already satisfied at level 0.
                        return ClauseAction::Ok;
                    } else {
                        // Direct contradiction with level-0 unit.
                        let cidx = self.push_clause(lits, step_id, false);
                        let empty_id = self.analyze_level0_conflict(cidx, proof);
                        return ClauseAction::Unsat(empty_id);
                    }
                }
            }
            // Unit clause is globally true: assert it at level 0.
            self.backtrack(0);
            let cidx = self.push_clause(lits, step_id, false);
            self.enqueue(u, Some(cidx));
            return ClauseAction::Ok;
        }

        // Partition literals by truth value under the current trail.
        let mut true_min: Option<(usize, usize)> = None; // (idx, level)
        let mut unassigned: Vec<usize> = Vec::new();
        let mut false_max: Option<(usize, usize)> = None; // (idx, level)
        let mut second_true: Option<usize> = None;

        for (i, &lit) in lits.iter().enumerate() {
            match self.value(lit) {
                Some(true) => {
                    let lvl = self.level[self.var_of(lit.term)];
                    match true_min {
                        None => true_min = Some((i, lvl)),
                        Some((best_i, best_lvl)) => {
                            if lvl < best_lvl {
                                second_true = Some(best_i);
                                true_min = Some((i, lvl));
                            } else if second_true.is_none() {
                                second_true = Some(i);
                            }
                        }
                    }
                }
                None => unassigned.push(i),
                Some(false) => {
                    let lvl = self.level[self.var_of(lit.term)];
                    match false_max {
                        None => false_max = Some((i, lvl)),
                        Some((_, best_lvl)) if lvl > best_lvl => false_max = Some((i, lvl)),
                        _ => {}
                    }
                }
            }
        }

        // Case 1: At least one TRUE literal.
        if let Some((t_idx, min_true_lvl)) = true_min {
            if min_true_lvl == 0 {
                // Permanently satisfied at level 0.
                return ClauseAction::Ok;
            }
            if let Some(other_idx) = second_true.or_else(|| unassigned.first().copied()) {
                // Watch `t` and another non-false literal.
                lits.swap(0, t_idx);
                let adjusted_other = if other_idx == 0 { t_idx } else { other_idx };
                lits.swap(1, adjusted_other);
                self.push_clause(lits, step_id, true);
                return ClauseAction::Ok;
            }
            // All other literals are FALSE.
            let (f_idx, max_false_lvl) = false_max.expect("len >= 2 with 1 true and 0 unassigned");
            lits.swap(0, t_idx);
            let adjusted_f = if f_idx == 0 { t_idx } else { f_idx };
            lits.swap(1, adjusted_f);
            if max_false_lvl >= min_true_lvl {
                self.push_clause(lits, step_id, true);
                return ClauseAction::Ok;
            }
            // This clause forces `lits[0]` at a strictly lower level (`max_false_lvl`).
            self.backtrack(max_false_lvl);
            let forced = lits[0];
            let cidx = self.push_clause(lits, step_id, true);
            self.enqueue(forced, Some(cidx));
            return ClauseAction::Ok;
        }

        // Case 2: No TRUE literals, >= 2 UNASSIGNED literals.
        if unassigned.len() >= 2 {
            let u0 = unassigned[0];
            let u1 = unassigned[1];
            lits.swap(0, u0);
            let adjusted_u1 = if u1 == 0 { u0 } else { u1 };
            lits.swap(1, adjusted_u1);
            self.push_clause(lits, step_id, true);
            return ClauseAction::Ok;
        }

        // Case 3: No TRUE literals, exactly 1 UNASSIGNED literal (unit under current trail).
        if unassigned.len() == 1 {
            let u_idx = unassigned[0];
            let (f_idx, max_false_lvl) = false_max.expect("len >= 2 with 1 unassigned");
            lits.swap(0, u_idx);
            let adjusted_f = if f_idx == 0 { u_idx } else { f_idx };
            lits.swap(1, adjusted_f);

            if max_false_lvl < self.current_level() {
                self.backtrack(max_false_lvl);
            }
            let unit_lit = lits[0];
            let cidx = self.push_clause(lits, step_id, true);
            self.enqueue(unit_lit, Some(cidx));
            return ClauseAction::Ok;
        }

        // Case 4: All literals are FALSE (conflict clause).
        let mut best0 = 0;
        for i in 1..lits.len() {
            if self.level[self.var_of(lits[i].term)] > self.level[self.var_of(lits[best0].term)] {
                best0 = i;
            }
        }
        lits.swap(0, best0);
        let max_lvl = self.level[self.var_of(lits[0].term)];

        let mut best1 = 1;
        for i in 2..lits.len() {
            if self.level[self.var_of(lits[i].term)] > self.level[self.var_of(lits[best1].term)] {
                best1 = i;
            }
        }
        lits.swap(1, best1);

        if max_lvl == 0 {
            let cidx = self.push_clause(lits, step_id, false);
            let empty_id = self.analyze_level0_conflict(cidx, proof);
            return ClauseAction::Unsat(empty_id);
        }

        if max_lvl < self.current_level() {
            self.backtrack(max_lvl);
        }
        let cidx = self.push_clause(lits, step_id, true);
        ClauseAction::Conflict(cidx)
    }

    /// Two-watched-literals Boolean Constraint Propagation.
    fn propagate(&mut self) -> Option<usize> {
        while self.qhead < self.trail.len() {
            let p = self.trail[self.qhead];
            self.qhead += 1;
            let false_lit = p.invert();
            let wcode = self.lit_code(false_lit);

            let mut ws = std::mem::take(&mut self.watches[wcode]);
            let mut keep = 0;
            let mut confl: Option<usize> = None;

            let mut i = 0;
            while i < ws.len() {
                let cidx = ws[i];
                i += 1;

                if self.clauses[cidx].lits[0] == false_lit {
                    self.clauses[cidx].lits.swap(0, 1);
                }
                debug_assert_eq!(self.clauses[cidx].lits[1], false_lit);

                let first = self.clauses[cidx].lits[0];
                if self.value(first) == Some(true) {
                    ws[keep] = cidx;
                    keep += 1;
                    continue;
                }

                let mut found = false;
                let len = self.clauses[cidx].lits.len();
                for k in 2..len {
                    let cand = self.clauses[cidx].lits[k];
                    if self.value(cand) != Some(false) {
                        self.clauses[cidx].lits.swap(1, k);
                        let new_wcode = self.lit_code(cand);
                        self.watches[new_wcode].push(cidx);
                        found = true;
                        break;
                    }
                }

                if found {
                    continue;
                }

                ws[keep] = cidx;
                keep += 1;

                if self.value(first) == Some(false) {
                    confl = Some(cidx);
                    while i < ws.len() {
                        ws[keep] = ws[i];
                        keep += 1;
                        i += 1;
                    }
                    break;
                } else {
                    self.enqueue(first, Some(cidx));
                }
            }

            ws.truncate(keep);
            debug_assert!(self.watches[wcode].is_empty());
            self.watches[wcode] = ws;

            if confl.is_some() {
                return confl;
            }
        }
        None
    }

    /// Analyze a conflict at decision level 0 and emit a RUP proof of the empty clause `[]`.
    fn analyze_level0_conflict(&self, confl_idx: usize, proof: &mut ProofLog) -> StepId {
        if self.clauses[confl_idx].lits.is_empty() {
            return self.clauses[confl_idx].step_id;
        }

        let num_vars = self.var_to_term.len();
        let mut in_l0 = vec![false; num_vars];
        let mut stack = Vec::new();
        for &lit in &self.clauses[confl_idx].lits {
            let v = self.var_of(lit.term);
            if !in_l0[v] {
                in_l0[v] = true;
                stack.push(v);
            }
        }

        let mut needed = Vec::new();
        while let Some(v) = stack.pop() {
            needed.push(v);
            if let Some(ridx) = self.reason[v] {
                for &lit in &self.clauses[ridx].lits {
                    let u = self.var_of(lit.term);
                    if u != v && !in_l0[u] {
                        in_l0[u] = true;
                        stack.push(u);
                    }
                }
            }
        }

        needed.sort_unstable_by_key(|&v| self.trail_pos[v]);
        let mut hints = Vec::with_capacity(needed.len() + 1);
        for &v in &needed {
            if let Some(ridx) = self.reason[v] {
                hints.push(self.clauses[ridx].step_id);
            }
        }
        hints.push(self.clauses[confl_idx].step_id);

        proof.add(Vec::new(), ProofRule::Rup { hints })
    }

    /// 1-UIP conflict analysis at `current_level() > 0` with exact forward-order RUP hints.
    fn analyze_conflict(
        &mut self,
        confl_idx: usize,
        proof: &mut ProofLog,
    ) -> (Vec<Lit>, usize, StepId) {
        let curr_level = self.current_level();
        debug_assert!(curr_level > 0);

        let num_vars = self.var_to_term.len();
        let mut seen = vec![false; num_vars];
        let mut learned = vec![Lit::pos(TermId(0))]; // slot 0 reserved for 1-UIP literal
        let mut resolved_vars: Vec<usize> = Vec::new();
        let mut level0_vars: Vec<usize> = Vec::new();
        let mut counter: usize = 0;

        let mut cur_clause_idx: Option<usize> = Some(confl_idx);
        let mut skip_var: Option<usize> = None;
        let mut trail_idx = self.trail.len();

        let uip_lit = loop {
            if let Some(cidx) = cur_clause_idx {
                let len = self.clauses[cidx].lits.len();
                for i in 0..len {
                    let lit = self.clauses[cidx].lits[i];
                    let v = self.var_of(lit.term);
                    if Some(v) == skip_var {
                        continue;
                    }
                    if !seen[v] {
                        seen[v] = true;
                        let lvl = self.level[v];
                        if lvl == 0 {
                            level0_vars.push(v);
                        } else if lvl == curr_level {
                            counter += 1;
                            self.bump_var_activity(v);
                        } else {
                            learned.push(lit);
                            self.bump_var_activity(v);
                        }
                    }
                }
            }

            let found_uip = loop {
                trail_idx -= 1;
                let lit = self.trail[trail_idx];
                let v = self.var_of(lit.term);
                if seen[v] && self.level[v] == curr_level {
                    counter -= 1;
                    if counter == 0 {
                        break Some(lit.invert());
                    } else {
                        resolved_vars.push(v);
                        skip_var = Some(v);
                        cur_clause_idx = self.reason[v];
                        debug_assert!(
                            cur_clause_idx.is_some(),
                            "non-UIP variable at curr_level must have a reason clause"
                        );
                        break None;
                    }
                }
            };

            if let Some(uip) = found_uip {
                break uip;
            }
        };

        learned[0] = uip_lit;

        // Collect transitive closure of level-0 antecedents for all level-0 literals resolved away.
        let mut in_l0 = vec![false; num_vars];
        for &v in &level0_vars {
            in_l0[v] = true;
        }
        let mut level0_closure = Vec::new();
        let mut stack = level0_vars;
        while let Some(v) = stack.pop() {
            level0_closure.push(v);
            if let Some(ridx) = self.reason[v] {
                for &lit in &self.clauses[ridx].lits {
                    let u = self.var_of(lit.term);
                    if u != v && !in_l0[u] {
                        debug_assert_eq!(self.level[u], 0);
                        in_l0[u] = true;
                        stack.push(u);
                    }
                }
            }
        }

        // Emit RUP hints in exact forward-propagation order:
        // level-0 units (trail order) -> resolved curr_level propagations (trail order) -> conflict.
        level0_closure.sort_unstable_by_key(|&v| self.trail_pos[v]);
        resolved_vars.sort_unstable_by_key(|&v| self.trail_pos[v]);

        let mut hints = Vec::with_capacity(level0_closure.len() + resolved_vars.len() + 1);
        for &v in &level0_closure {
            if let Some(ridx) = self.reason[v] {
                hints.push(self.clauses[ridx].step_id);
            }
        }
        for &v in &resolved_vars {
            if let Some(ridx) = self.reason[v] {
                hints.push(self.clauses[ridx].step_id);
            }
        }
        hints.push(self.clauses[confl_idx].step_id);

        // Compute assertion (backjump) level and move a literal at that level to `learned[1]`.
        let backjump_level = if learned.len() == 1 {
            0
        } else {
            let mut max_i = 1;
            let mut max_lvl = self.level[self.var_of(learned[1].term)];
            for (i, &lit) in learned.iter().enumerate().skip(2) {
                let lvl = self.level[self.var_of(lit.term)];
                if lvl > max_lvl {
                    max_lvl = lvl;
                    max_i = i;
                }
            }
            learned.swap(1, max_i);
            max_lvl
        };

        self.decay_var_activity();

        let step_id = proof.add(learned.clone(), ProofRule::Rup { hints });
        (learned, backjump_level, step_id)
    }

    /// Analyze conflict at `level > 0`, backjump, add learned clause, and enqueue asserting lit.
    fn handle_conflict(&mut self, confl_idx: usize, proof: &mut ProofLog) {
        let (learned, backjump_level, step_id) = self.analyze_conflict(confl_idx, proof);
        self.backtrack(backjump_level);
        let asserting = learned[0];
        let attach = learned.len() >= 2;
        let cidx = self.push_clause(learned, step_id, attach);
        self.enqueue(asserting, Some(cidx));
    }

    fn pick_branch_var(&self) -> Option<usize> {
        let mut best: Option<usize> = None;
        let mut best_act = f64::NEG_INFINITY;
        for v in 0..self.var_to_term.len() {
            if self.assigns[v].is_none() {
                let act = self.activity[v];
                if act > best_act {
                    best_act = act;
                    best = Some(v);
                }
            }
        }
        best
    }

    /// Run CDCL(T) search with theory callback `check_theory(trail, is_full_assignment, proof)`.
    pub fn solve_with_theory<F>(
        &mut self,
        proof: &mut ProofLog,
        max_conflicts: u64,
        deadline: Option<Instant>,
        mut check_theory: F,
    ) -> SatOutcome
    where
        F: FnMut(&[Lit], bool, &mut ProofLog) -> TheoryResult,
    {
        if let Some(empty_id) = self.unsat_step {
            return SatOutcome::Unsat(empty_id);
        }

        let mut conflicts: u64 = 0;
        let mut restart_limit: u64 = 100;
        let mut conflicts_since_restart: u64 = 0;
        let mut last_partial_trail_len: Option<usize> = None;

        loop {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return SatOutcome::Unknown("timeout".to_string());
            }

            if let Some(confl_idx) = self.propagate() {
                conflicts += 1;
                conflicts_since_restart += 1;
                if self.current_level() == 0 {
                    let empty_id = self.analyze_level0_conflict(confl_idx, proof);
                    self.unsat_step = Some(empty_id);
                    return SatOutcome::Unsat(empty_id);
                }
                if conflicts > max_conflicts {
                    return SatOutcome::Unknown(format!(
                        "SAT conflict limit ({max_conflicts}) exceeded"
                    ));
                }
                self.handle_conflict(confl_idx, proof);
                last_partial_trail_len = None;
                continue;
            }

            let next_var = self.pick_branch_var();
            let is_full = next_var.is_none();

            let should_check = is_full
                || (!self.trail.is_empty() && last_partial_trail_len != Some(self.trail.len()));

            if should_check {
                if !is_full {
                    last_partial_trail_len = Some(self.trail.len());
                }
                let prev_trail_len = self.trail.len();
                let prev_num_vars = self.var_to_term.len();
                let prev_level = self.current_level();

                match check_theory(&self.trail, is_full, proof) {
                    TheoryResult::Unknown(msg) => {
                        return SatOutcome::Unknown(msg);
                    }
                    TheoryResult::Consistent => {
                        if is_full {
                            return SatOutcome::Sat;
                        }
                    }
                    TheoryResult::AddClauses(new_clauses) => {
                        if new_clauses.is_empty() {
                            if is_full {
                                return SatOutcome::Sat;
                            }
                        } else {
                            let mut had_conflict = false;
                            for (cl_idx, (cl, step_id)) in new_clauses.into_iter().enumerate() {
                                if (cl_idx & 0x3f) == 0
                                    && deadline.is_some_and(|d| Instant::now() >= d)
                                {
                                    return SatOutcome::Unknown("timeout".to_string());
                                }
                                match self.add_clause_during_search(cl, step_id, proof) {
                                    ClauseAction::Ok => {}
                                    ClauseAction::Unsat(empty_id) => {
                                        self.unsat_step = Some(empty_id);
                                        return SatOutcome::Unsat(empty_id);
                                    }
                                    ClauseAction::Conflict(confl_idx) => {
                                        conflicts += 1;
                                        conflicts_since_restart += 1;
                                        had_conflict = true;
                                        if self.current_level() == 0 {
                                            let empty_id =
                                                self.analyze_level0_conflict(confl_idx, proof);
                                            self.unsat_step = Some(empty_id);
                                            return SatOutcome::Unsat(empty_id);
                                        }
                                        if conflicts > max_conflicts {
                                            return SatOutcome::Unknown(format!(
                                                "SAT conflict limit ({max_conflicts}) exceeded"
                                            ));
                                        }
                                        self.handle_conflict(confl_idx, proof);
                                    }
                                }
                            }

                            if had_conflict
                                || self.qhead < self.trail.len()
                                || self.trail.len() != prev_trail_len
                                || self.current_level() != prev_level
                                || self.var_to_term.len() != prev_num_vars
                            {
                                last_partial_trail_len = None;
                                continue;
                            }

                            if is_full {
                                return SatOutcome::Sat;
                            }
                        }
                    }
                }
            }

            if conflicts_since_restart >= restart_limit && self.current_level() > 0 {
                self.backtrack(0);
                conflicts_since_restart = 0;
                restart_limit = (restart_limit * 3) / 2 + 1;
                last_partial_trail_len = None;
                continue;
            }

            if let Some(var) = next_var {
                let term = self.var_to_term[var];
                let lit = Lit { term, pos: self.phase[var] };
                self.new_decision_level();
                self.enqueue(lit, None);
            } else {
                return SatOutcome::Sat;
            }
        }
    }
}
