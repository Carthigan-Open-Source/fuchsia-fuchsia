// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Congruence closure with explicit proof-forest explanations (`EufStep`).

use crate::ast::{Lit, Sort, TermDb, TermId, TermKind};
use crate::proof::{BoolAxiomKind, BvRewriteRule, EufStep, ProofLog, ProofRule, StepId};
use std::collections::{HashMap, HashSet, VecDeque};

/// Congruence operator head key (excludes argument `TermId`s, preserves sort/parameters/arity).
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
enum OpKey {
    UfApp { name: String, sort: Sort, arity: usize },
    Ite,
    Eq,
    IntAdd { arity: usize },
    IntSub,
    IntNeg,
    IntMul { arity: usize },
    IntDiv,
    IntMod,
    IntLt,
    IntLe,
    BvAdd,
    BvSub,
    BvNeg,
    BvMul,
    BvUDiv,
    BvURem,
    BvSDiv,
    BvSRem,
    BvSMod,
    BvAnd,
    BvOr,
    BvXor,
    BvNot,
    BvShl,
    BvLShr,
    BvAShr,
    BvConcat,
    BvExtract { hi: u32, lo: u32 },
    BvZeroExt { k: u32 },
    BvSignExt { k: u32 },
    BvRotL { r: u32 },
    BvRotR { r: u32 },
    BvULt,
    BvULe,
    BvSLt,
    BvSLe,
    Bv2Nat,
    Int2Bv { width: u32 },
}

/// Undirected justification edge stored in the proof forest.
#[derive(Clone, Debug)]
enum ProofEdge {
    /// Positive `(= lhs rhs)` literal on the trail (`eq_term` is its `TermId`).
    Assumed { eq_term: TermId, lhs: TermId, rhs: TermId },
    /// Congruence merge between two applications with identical `OpKey` and equal arguments.
    Cong,
}

