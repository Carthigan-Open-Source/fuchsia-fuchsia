// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! SMT-LIB2 parser for the `QF_UFBVLIA` dialect emitted by `ProofLib/BV/SmtOracle.lean`.

use crate::ast::{Sort, TermDb, TermId, TermKind};
use crate::bigint::BigInt;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;

#[derive(Clone, Debug)]
enum SExpr {
    Atom(String),
    List(Vec<SExpr>),
}

#[derive(Clone, Debug)]
struct DefinedFun {
    params: Vec<(String, Sort)>,
    body: SExpr,
}

/// Parsed SMT-LIB2 problem ready for solving.
#[derive(Clone, Debug)]
pub struct Problem {
    pub db: TermDb,
    pub consts: Vec<(String, Sort, TermId)>,
    pub uf_sigs: HashMap<String, (Vec<Sort>, Sort)>,
    pub asserts: Vec<TermId>,
    pub want_model: bool,
}

fn tokenize(input: &str) -> Result<Vec<String>> {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b';' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'(' {
            out.push("(".to_string());
            i += 1;
            continue;
        }
        if b == b')' {
            out.push(")".to_string());
            i += 1;
            continue;
        }
        if b == b'|' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'|' {
                i += 1;
            }
            if i >= bytes.len() {
                bail!("unterminated quoted symbol");
            }
            i += 1;
            out.push(input[start..i].to_string());
            continue;
        }
        if b == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push(input[start..i].to_string());
            continue;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'('
            && bytes[i] != b')'
            && bytes[i] != b';'
        {
            i += 1;
        }
        out.push(input[start..i].to_string());
    }
    Ok(out)
}

fn parse_sexprs(tokens: &[String]) -> Result<Vec<SExpr>> {
    let mut pos = 0;
    let mut res = Vec::new();
    while pos < tokens.len() {
        res.push(parse_one(tokens, &mut pos)?);
    }
    Ok(res)
}

fn parse_one(tokens: &[String], pos: &mut usize) -> Result<SExpr> {
    if *pos >= tokens.len() {
        bail!("unexpected end of input");
    }
    if tokens[*pos] == "(" {
        *pos += 1;
        let mut items = Vec::new();
        while *pos < tokens.len() && tokens[*pos] != ")" {
            items.push(parse_one(tokens, pos)?);
        }
        if *pos >= tokens.len() {
            bail!("unclosed '('");
        }
        *pos += 1;
        Ok(SExpr::List(items))
    } else if tokens[*pos] == ")" {
        bail!("unexpected ')'");
    } else {
        let s = tokens[*pos].clone();
        *pos += 1;
        Ok(SExpr::Atom(s))
    }
}

fn parse_sort(sexpr: &SExpr) -> Result<Sort> {
    match sexpr {
        SExpr::Atom(s) if s == "Bool" => Ok(Sort::Bool),
        SExpr::Atom(s) if s == "Int" => Ok(Sort::Int),
        SExpr::List(xs) if xs.len() == 3 => {
            if matches!(&xs[0], SExpr::Atom(s) if s == "_")
                && matches!(&xs[1], SExpr::Atom(s) if s == "BitVec")
                && let SExpr::Atom(w) = &xs[2]
            {
                let width: u32 = w.parse().context("invalid BitVec width")?;
                return Ok(Sort::Bv(width));
            }
            bail!("unsupported sort: {sexpr:?}")
        }
        _ => bail!("unsupported sort: {sexpr:?}"),
    }
}

struct ParserCtx {
    db: TermDb,
    consts: Vec<(String, Sort, TermId)>,
    vars: HashMap<String, TermId>,
    uf_sigs: HashMap<String, (Vec<Sort>, Sort)>,
    defined_funs: HashMap<String, DefinedFun>,
    asserts: Vec<TermId>,
    want_model: bool,
}

impl ParserCtx {
    fn new() -> Self {
        Self {
            db: TermDb::new(),
            consts: Vec::new(),
            vars: HashMap::new(),
            uf_sigs: HashMap::new(),
            defined_funs: HashMap::new(),
            asserts: Vec::new(),
            want_model: false,
        }
    }