/// Extract optional congruence `OpKey` and all direct child subterms of a `TermKind`.
fn term_op_and_children(kind: &TermKind) -> (Option<OpKey>, Vec<TermId>) {
    match kind {
        TermKind::BoolConst(_)
        | TermKind::IntConst(_)
        | TermKind::BvConst { .. }
        | TermKind::Var { .. } => (None, Vec::new()),

        TermKind::UfApp { name, args, sort } => {
            let op = if args.is_empty() {
                None
            } else {
                Some(OpKey::UfApp { name: name.clone(), sort: sort.clone(), arity: args.len() })
            };
            (op, args.clone())
        }

        // Boolean connectives: traverse children to register subterms, no EUF congruence.
        TermKind::Not(a) => (None, vec![*a]),
        TermKind::And(xs) | TermKind::Or(xs) => (None, xs.clone()),
        TermKind::Implies(a, b) | TermKind::Xor(a, b) => (None, vec![*a, *b]),

        TermKind::Eq(a, b) => (Some(OpKey::Eq), vec![*a, *b]),
        TermKind::Ite { cond, then_br, else_br } => (Some(OpKey::Ite), vec![*cond, *then_br, *else_br]),

        TermKind::IntAdd(xs) => {
            let op = if xs.is_empty() { None } else { Some(OpKey::IntAdd { arity: xs.len() }) };
            (op, xs.clone())
        }
        TermKind::IntSub(a, b) => (Some(OpKey::IntSub), vec![*a, *b]),
        TermKind::IntNeg(a) => (Some(OpKey::IntNeg), vec![*a]),
        TermKind::IntMul(xs) => {
            let op = if xs.is_empty() { None } else { Some(OpKey::IntMul { arity: xs.len() }) };
            (op, xs.clone())
        }
        TermKind::IntDiv(a, b) => (Some(OpKey::IntDiv), vec![*a, *b]),
        TermKind::IntMod(a, b) => (Some(OpKey::IntMod), vec![*a, *b]),
        TermKind::IntLt(a, b) => (Some(OpKey::IntLt), vec![*a, *b]),
        TermKind::IntLe(a, b) => (Some(OpKey::IntLe), vec![*a, *b]),

        TermKind::BvAdd(a, b) => (Some(OpKey::BvAdd), vec![*a, *b]),
        TermKind::BvSub(a, b) => (Some(OpKey::BvSub), vec![*a, *b]),
        TermKind::BvNeg(a) => (Some(OpKey::BvNeg), vec![*a]),
        TermKind::BvMul(a, b) => (Some(OpKey::BvMul), vec![*a, *b]),
        TermKind::BvUDiv(a, b) => (Some(OpKey::BvUDiv), vec![*a, *b]),
        TermKind::BvURem(a, b) => (Some(OpKey::BvURem), vec![*a, *b]),
        TermKind::BvSDiv(a, b) => (Some(OpKey::BvSDiv), vec![*a, *b]),
        TermKind::BvSRem(a, b) => (Some(OpKey::BvSRem), vec![*a, *b]),
        TermKind::BvSMod(a, b) => (Some(OpKey::BvSMod), vec![*a, *b]),

        TermKind::BvAnd(a, b) => (Some(OpKey::BvAnd), vec![*a, *b]),
        TermKind::BvOr(a, b) => (Some(OpKey::BvOr), vec![*a, *b]),
        TermKind::BvXor(a, b) => (Some(OpKey::BvXor), vec![*a, *b]),
        TermKind::BvNot(a) => (Some(OpKey::BvNot), vec![*a]),
        TermKind::BvShl(a, b) => (Some(OpKey::BvShl), vec![*a, *b]),
        TermKind::BvLShr(a, b) => (Some(OpKey::BvLShr), vec![*a, *b]),
        TermKind::BvAShr(a, b) => (Some(OpKey::BvAShr), vec![*a, *b]),

        TermKind::BvConcat(a, b) => (Some(OpKey::BvConcat), vec![*a, *b]),
        TermKind::BvExtract { hi, lo, x } => (Some(OpKey::BvExtract { hi: *hi, lo: *lo }), vec![*x]),
        TermKind::BvZeroExt { k, x } => (Some(OpKey::BvZeroExt { k: *k }), vec![*x]),
        TermKind::BvSignExt { k, x } => (Some(OpKey::BvSignExt { k: *k }), vec![*x]),
        TermKind::BvRotL { r, x } => (Some(OpKey::BvRotL { r: *r }), vec![*x]),
        TermKind::BvRotR { r, x } => (Some(OpKey::BvRotR { r: *r }), vec![*x]),

        TermKind::BvULt(a, b) => (Some(OpKey::BvULt), vec![*a, *b]),
        TermKind::BvULe(a, b) => (Some(OpKey::BvULe), vec![*a, *b]),
        TermKind::BvSLt(a, b) => (Some(OpKey::BvSLt), vec![*a, *b]),
        TermKind::BvSLe(a, b) => (Some(OpKey::BvSLe), vec![*a, *b]),

        TermKind::Bv2Nat(a) => (Some(OpKey::Bv2Nat), vec![*a]),
        TermKind::Int2Bv { width, x } => (Some(OpKey::Int2Bv { width: *width }), vec![*x]),
    }
}

fn is_const_term(kind: &TermKind) -> bool {
    matches!(
        kind,
        TermKind::BoolConst(_) | TermKind::IntConst(_) | TermKind::BvConst { .. }
    )
}

fn are_distinct_constants(db: &TermDb, a: TermId, b: TermId) -> bool {
    match (db.kind(a), db.kind(b)) {
        (TermKind::BoolConst(x), TermKind::BoolConst(y)) => x != y,
        (TermKind::IntConst(x), TermKind::IntConst(y)) => x != y,
        (
            TermKind::BvConst { width: w1, val: v1 },
            TermKind::BvConst { width: w2, val: v2 },
        ) => w1 == w2 && v1 != v2,
        _ => false,
    }
}

struct EufBuilder {
    term_to_node: HashMap<TermId, usize>,
    node_to_term: Vec<TermId>,
    node_op: Vec<Option<OpKey>>,
    node_args: Vec<Vec<TermId>>,
    uf_parent: Vec<usize>,
    uf_size: Vec<usize>,
    pf_parent: Vec<Option<(usize, ProofEdge)>>,
    use_list: Vec<Vec<usize>>,
    sig_table: HashMap<(OpKey, Vec<usize>), usize>,
    pending: VecDeque<(usize, usize, ProofEdge)>,
}

impl EufBuilder {
    fn new() -> Self {
        Self {
            term_to_node: HashMap::new(),
            node_to_term: Vec::new(),
            node_op: Vec::new(),
            node_args: Vec::new(),
            uf_parent: Vec::new(),
            uf_size: Vec::new(),
            pf_parent: Vec::new(),
            use_list: Vec::new(),
            sig_table: HashMap::new(),
            pending: VecDeque::new(),
        }
    }

    fn register_subterms(&mut self, db: &TermDb, root: TermId) {
        if self.term_to_node.contains_key(&root) {
            return;
        }
        let mut stack = vec![root];
        while let Some(t) = stack.pop() {
            if self.term_to_node.contains_key(&t) {
                continue;
            }
            let (op, children) = term_op_and_children(db.kind(t));
            let n = self.node_to_term.len();
            self.term_to_node.insert(t, n);
            self.node_to_term.push(t);
            let cong_args = if op.is_some() { children.clone() } else { Vec::new() };
            self.node_op.push(op);
            self.node_args.push(cong_args);
            self.uf_parent.push(n);
            self.uf_size.push(1);
            self.pf_parent.push(None);
            self.use_list.push(Vec::new());

            for &ch in &children {
                if !self.term_to_node.contains_key(&ch) {
                    stack.push(ch);
                }
            }
        }
    }

    fn uf_find(&mut self, mut x: usize) -> usize {
        while self.uf_parent[x] != x {
            let grand = self.uf_parent[self.uf_parent[x]];
            self.uf_parent[x] = grand;
            x = grand;
        }
        x
    }

    fn pf_reroot(&mut self, node: usize) {
        let mut path: Vec<(usize, usize, ProofEdge)> = Vec::new();
        let mut cur = node;
        while let Some((parent, edge)) = self.pf_parent[cur].take() {
            path.push((cur, parent, edge));
            cur = parent;
        }
        for (child, parent, edge) in path {
            self.pf_parent[parent] = Some((child, edge));
        }
    }

    fn pf_link(&mut self, u: usize, v: usize, edge: ProofEdge) {
        self.pf_reroot(u);
        debug_assert!(self.pf_parent[u].is_none());
        self.pf_parent[u] = Some((v, edge));
    }

    fn run_closure(&mut self) {
        // Initialize use lists and initial congruence signatures.
        let num_nodes = self.node_to_term.len();
        for n in 0..num_nodes {
            if let Some(op) = self.node_op[n].clone() {
                let mut arg_nodes = Vec::with_capacity(self.node_args[n].len());
                for i in 0..self.node_args[n].len() {
                    let arg = self.node_args[n][i];
                    let an = self.term_to_node[&arg];
                    arg_nodes.push(an);
                    if self.use_list[an].last() != Some(&n) {
                        self.use_list[an].push(n);
                    }
                }
                let sig = (op, arg_nodes);
                let existing = self.sig_table.get(&sig).copied();
                if let Some(prev) = existing {
                    if prev != n {
                        self.pending.push_back((prev, n, ProofEdge::Cong));
                    }
                } else {
                    self.sig_table.insert(sig, n);
                }
            }
        }

        // Process pending merges until fixed point.
        while let Some((u, v, edge)) = self.pending.pop_front() {
            let ru = self.uf_find(u);
            let rv = self.uf_find(v);
            if ru == rv {
                continue;
            }

            // Re-root the smaller proof tree and link `u` and `v`.
            let (keep_root, drop_root) = if self.uf_size[ru] >= self.uf_size[rv] {
                self.pf_link(v, u, edge);
                (ru, rv)
            } else {
                self.pf_link(u, v, edge);
                (rv, ru)
            };

            self.uf_parent[drop_root] = keep_root;
            self.uf_size[keep_root] += self.uf_size[drop_root];

            let moved = std::mem::take(&mut self.use_list[drop_root]);
            for p in moved {
                if let Some(op) = self.node_op[p].clone() {
                    let num_args = self.node_args[p].len();
                    let mut arg_reps = Vec::with_capacity(num_args);
                    for i in 0..num_args {
                        let arg = self.node_args[p][i];
                        let an = self.term_to_node[&arg];
                        arg_reps.push(self.uf_find(an));
                    }
                    let sig = (op, arg_reps);
                    let existing = self.sig_table.get(&sig).copied();
                    if let Some(q) = existing {
                        if self.uf_find(q) != self.uf_find(p) {
                            self.pending.push_back((q, p, ProofEdge::Cong));
                        }
                    } else {
                        self.sig_table.insert(sig, p);
                    }
                }
                self.use_list[keep_root].push(p);
            }
        }
    }