    fn parse_cmd(&mut self, sexpr: &SExpr) -> Result<()> {
        let SExpr::List(items) = sexpr else {
            bail!("top-level command must be a list: {sexpr:?}");
        };
        let Some(SExpr::Atom(cmd)) = items.first() else {
            bail!("empty or invalid command");
        };
        match cmd.as_str() {
            "set-logic" | "set-option" | "set-info" | "exit" => Ok(()),
            "check-sat" => Ok(()),
            "get-model" => {
                self.want_model = true;
                Ok(())
            }
            "declare-const" => {
                if items.len() != 3 {
                    bail!("declare-const expects 2 arguments");
                }
                let SExpr::Atom(name) = &items[1] else {
                    bail!("declare-const name must be atom");
                };
                let sort = parse_sort(&items[2])?;
                let id = self.db.mk_var(name.clone(), sort.clone());
                self.vars.insert(name.clone(), id);
                self.consts.push((name.clone(), sort, id));
                Ok(())
            }
            "declare-fun" => {
                if items.len() != 4 {
                    bail!("declare-fun expects 3 arguments");
                }
                let SExpr::Atom(name) = &items[1] else {
                    bail!("declare-fun name must be atom");
                };
                let SExpr::List(arg_sexprs) = &items[2] else {
                    bail!("declare-fun arg sorts must be list");
                };
                let arg_sorts: Vec<Sort> = arg_sexprs
                    .iter()
                    .map(parse_sort)
                    .collect::<Result<Vec<_>>>()?;
                let ret_sort = parse_sort(&items[3])?;
                if arg_sorts.is_empty() {
                    let id = self.db.mk_var(name.clone(), ret_sort.clone());
                    self.vars.insert(name.clone(), id);
                    self.consts.push((name.clone(), ret_sort, id));
                } else {
                    self.uf_sigs.insert(name.clone(), (arg_sorts, ret_sort));
                }
                Ok(())
            }
            "define-fun" => {
                if items.len() != 5 {
                    bail!("define-fun expects 4 arguments");
                }
                let SExpr::Atom(name) = &items[1] else {
                    bail!("define-fun name must be atom");
                };
                let SExpr::List(param_list) = &items[2] else {
                    bail!("define-fun params must be list");
                };
                let mut params = Vec::new();
                for p in param_list {
                    let SExpr::List(pair) = p else {
                        bail!("define-fun param must be (name sort)");
                    };
                    if pair.len() != 2 {
                        bail!("define-fun param must have length 2");
                    }
                    let SExpr::Atom(pn) = &pair[0] else {
                        bail!("param name must be atom");
                    };
                    params.push((pn.clone(), parse_sort(&pair[1])?));
                }
                let _ret = parse_sort(&items[3])?;
                let body = items[4].clone();
                self.defined_funs.insert(name.clone(), DefinedFun { params, body });
                Ok(())
            }
            "assert" => {
                if items.len() != 2 {
                    bail!("assert expects 1 argument");
                }
                let t = self.parse_term(&items[1], &HashMap::new())?;
                self.asserts.push(t);
                Ok(())
            }
            other => bail!("unsupported SMT-LIB2 command: {other}"),
        }
    }