    fn finish(mut self) -> EufGraph {
        let n = self.node_to_term.len();
        let mut uf_rep = vec![0; n];
        for (i, slot) in uf_rep.iter_mut().enumerate() {
            *slot = self.uf_find(i);
        }
        EufGraph {
            term_to_node: self.term_to_node,
            node_to_term: self.node_to_term,
            node_args: self.node_args,
            uf_rep,
            pf_parent: self.pf_parent,
        }
    }
}

/// Congruence-closure equivalence graph with proof-forest explanations.
#[derive(Clone, Debug)]
pub struct EufGraph {
    term_to_node: HashMap<TermId, usize>,
    node_to_term: Vec<TermId>,
    node_args: Vec<Vec<TermId>>,
    uf_rep: Vec<usize>,
    pf_parent: Vec<Option<(usize, ProofEdge)>>,
}

impl EufGraph {
    /// Build a closed EUF graph from all subterms and positive `Eq` literals on `trail`.
    pub fn build_from_trail(db: &TermDb, trail: &[Lit]) -> Self {
        let mut builder = EufBuilder::new();
        for &lit in trail {
            builder.register_subterms(db, lit.term);
        }
        for &lit in trail {
            if lit.pos {
                if let TermKind::Eq(a, b) = db.kind(lit.term) {
                    let (a, b) = (*a, *b);
                    if a != b {
                        let na = builder.term_to_node[&a];
                        let nb = builder.term_to_node[&b];
                        builder.pending.push_back((
                            na,
                            nb,
                            ProofEdge::Assumed { eq_term: lit.term, lhs: a, rhs: b },
                        ));
                    }
                }
            }
        }
        builder.run_closure();
        builder.finish()
    }

    /// Return the canonical representative `TermId` of `t`'s equivalence class.
    pub fn find(&self, t: TermId) -> TermId {
        match self.term_to_node.get(&t) {
            Some(&n) => self.node_to_term[self.uf_rep[n]],
            None => t,
        }
    }

    /// Return whether `a` and `b` are equivalent in this EUF graph.
    pub fn are_equal(&self, a: TermId, b: TermId) -> bool {
        a == b || self.find(a) == self.find(b)
    }

    /// Explain why `a = b` holds, returning `(used_trail_eq_lits, euf_steps)` where the last
    /// step proves `a = b`, or `None` if `a` and `b` are not equal.
    pub fn explain(&self, a: TermId, b: TermId) -> Option<(Vec<Lit>, Vec<EufStep>)> {
        if !self.are_equal(a, b) {
            return None;
        }
        let mut used_eqs = Vec::new();
        let mut used_eq_set = HashSet::new();
        let mut steps = Vec::new();
        let mut memo: HashMap<(TermId, TermId), usize> = HashMap::new();

        let _last = self.explain_rec(a, b, &mut used_eqs, &mut used_eq_set, &mut steps, &mut memo);
        Some((used_eqs, steps))
    }

    fn explain_rec(
        &self,
        a: TermId,
        b: TermId,
        used_eqs: &mut Vec<Lit>,
        used_eq_set: &mut HashSet<TermId>,
        steps: &mut Vec<EufStep>,
        memo: &mut HashMap<(TermId, TermId), usize>,
    ) -> usize {
        if let Some(&idx) = memo.get(&(a, b)) {
            return idx;
        }
        if let Some(&rev_idx) = memo.get(&(b, a)) {
            let idx = steps.len();
            steps.push(EufStep::Symm(rev_idx));
            memo.insert((a, b), idx);
            return idx;
        }
        if a == b {
            let idx = steps.len();
            steps.push(EufStep::Refl(a));
            memo.insert((a, a), idx);
            return idx;
        }

        let na = self.term_to_node[&a];
        let nb = self.term_to_node[&b];

        // Find LCA of `na` and `nb` in the proof tree.
        let mut anc_a_pos: HashMap<usize, usize> = HashMap::new();
        let mut anc_a: Vec<usize> = Vec::new();
        let mut cur = na;
        loop {
            anc_a_pos.insert(cur, anc_a.len());
            anc_a.push(cur);
            match &self.pf_parent[cur] {
                Some((parent, _)) => cur = *parent,
                None => break,
            }
        }

        let mut path_b: Vec<usize> = Vec::new();
        let mut cur_b = nb;
        let lca_idx_a = loop {
            if let Some(&pos) = anc_a_pos.get(&cur_b) {
                break pos;
            }
            path_b.push(cur_b);
            cur_b = self.pf_parent[cur_b]
                .as_ref()
                .expect("equal nodes must share a proof tree")
                .0;
        };

        // Collect oriented hops `(u -> v, edge)` from `na` up to LCA, then down to `nb`.
        let mut hops: Vec<(usize, usize, &ProofEdge)> = Vec::with_capacity(lca_idx_a + path_b.len());
        for k in 0..lca_idx_a {
            let u = anc_a[k];
            let (v, edge) = self.pf_parent[u].as_ref().expect("ancestor edge exists");
            hops.push((u, *v, edge));
        }
        for &child in path_b.iter().rev() {
            let (parent, edge) = self.pf_parent[child].as_ref().expect("child edge exists");
            hops.push((*parent, child, edge));
        }

        let mut hop_steps = Vec::with_capacity(hops.len());
        for (u, v, edge) in hops {
            let tu = self.node_to_term[u];
            let tv = self.node_to_term[v];
            let step_idx = if let Some(&cached) = memo.get(&(tu, tv)) {
                cached
            } else {
                match edge {
                    ProofEdge::Assumed { eq_term, lhs, rhs } => {
                        if used_eq_set.insert(*eq_term) {
                            used_eqs.push(Lit::pos(*eq_term));
                        }
                        let base_idx = if let Some(&cached) = memo.get(&(*lhs, *rhs)) {
                            cached
                        } else {
                            let idx = steps.len();
                            steps.push(EufStep::AssumedEq { lhs: *lhs, rhs: *rhs });
                            memo.insert((*lhs, *rhs), idx);
                            idx
                        };
                        if (tu, tv) == (*lhs, *rhs) {
                            base_idx
                        } else {
                            debug_assert_eq!((tu, tv), (*rhs, *lhs));
                            let sym_idx = steps.len();
                            steps.push(EufStep::Symm(base_idx));
                            memo.insert((tu, tv), sym_idx);
                            sym_idx
                        }
                    }
                    ProofEdge::Cong => {
                        let args_u = &self.node_args[u];
                        let args_v = &self.node_args[v];
                        debug_assert_eq!(args_u.len(), args_v.len());
                        let mut arg_steps = Vec::with_capacity(args_u.len());
                        for (&au, &av) in args_u.iter().zip(args_v.iter()) {
                            let a_idx =
                                self.explain_rec(au, av, used_eqs, used_eq_set, steps, memo);
                            arg_steps.push(a_idx);
                        }
                        let cong_idx = steps.len();
                        steps.push(EufStep::Cong { lhs: tu, rhs: tv, arg_steps });
                        memo.insert((tu, tv), cong_idx);
                        cong_idx
                    }
                }
            };
            hop_steps.push(step_idx);
        }

        let mut acc = hop_steps[0];
        for &h in &hop_steps[1..] {
            let next = steps.len();
            steps.push(EufStep::Trans(acc, h));
            acc = next;
        }
        memo.insert((a, b), acc);
        acc
    }