    fn parse_term(&mut self, sexpr: &SExpr, env: &HashMap<String, TermId>) -> Result<TermId> {
        match sexpr {
            SExpr::Atom(a) => {
                if a == "true" {
                    return Ok(self.db.true_id);
                }
                if a == "false" {
                    return Ok(self.db.false_id);
                }
                if let Some(&id) = env.get(a) {
                    return Ok(id);
                }
                if let Some(&id) = self.vars.get(a) {
                    return Ok(id);
                }
                if let Some(df) = self.defined_funs.get(a).cloned()
                    && df.params.is_empty()
                {
                    return self.parse_term(&df.body, &HashMap::new());
                }
                if let Some(hex) = a.strip_prefix("#x") {
                    let width = (hex.len() as u32) * 4;
                    let val = BigInt::parse_hex(hex).ok_or_else(|| anyhow!("bad hex literal {a}"))?;
                    return Ok(self.db.mk_bv(width, val));
                }
                if let Some(bin) = a.strip_prefix("#b") {
                    let width = bin.len() as u32;
                    let val = BigInt::parse_bin(bin).ok_or_else(|| anyhow!("bad bin literal {a}"))?;
                    return Ok(self.db.mk_bv(width, val));
                }
                if a.bytes().all(|c| c.is_ascii_digit()) {
                    let val = BigInt::parse_dec(a).ok_or_else(|| anyhow!("bad int literal {a}"))?;
                    return Ok(self.db.mk_int(val));
                }
                bail!("unknown identifier: {a}")
            }
            SExpr::List(items) => {
                if items.is_empty() {
                    bail!("empty S-expression term");
                }
                // Indexed constant `(_ bv<val> <w>)`
                if matches!(&items[0], SExpr::Atom(s) if s == "_") && items.len() == 3 {
                    if let (SExpr::Atom(bv_tok), SExpr::Atom(w_tok)) = (&items[1], &items[2])
                        && let Some(dec) = bv_tok.strip_prefix("bv")
                    {
                        let width: u32 = w_tok.parse().context("invalid bv width")?;
                        let val =
                            BigInt::parse_dec(dec).ok_or_else(|| anyhow!("bad bv literal {bv_tok}"))?;
                        return Ok(self.db.mk_bv(width, val));
                    }
                    bail!("unsupported indexed constant: {sexpr:?}");
                }

                // Indexed operator `((_ op idx...) arg...)`
                if let SExpr::List(head) = &items[0]
                    && matches!(head.first(), Some(SExpr::Atom(s)) if s == "_")
                    && head.len() >= 3
                {
                    let SExpr::Atom(op) = &head[1] else {
                        bail!("invalid indexed operator: {head:?}");
                    };
                    let args: Vec<TermId> = items[1..]
                        .iter()
                        .map(|e| self.parse_term(e, env))
                        .collect::<Result<Vec<_>>>()?;
                    return self.parse_indexed_op(op, &head[2..], &args);
                }

                let SExpr::Atom(op) = &items[0] else {
                    bail!("invalid operator head: {:?}", items[0]);
                };

                if op == "let" {
                    if items.len() != 3 {
                        bail!("let expects bindings and body");
                    }
                    let SExpr::List(bindings) = &items[1] else {
                        bail!("let bindings must be list");
                    };
                    let mut next_env = env.clone();
                    for b in bindings {
                        let SExpr::List(pair) = b else {
                            bail!("let binding must be (var expr)");
                        };
                        if pair.len() != 2 {
                            bail!("let binding must have 2 items");
                        }
                        let SExpr::Atom(vname) = &pair[0] else {
                            bail!("let var must be atom");
                        };
                        let val = self.parse_term(&pair[1], env)?;
                        next_env.insert(vname.clone(), val);
                    }
                    return self.parse_term(&items[2], &next_env);
                }

                let args: Vec<TermId> = items[1..]
                    .iter()
                    .map(|e| self.parse_term(e, env))
                    .collect::<Result<Vec<_>>>()?;

                if let Some(df) = self.defined_funs.get(op).cloned() {
                    if df.params.len() != args.len() {
                        bail!("defined-fun {op} arity mismatch");
                    }
                    let mut fn_env = HashMap::new();
                    for ((pn, _), &arg) in df.params.iter().zip(args.iter()) {
                        fn_env.insert(pn.clone(), arg);
                    }
                    return self.parse_term(&df.body, &fn_env);
                }

                self.parse_named_op(op, &args)
            }
        }
    }