    /// Check for EUF conflicts on `trail`:
    /// 1. Disproved negative equalities `not (= a b)` where `a = b` in EUF.
    /// 2. Distinct constants (`BoolConst`, `IntConst`, `BvConst`) merged into one class.
    /// 3. Boolean polarity conflicts (`+p` and `-q` on trail, or `+p`/`-q` merged with `false`/`true`).
    pub fn check_conflicts(
        &self,
        db: &mut TermDb,
        trail: &[Lit],
        proof: &mut ProofLog,
    ) -> Vec<(Vec<Lit>, StepId)> {
        let mut conflicts: Vec<(Vec<Lit>, StepId)> = Vec::new();

        // 1. Negative equalities contradicted by congruence closure.
        for &lit in trail {
            if !lit.pos {
                if let TermKind::Eq(a, b) = db.kind(lit.term) {
                    let (a, b) = (*a, *b);
                    if self.are_equal(a, b) {
                        if let Some((used_eqs, steps)) = self.explain(a, b) {
                            let mut clause = Vec::with_capacity(used_eqs.len() + 1);
                            for eq_lit in used_eqs {
                                let neg = eq_lit.invert();
                                if !clause.contains(&neg) {
                                    clause.push(neg);
                                }
                            }
                            let concl = Lit::pos(lit.term);
                            if !clause.contains(&concl) {
                                clause.push(concl);
                            }
                            let sid = proof.add(clause.clone(), ProofRule::EufConflict { steps });
                            conflicts.push((clause, sid));
                        }
                    }
                }
            }
        }

        // 2. Distinct constants merged into the same equivalence class.
        let mut const_pairs: Vec<(TermId, TermId)> = Vec::new();
        {
            let mut first_const: HashMap<TermId, TermId> = HashMap::new();
            let mut reported_reps: HashSet<TermId> = HashSet::new();
            for &t in &self.node_to_term {
                if !is_const_term(db.kind(t)) {
                    continue;
                }
                let rep = self.find(t);
                if reported_reps.contains(&rep) {
                    continue;
                }
                if let Some(&c1) = first_const.get(&rep) {
                    if are_distinct_constants(db, c1, t) {
                        reported_reps.insert(rep);
                        const_pairs.push((c1, t));
                    }
                } else {
                    first_const.insert(rep, t);
                }
            }
        }
        for (c1, c2) in const_pairs {
            if let Some((used_eqs, steps)) = self.explain(c1, c2) {
                let eq_term = db.mk_eq(c1, c2);
                if !used_eqs.contains(&Lit::pos(eq_term)) {
                    let mut clause = Vec::with_capacity(used_eqs.len() + 1);
                    for eq_lit in &used_eqs {
                        let neg = eq_lit.invert();
                        if !clause.contains(&neg) {
                            clause.push(neg);
                        }
                    }
                    clause.push(Lit::pos(eq_term));
                    let sid = proof.add(clause.clone(), ProofRule::EufConflict { steps });
                    conflicts.push((clause, sid));
                }
                let eval_clause = vec![Lit::neg(eq_term)];
                let eval_sid = proof.add(
                    eval_clause.clone(),
                    ProofRule::BvRewrite { rule: BvRewriteRule::EvalConst, term: eq_term },
                );
                conflicts.push((eval_clause, eval_sid));
            }
        }

        // 3. Boolean polarity conflicts (`+p` and `-q` in the same equivalence class).
        let mut first_pos: HashMap<TermId, TermId> = HashMap::new();
        let mut first_neg: HashMap<TermId, TermId> = HashMap::new();
        let mut reported_bool_reps: HashSet<TermId> = HashSet::new();
        let mut bool_pairs: Vec<(TermId, TermId)> = Vec::new();

        for &lit in trail {
            let rep = self.find(lit.term);
            if reported_bool_reps.contains(&rep) {
                continue;
            }
            if lit.pos {
                first_pos.entry(rep).or_insert(lit.term);
                if let Some(&q) = first_neg.get(&rep) {
                    reported_bool_reps.insert(rep);
                    bool_pairs.push((lit.term, q));
                }
            } else {
                first_neg.entry(rep).or_insert(lit.term);
                if let Some(&p) = first_pos.get(&rep) {
                    reported_bool_reps.insert(rep);
                    bool_pairs.push((p, lit.term));
                }
            }
        }

        for (p, q) in bool_pairs {
            if let Some((used_eqs, steps)) = self.explain(p, q) {
                let eq_pq = db.mk_eq(p, q);
                if !used_eqs.contains(&Lit::pos(eq_pq)) {
                    let mut clause = Vec::with_capacity(used_eqs.len() + 1);
                    for eq_lit in &used_eqs {
                        let neg = eq_lit.invert();
                        if !clause.contains(&neg) {
                            clause.push(neg);
                        }
                    }
                    clause.push(Lit::pos(eq_pq));
                    let sid = proof.add(clause.clone(), ProofRule::EufConflict { steps });
                    conflicts.push((clause, sid));
                }
                if p != q {
                    let ax_clause = vec![Lit::neg(eq_pq), Lit::neg(p), Lit::pos(q)];
                    let ax_sid = proof.add(
                        ax_clause.clone(),
                        ProofRule::BoolAxiom { kind: BoolAxiomKind::EqBoolAxiom, term: eq_pq },
                    );
                    conflicts.push((ax_clause, ax_sid));
                }
            }
        }

        // Also catch negative trail literals equivalent to `true`, and positive ones equivalent to `false`.
        let true_id = db.true_id;
        let rep_true = self.find(true_id);
        if !reported_bool_reps.contains(&rep_true) {
            if let Some(&q) = first_neg.get(&rep_true) {
                if q == true_id {
                    let cl = vec![Lit::pos(true_id)];
                    let sid = proof.add(
                        cl.clone(),
                        ProofRule::BoolAxiom { kind: BoolAxiomKind::BoolTrue, term: true_id },
                    );
                    conflicts.push((cl, sid));
                } else if let Some((used_eqs, steps)) = self.explain(true_id, q) {
                    let eq_tq = db.mk_eq(true_id, q);
                    if !used_eqs.contains(&Lit::pos(eq_tq)) {
                        let mut clause = Vec::with_capacity(used_eqs.len() + 1);
                        for eq_lit in &used_eqs {
                            let neg = eq_lit.invert();
                            if !clause.contains(&neg) {
                                clause.push(neg);
                            }
                        }
                        clause.push(Lit::pos(eq_tq));
                        let sid = proof.add(clause.clone(), ProofRule::EufConflict { steps });
                        conflicts.push((clause, sid));
                    }
                    let ax_clause = vec![Lit::neg(eq_tq), Lit::neg(true_id), Lit::pos(q)];
                    let ax_sid = proof.add(
                        ax_clause.clone(),
                        ProofRule::BoolAxiom { kind: BoolAxiomKind::EqBoolAxiom, term: eq_tq },
                    );
                    conflicts.push((ax_clause, ax_sid));
                    let true_clause = vec![Lit::pos(true_id)];
                    let true_sid = proof.add(
                        true_clause.clone(),
                        ProofRule::BoolAxiom { kind: BoolAxiomKind::BoolTrue, term: true_id },
                    );
                    conflicts.push((true_clause, true_sid));
                }
            }
        }

        let false_id = db.false_id;
        let rep_false = self.find(false_id);
        if !reported_bool_reps.contains(&rep_false) {
            if let Some(&p) = first_pos.get(&rep_false) {
                if p == false_id {
                    let cl = vec![Lit::neg(false_id)];
                    let sid = proof.add(
                        cl.clone(),
                        ProofRule::BoolAxiom { kind: BoolAxiomKind::BoolFalse, term: false_id },
                    );
                    conflicts.push((cl, sid));
                } else if let Some((used_eqs, steps)) = self.explain(p, false_id) {
                    let eq_pf = db.mk_eq(p, false_id);
                    if !used_eqs.contains(&Lit::pos(eq_pf)) {
                        let mut clause = Vec::with_capacity(used_eqs.len() + 1);
                        for eq_lit in &used_eqs {
                            let neg = eq_lit.invert();
                            if !clause.contains(&neg) {
                                clause.push(neg);
                            }
                        }
                        clause.push(Lit::pos(eq_pf));
                        let sid = proof.add(clause.clone(), ProofRule::EufConflict { steps });
                        conflicts.push((clause, sid));
                    }
                    let ax_clause = vec![Lit::neg(eq_pf), Lit::neg(p), Lit::pos(false_id)];
                    let ax_sid = proof.add(
                        ax_clause.clone(),
                        ProofRule::BoolAxiom { kind: BoolAxiomKind::EqBoolAxiom, term: eq_pf },
                    );
                    conflicts.push((ax_clause, ax_sid));
                    let false_clause = vec![Lit::neg(false_id)];
                    let false_sid = proof.add(
                        false_clause.clone(),
                        ProofRule::BoolAxiom { kind: BoolAxiomKind::BoolFalse, term: false_id },
                    );
                    conflicts.push((false_clause, false_sid));
                }
            }
        }

        conflicts
    }
}