    fn parse_indexed_op(&mut self, op: &str, idxs: &[SExpr], args: &[TermId]) -> Result<TermId> {
        let parse_u32 = |e: &SExpr| -> Result<u32> {
            let SExpr::Atom(s) = e else { bail!("expected integer index") };
            s.parse::<u32>().context("invalid u32 index")
        };
        if args.len() != 1 {
            bail!("indexed op {op} expects 1 arg, got {}", args.len());
        }
        let x = args[0];
        match op {
            "extract" if idxs.len() == 2 => {
                let hi = parse_u32(&idxs[0])?;
                let lo = parse_u32(&idxs[1])?;
                let Some(w) = self.db.bv_width(x) else {
                    bail!("extract expects BitVec operand");
                };
                if lo > hi || hi >= w {
                    bail!("extract indices ({hi}, {lo}) out of bounds for BitVec {w}");
                }
                Ok(self.db.mk(TermKind::BvExtract { hi, lo, x }))
            }
            "zero_extend" if idxs.len() == 1 => {
                let k = parse_u32(&idxs[0])?;
                if self.db.bv_width(x).is_none() {
                    bail!("zero_extend expects BitVec operand");
                }
                if k == 0 {
                    return Ok(x);
                }
                Ok(self.db.mk(TermKind::BvZeroExt { k, x }))
            }
            "sign_extend" if idxs.len() == 1 => {
                let k = parse_u32(&idxs[0])?;
                if self.db.bv_width(x).is_none() {
                    bail!("sign_extend expects BitVec operand");
                }
                if k == 0 {
                    return Ok(x);
                }
                Ok(self.db.mk(TermKind::BvSignExt { k, x }))
            }
            "rotate_left" if idxs.len() == 1 => {
                let r = parse_u32(&idxs[0])?;
                if self.db.bv_width(x).is_none() {
                    bail!("rotate_left expects BitVec operand");
                }
                Ok(self.db.mk(TermKind::BvRotL { r, x }))
            }
            "rotate_right" if idxs.len() == 1 => {
                let r = parse_u32(&idxs[0])?;
                if self.db.bv_width(x).is_none() {
                    bail!("rotate_right expects BitVec operand");
                }
                Ok(self.db.mk(TermKind::BvRotR { r, x }))
            }
            "repeat" if idxs.len() == 1 => {
                let n = parse_u32(&idxs[0])?;
                if n == 0 {
                    bail!("repeat 0 unsupported");
                }
                if self.db.bv_width(x).is_none() {
                    bail!("repeat expects BitVec operand");
                }
                let mut acc = x;
                for _ in 1..n {
                    acc = self.db.mk(TermKind::BvConcat(acc, x));
                }
                Ok(acc)
            }
            "int2bv" if idxs.len() == 1 => {
                let width = parse_u32(&idxs[0])?;
                if width == 0 {
                    bail!("int2bv width must be > 0");
                }
                Ok(self.db.mk(TermKind::Int2Bv { width, x }))
            }
            _ => bail!("unsupported indexed op: (_ {op} ...)"),
        }
    }

    fn parse_named_op(&mut self, op: &str, args: &[TermId]) -> Result<TermId> {
        let bin = |name: &str| -> Result<(TermId, TermId)> {
            if args.len() != 2 {
                bail!("{name} expects 2 args, got {}", args.len());
            }
            Ok((args[0], args[1]))
        };
        let un = |name: &str| -> Result<TermId> {
            if args.len() != 1 {
                bail!("{name} expects 1 arg, got {}", args.len());
            }
            Ok(args[0])
        };
        match op {
            "not" => Ok(self.db.mk_not(un("not")?)),
            "and" => {
                if args.is_empty() {
                    Ok(self.db.true_id)
                } else if args.len() == 1 {
                    Ok(args[0])
                } else {
                    Ok(self.db.mk(TermKind::And(args.to_vec())))
                }
            }
            "or" => {
                if args.is_empty() {
                    Ok(self.db.false_id)
                } else if args.len() == 1 {
                    Ok(args[0])
                } else {
                    Ok(self.db.mk(TermKind::Or(args.to_vec())))
                }
            }
            "=>" => {
                let (a, b) = bin("=>")?;
                Ok(self.db.mk(TermKind::Implies(a, b)))
            }
            "xor" => {
                let (a, b) = bin("xor")?;
                Ok(self.db.mk(TermKind::Xor(a, b)))
            }
            "=" => {
                if args.len() < 2 {
                    bail!("= expects >= 2 args");
                }
                if args.len() == 2 {
                    Ok(self.db.mk_eq(args[0], args[1]))
                } else {
                    let mut eqs = Vec::new();
                    for i in 0..args.len() - 1 {
                        eqs.push(self.db.mk_eq(args[i], args[i + 1]));
                    }
                    Ok(self.db.mk(TermKind::And(eqs)))
                }
            }
            "distinct" => {
                if args.len() < 2 {
                    return Ok(self.db.true_id);
                }
                let mut neqs = Vec::new();
                for i in 0..args.len() {
                    for j in (i + 1)..args.len() {
                        let eq = self.db.mk_eq(args[i], args[j]);
                        neqs.push(self.db.mk_not(eq));
                    }
                }
                if neqs.len() == 1 {
                    Ok(neqs[0])
                } else {
                    Ok(self.db.mk(TermKind::And(neqs)))
                }
            }
            "ite" => {
                if args.len() != 3 {
                    bail!("ite expects 3 args");
                }
                Ok(self.db.mk(TermKind::Ite { cond: args[0], then_br: args[1], else_br: args[2] }))
            }
            "+" => Ok(self.db.mk(TermKind::IntAdd(args.to_vec()))),
            "-" => {
                if args.is_empty() {
                    bail!("- expects >= 1 arg, got 0");
                }
                if args.len() == 1 {
                    if let TermKind::IntConst(c) = self.db.kind(args[0]).clone() {
                        Ok(self.db.mk_int(-c))
                    } else {
                        Ok(self.db.mk(TermKind::IntNeg(args[0])))
                    }
                } else {
                    let mut acc = args[0];
                    for &a in &args[1..] {
                        acc = self.db.mk(TermKind::IntSub(acc, a));
                    }
                    Ok(acc)
                }
            }
            "*" => Ok(self.db.mk(TermKind::IntMul(args.to_vec()))),
            "div" => {
                let (a, b) = bin("div")?;
                Ok(self.db.mk(TermKind::IntDiv(a, b)))
            }
            "mod" => {
                let (a, b) = bin("mod")?;
                Ok(self.db.mk(TermKind::IntMod(a, b)))
            }
            "<" => {
                let (a, b) = bin("<")?;
                Ok(self.db.mk(TermKind::IntLt(a, b)))
            }
            "<=" => {
                let (a, b) = bin("<=")?;
                Ok(self.db.mk(TermKind::IntLe(a, b)))
            }
            ">" => {
                let (a, b) = bin(">")?;
                Ok(self.db.mk(TermKind::IntLt(b, a)))
            }
            ">=" => {
                let (a, b) = bin(">=")?;
                Ok(self.db.mk(TermKind::IntLe(b, a)))
            }
            "bvadd" => {
                if args.len() < 2 {
                    bail!("bvadd expects >= 2 args, got {}", args.len());
                }
                let mut acc = args[0];
                for &a in &args[1..] {
                    acc = self.db.mk(TermKind::BvAdd(acc, a));
                }
                Ok(acc)
            }
            "bvsub" => {
                let (a, b) = bin("bvsub")?;
                Ok(self.db.mk(TermKind::BvSub(a, b)))
            }
            "bvneg" => Ok(self.db.mk(TermKind::BvNeg(un("bvneg")?))),
            "bvmul" => {
                if args.len() < 2 {
                    bail!("bvmul expects >= 2 args, got {}", args.len());
                }
                let mut acc = args[0];
                for &a in &args[1..] {
                    acc = self.db.mk(TermKind::BvMul(acc, a));
                }
                Ok(acc)
            }
            "bvudiv" => {
                let (a, b) = bin("bvudiv")?;
                Ok(self.db.mk(TermKind::BvUDiv(a, b)))
            }
            "bvurem" => {
                let (a, b) = bin("bvurem")?;
                Ok(self.db.mk(TermKind::BvURem(a, b)))
            }
            "bvsdiv" => {
                let (a, b) = bin("bvsdiv")?;
                Ok(self.db.mk(TermKind::BvSDiv(a, b)))
            }
            "bvsrem" => {
                let (a, b) = bin("bvsrem")?;
                Ok(self.db.mk(TermKind::BvSRem(a, b)))
            }
            "bvsmod" => {
                let (a, b) = bin("bvsmod")?;
                Ok(self.db.mk(TermKind::BvSMod(a, b)))
            }
            "bvand" => {
                if args.len() < 2 {
                    bail!("bvand expects >= 2 args, got {}", args.len());
                }
                let mut acc = args[0];
                for &a in &args[1..] {
                    acc = self.db.mk(TermKind::BvAnd(acc, a));
                }
                Ok(acc)
            }
            "bvor" => {
                if args.len() < 2 {
                    bail!("bvor expects >= 2 args, got {}", args.len());
                }
                let mut acc = args[0];
                for &a in &args[1..] {
                    acc = self.db.mk(TermKind::BvOr(acc, a));
                }
                Ok(acc)
            }
            "bvxor" => {
                if args.len() < 2 {
                    bail!("bvxor expects >= 2 args, got {}", args.len());
                }
                let mut acc = args[0];
                for &a in &args[1..] {
                    acc = self.db.mk(TermKind::BvXor(acc, a));
                }
                Ok(acc)
            }
            "bvnot" => Ok(self.db.mk(TermKind::BvNot(un("bvnot")?))),
            "bvshl" => {
                let (a, b) = bin("bvshl")?;
                Ok(self.db.mk(TermKind::BvShl(a, b)))
            }
            "bvlshr" => {
                let (a, b) = bin("bvlshr")?;
                Ok(self.db.mk(TermKind::BvLShr(a, b)))
            }
            "bvashr" => {
                let (a, b) = bin("bvashr")?;
                Ok(self.db.mk(TermKind::BvAShr(a, b)))
            }
            "concat" => {
                if args.len() < 2 {
                    bail!("concat expects >= 2 args, got {}", args.len());
                }
                for &a in args {
                    if self.db.bv_width(a).is_none() {
                        bail!("concat expects BitVec operands");
                    }
                }
                let mut acc = args[0];
                for &a in &args[1..] {
                    acc = self.db.mk(TermKind::BvConcat(acc, a));
                }
                Ok(acc)
            }
            "bvult" => {
                let (a, b) = bin("bvult")?;
                Ok(self.db.mk(TermKind::BvULt(a, b)))
            }
            "bvule" => {
                let (a, b) = bin("bvule")?;
                Ok(self.db.mk(TermKind::BvULe(a, b)))
            }
            "bvugt" => {
                let (a, b) = bin("bvugt")?;
                Ok(self.db.mk(TermKind::BvULt(b, a)))
            }
            "bvuge" => {
                let (a, b) = bin("bvuge")?;
                Ok(self.db.mk(TermKind::BvULe(b, a)))
            }
            "bvslt" => {
                let (a, b) = bin("bvslt")?;
                Ok(self.db.mk(TermKind::BvSLt(a, b)))
            }
            "bvsle" => {
                let (a, b) = bin("bvsle")?;
                Ok(self.db.mk(TermKind::BvSLe(a, b)))
            }
            "bvsgt" => {
                let (a, b) = bin("bvsgt")?;
                Ok(self.db.mk(TermKind::BvSLt(b, a)))
            }
            "bvsge" => {
                let (a, b) = bin("bvsge")?;
                Ok(self.db.mk(TermKind::BvSLe(b, a)))
            }
            "bv2nat" => Ok(self.db.mk(TermKind::Bv2Nat(un("bv2nat")?))),
            other => {
                if let Some((arg_sorts, ret)) = self.uf_sigs.get(other).cloned() {
                    if args.len() != arg_sorts.len() {
                        bail!(
                            "function {other} expects {} args, got {}",
                            arg_sorts.len(),
                            args.len()
                        );
                    }
                    for (idx, (&a, expected)) in args.iter().zip(arg_sorts.iter()).enumerate() {
                        let actual = self.db.sort(a);
                        if actual != expected {
                            bail!(
                                "function {other} arg {idx} sort mismatch: expected {expected:?}, got {actual:?}"
                            );
                        }
                    }
                    Ok(self.db.mk(TermKind::UfApp {
                        name: other.to_string(),
                        args: args.to_vec(),
                        sort: ret,
                    }))
                } else {
                    bail!("unsupported operator or undeclared function: {other}")
                }
            }
        }
    }
}

/// Parse an SMT-LIB2 script string into a `Problem`.
pub fn parse_smt2(input: &str) -> Result<Problem> {
    let tokens = tokenize(input)?;
    let sexprs = parse_sexprs(&tokens)?;
    let mut ctx = ParserCtx::new();
    for s in &sexprs {
        ctx.parse_cmd(s)?;
    }
    Ok(Problem {
        db: ctx.db,
        consts: ctx.consts,
        uf_sigs: ctx.uf_sigs,
        asserts: ctx.asserts,
        want_model: ctx.want_model,
    })
}
