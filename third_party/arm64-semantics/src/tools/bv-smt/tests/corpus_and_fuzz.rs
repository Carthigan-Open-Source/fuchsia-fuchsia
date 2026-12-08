// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Corpus regression tests (with self-verified proof certificates) and Z3 differential fuzzer.

use bv_smt::parser::parse_smt2;
use bv_smt::solver::{SolveResult, SolverConfig, solve_problem};
use bv_smt::verify::verify_proof;
use std::io::Write;
use std::process::{Command, Stdio};

fn run_bv_smt(script: &str) -> SolveResult {
    let mut prob = parse_smt2(script).expect("parse_smt2 failed");
    let cfg = SolverConfig {
        verify_output_proof: true,
        ..SolverConfig::default()
    };
    let res = solve_problem(&mut prob, &cfg).expect("solve_problem failed");
    if let SolveResult::Unsat { ref cert } = res {
        verify_proof(&prob.db, &prob.asserts, cert).expect("verify_proof failed");
    }
    res
}

fn find_z3() -> Option<String> {
    for cand in [
        std::env::var("LEAN_BV_Z3").ok(),
        Some("z3".to_string()),
        std::env::var("HOME").ok().map(|h| format!("{h}/.local/bin/z3")),
    ]
    .into_iter()
    .flatten()
    {
        if Command::new(&cand)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some(cand);
        }
    }
    None
}

fn run_z3(z3: &str, script: &str) -> Option<String> {
    let mut child = Command::new(z3)
        .args(["-in", "-T:5"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.as_mut()?.write_all(script.as_bytes()).ok()?;
    let out = child.wait_with_output().ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout.lines().next().map(|s| s.trim().to_string())
}

const UNSAT_CORPUS: &[(&str, &str)] = &[
    (
        "f1_sp_sub_nowrap",
        r#"
(set-logic ALL)
(declare-const sp (_ BitVec 64))
(declare-const n Int)
(assert (<= 320 (bv2nat sp)))
(assert (<= 0 n))
(assert (<= n 256))
(assert (not (<= (+ (bv2nat (bvsub sp (_ bv320 64))) n) 18446744073709551616)))
(check-sat)
"#,
    ),
    (
        "f1_sub_add_offset_lt",
        r#"
(set-logic ALL)
(declare-const a (_ BitVec 64))
(declare-const addr (_ BitVec 64))
(declare-const m Int)
(declare-const n Int)
(assert (<= 0 m))
(assert (<= 0 n))
(assert (<= (+ m n) 18446744073709551616))
(assert (not (= (< (bv2nat (bvsub a (bvadd addr ((_ int2bv 64) m)))) n)
                (and (<= m (bv2nat (bvsub a addr)))
                     (< (bv2nat (bvsub a addr)) (+ m n))))))
(check-sat)
"#,
    ),
    (
        "f2_zext64_and_0xfff32",
        r#"
(set-logic QF_BV)
(declare-const z (_ BitVec 64))
(assert (not (= ((_ zero_extend 32) (bvand ((_ extract 31 0) z) #x00000fff))
                (bvand z #x0000000000000fff))))
(check-sat)
"#,
    ),
    (
        "f2_setWidth32_and_ff",
        r#"
(set-logic QF_BV)
(declare-const x (_ BitVec 64))
(assert (not (= (bvand ((_ extract 31 0) x) #x000000ff)
                ((_ zero_extend 24) ((_ extract 7 0) x)))))
(check-sat)
"#,
    ),
    (
        "f3_and2_eq_asr1_and1",
        r#"
(set-logic QF_BV)
(declare-const x (_ BitVec 64))
(assert (not (= (not (= (bvand x (_ bv2 64)) (_ bv0 64)))
                (not (= (bvand (bvashr x (_ bv1 64)) (_ bv1 64)) (_ bv0 64))))))
(check-sat)
"#,
    ),
    (
        "f3_ascii_z_case_mask",
        r#"
(set-logic QF_BV)
(declare-const b (_ BitVec 8))
(assert (not (= (= (bvand ((_ zero_extend 24) b) #xffffffdf) #x0000005a)
                (or (= b #x5a) (= b #x7a)))))
(check-sat)
"#,
    ),
    (
        "f3_extr32_rotateRight_7",
        r#"
(set-logic QF_BV)
(declare-const x (_ BitVec 32))
(assert (not (= ((_ extract 31 0) (bvlshr (concat x x) (_ bv7 64)))
                ((_ rotate_right 7) x))))
(check-sat)
"#,
    ),
    (
        "f5_page_add_lo12",
        r#"
(set-logic ALL)
(declare-const x (_ BitVec 64))
(assert (not (= (bvadd (bvand x #xfffffffffffff000) (bvand x #x0000000000000fff)) x)))
(check-sat)
"#,
    ),
    (
        "f5_orr_add_aligned",
        r#"
(set-logic ALL)
(declare-const sp (_ BitVec 64))
(assert (= (mod (bv2nat sp) 16) 0))
(assert (not (= (bvor (bvadd sp #x0000000000000090) #x0000000000000004)
                (bvadd sp #x0000000000000094))))
(check-sat)
"#,
    ),
    (
        "f5_align8_up",
        r#"
(set-logic ALL)
(declare-const x (_ BitVec 64))
(assert (< (+ (bv2nat x) 7) 18446744073709551616))
(assert (not (= (bv2nat (bvand (bvadd x (_ bv7 64)) (bvnot (_ bv7 64))))
                (* (div (+ (bv2nat x) 7) 8) 8))))
(check-sat)
"#,
    ),
    (
        "f5_and_add_or",
        r#"
(set-logic QF_BV)
(declare-const x (_ BitVec 64))
(declare-const y (_ BitVec 64))
(assert (not (= (bvadd (bvand x y) (bvor x y)) (bvadd x y))))
(check-sat)
"#,
    ),
    (
        "f5_mycroft_zero_byte",
        r#"
(set-logic QF_BV)
(declare-const w (_ BitVec 64))
(assert (not (= (= (bvand (bvand (bvsub w #x0101010101010101) (bvnot w)) #x8080808080808080)
                   #x0000000000000000)
                (and (not (= ((_ extract 7 0) w) #x00))
                     (not (= ((_ extract 15 8) w) #x00))
                     (not (= ((_ extract 23 16) w) #x00))
                     (not (= ((_ extract 31 24) w) #x00))
                     (not (= ((_ extract 39 32) w) #x00))
                     (not (= ((_ extract 47 40) w) #x00))
                     (not (= ((_ extract 55 48) w) #x00))
                     (not (= ((_ extract 63 56) w) #x00))))))
(check-sat)
"#,
    ),
    (
        "f6_le32_or_shifts_eq_append",
        r#"
(set-logic QF_BV)
(declare-const b0 (_ BitVec 8))
(declare-const b1 (_ BitVec 8))
(declare-const b2 (_ BitVec 8))
(declare-const b3 (_ BitVec 8))
(assert (not (= (bvor (bvor (bvor ((_ zero_extend 24) b0)
                                  (bvshl ((_ zero_extend 24) b1) (_ bv8 32)))
                            (bvshl ((_ zero_extend 24) b2) (_ bv16 32)))
                      (bvshl ((_ zero_extend 24) b3) (_ bv24 32)))
                (concat b3 (concat b2 (concat b1 b0))))))
(check-sat)
"#,
    ),
    (
        "f6_le32_roundtrip",
        r#"
(set-logic QF_BV)
(declare-const v (_ BitVec 32))
(assert (not (= (concat ((_ extract 31 24) v)
                (concat ((_ extract 23 16) v)
                (concat ((_ extract 15 8) v)
                        ((_ extract 7 0) v))))
                v)))
(check-sat)
"#,
    ),
    (
        "f7_zero_slt_ofNat64",
        r#"
(set-logic ALL)
(declare-const n Int)
(assert (<= 1 n))
(assert (<= n 256))
(assert (not (bvslt (_ bv0 64) ((_ int2bv 64) n))))
(check-sat)
"#,
    ),
    (
        "f7_f32_nonfinite_exp",
        r#"
(set-logic QF_BV)
(declare-const x (_ BitVec 32))
(assert (not (bvsle (bvand x #x7fffffff) #x7f7fffff)))
(assert (not (= (bvand (bvlshr x (_ bv23 32)) #x000000ff) #x000000ff)))
(check-sat)
"#,
    ),
    (
        "f8_magic_div100",
        r#"
(set-logic ALL)
(declare-const c Int)
(assert (<= 0 c))
(assert (< c 10000))
(assert (not (= (bvlshr (bvmul ((_ zero_extend 32) ((_ int2bv 32) c))
                               ((_ zero_extend 32) #x51eb851f))
                        (_ bv37 64))
                ((_ int2bv 64) (div c 100)))))
(check-sat)
"#,
    ),
    (
        "f9_simd_bsl_xor",
        r#"
(set-logic QF_BV)
(declare-const vd (_ BitVec 128))
(declare-const vn (_ BitVec 128))
(declare-const vm (_ BitVec 128))
(assert (not (= (bvxor (bvand (bvxor vn vm) vd) vm)
                (bvor (bvand vn vd) (bvand vm (bvnot vd))))))
(check-sat)
"#,
    ),
    (
        "hard_orr_msb_toNat",
        r#"
(set-logic ALL)
(declare-const x (_ BitVec 64))
(assert (not (= (+ (bv2nat (bvor x #x8000000000000000))
                   (* 9223372036854775808 (div (bv2nat x) 9223372036854775808)))
                (+ (bv2nat x) 9223372036854775808))))
(check-sat)
"#,
    ),
    (
        "hard_slide_step_val",
        r#"
(set-logic ALL)
(declare-const w (_ BitVec 16))
(assert (not (= (bv2nat ((_ extract 15 0)
                  (ite (bvult ((_ zero_extend 16) w) #x00008000)
                       #x00000000
                       (bvsub ((_ zero_extend 16) w) #x00008000))))
                (ite (< (bv2nat w) 32768) 0 (- (bv2nat w) 32768)))))
(check-sat)
"#,
    ),
    (
        "hard_uf_ite_bv_lia",
        r#"
(set-logic ALL)
(declare-const sp (_ BitVec 64))
(declare-const y Int)
(declare-const z Int)
(declare-const b Bool)
(declare-fun f ((_ BitVec 64)) Int)
(assert (= (mod (bv2nat sp) 16) 0))
(assert (= (f (bvor (bvadd sp #x0000000000000090) #x0000000000000004)) y))
(assert (= z (ite b (+ y 1) (+ (f (bvadd sp #x0000000000000094)) 1))))
(assert (not (= z (+ y 1))))
(check-sat)
"#,
    ),
    (
        "hard_lia_branch_and_bound",
        r#"
(set-logic ALL)
(declare-const x Int)
(assert (= (* 2 x) 1))
(check-sat)
"#,
    ),
    (
        "hard_pop_lowest_bit32",
        r#"
(set-logic QF_BV)
(declare-const m (_ BitVec 32))
(assert (not (= (bvand m (bvnot (bvsub #x00000000 m)))
                (bvsub m (bvand (bvsub #x00000000 m) m)))))
(check-sat)
"#,
    ),
    (
        "hard_euf_congruence_chain",
        r#"
(set-logic ALL)
(declare-const x Int)
(declare-const y Int)
(declare-fun g (Int) Int)
(assert (<= x y))
(assert (<= y x))
(assert (not (= (g (+ x 1)) (g (+ y 1)))))
(check-sat)
"#,
    ),
];

const SAT_CORPUS: &[(&str, &str)] = &[
    (
        "neg_missing_nowrap",
        r#"
(set-logic ALL)
(declare-const sp (_ BitVec 64))
(declare-const n Int)
(assert (<= 0 n))
(assert (<= n 256))
(assert (not (<= (+ (bv2nat (bvsub sp (_ bv320 64))) n) 18446744073709551616)))
(check-sat)
"#,
    ),
    (
        "neg_missing_align",
        r#"
(set-logic ALL)
(declare-const sp (_ BitVec 64))
(assert (not (= (bvor (bvadd sp #x0000000000000090) #x0000000000000004)
                (bvadd sp #x0000000000000094))))
(check-sat)
"#,
    ),
    (
        "neg_and_add_or_wrong",
        r#"
(set-logic QF_BV)
(declare-const x (_ BitVec 64))
(declare-const y (_ BitVec 64))
(assert (not (= (bvadd (bvand x y) (bvor x y)) (bvxor x y))))
(check-sat)
"#,
    ),
];

#[test]
fn test_unsat_corpus_with_verified_proofs() {
    let has_cadical = bv_smt::bitblast::find_cadical(None).is_some();
    const NEEDS_CADICAL: &[&str] = &[
        "f3_and2_eq_asr1_and1",
        "f3_ascii_z_case_mask",
        "f5_mycroft_zero_byte",
        "f7_f32_nonfinite_exp",
        "hard_pop_lowest_bit32",
    ];
    let mut solved = 0;
    let mut skipped = 0;
    let mut failures = Vec::new();
    for &(name, smt) in UNSAT_CORPUS {
        if !has_cadical && NEEDS_CADICAL.contains(&name) {
            skipped += 1;
            continue;
        }
        match run_bv_smt(smt) {
            SolveResult::Unsat { cert } => {
                assert!(!cert.steps.is_empty(), "{name}: empty proof");
                solved += 1;
            }
            other => {
                failures.push(format!("{name}: expected Unsat, got {other:?}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "UNSAT corpus failures ({solved}/{} solved, {skipped} skipped without cadical):\n{}",
        UNSAT_CORPUS.len(),
        failures.join("\n")
    );
    assert!(solved >= 19, "expected >= 19 solved corpus queries, got {solved}");
}

#[test]
fn test_sat_corpus_rejects_false_goals() {
    let has_cadical = bv_smt::bitblast::find_cadical(None).is_some();
    for &(name, smt) in SAT_CORPUS {
        if !has_cadical && name == "neg_and_add_or_wrong" {
            continue;
        }
        match run_bv_smt(smt) {
            SolveResult::Sat { .. } => {}
            SolveResult::Unsat { .. } => panic!("SOUNDNESS BUG: {name} is SAT but returned Unsat!"),
            SolveResult::Unknown(r) => panic!("{name}: expected Sat, got Unknown({r})"),
        }
    }
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0
    }
    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        let span = (hi - lo + 1) as u64;
        lo + (self.next() % span) as i64
    }
}

fn gen_random_lia(rng: &mut Lcg) -> String {
    let nvars = rng.range(2, 4) as usize;
    let nasserts = rng.range(3, 6) as usize;
    let mut s = String::from("(set-logic ALL)\n");
    for v in 0..nvars {
        s.push_str(&format!("(declare-const x{v} Int)\n"));
    }
    for _ in 0..nasserts {
        let mut terms = Vec::new();
        for v in 0..nvars {
            let c = rng.range(-3, 3);
            if c != 0 {
                if c < 0 {
                    terms.push(format!("(* (- {}) x{v})", -c));
                } else {
                    terms.push(format!("(* {c} x{v})"));
                }
            }
        }
        let lhs = if terms.is_empty() {
            "0".to_string()
        } else if terms.len() == 1 {
            terms[0].clone()
        } else {
            format!("(+ {})", terms.join(" "))
        };
        let rhs = rng.range(-6, 6);
        let rhs_s = if rhs < 0 { format!("(- {})", -rhs) } else { format!("{rhs}") };
        let op = match rng.range(0, 3) {
            0 => "<=",
            1 => "<",
            2 => ">=",
            _ => "=",
        };
        s.push_str(&format!("(assert ({op} {lhs} {rhs_s}))\n"));
    }
    s.push_str("(check-sat)\n");
    s
}

fn gen_random_bv(rng: &mut Lcg) -> String {
    let w = if rng.range(0, 1) == 0 { 8 } else { 16 };
    let mut s = format!(
        "(set-logic QF_BV)\n(declare-const a (_ BitVec {w}))\n(declare-const b (_ BitVec {w}))\n"
    );
    let mask = (1u64 << w) - 1;
    let c1 = rng.next() & mask;
    let c2 = rng.next() & mask;
    let ops = [
        format!("(bvadd a (_ bv{c1} {w}))"),
        format!("(bvsub a b)"),
        format!("(bvand a (_ bv{c1} {w}))"),
        format!("(bvor a (_ bv{c2} {w}))"),
        format!("(bvxor a b)"),
        format!("(bvshl a (_ bv2 {w}))"),
        format!("(bvlshr b (_ bv1 {w}))"),
    ];
    let e1 = &ops[(rng.next() as usize) % ops.len()];
    let e2 = &ops[(rng.next() as usize) % ops.len()];
    let cmp = match rng.range(0, 4) {
        0 => "=",
        1 => "bvult",
        2 => "bvule",
        3 => "bvslt",
        _ => "bvsle",
    };
    s.push_str(&format!("(assert ({cmp} {e1} {e2}))\n"));
    let e3 = &ops[(rng.next() as usize) % ops.len()];
    s.push_str(&format!("(assert (not (= {e3} (_ bv{c2} {w}))))\n"));
    s.push_str("(check-sat)\n");
    s
}

#[test]
fn test_differential_fuzz_against_z3() {
    let z3 = find_z3();
    let mut rng = Lcg(0x5eed_c0de_1129_2026);
    let mut unsat_verified = 0;
    let mut sat_checked = 0;

    for i in 0..200 {
        let smt = if i < 120 {
            gen_random_lia(&mut rng)
        } else {
            gen_random_bv(&mut rng)
        };
        let res = run_bv_smt(&smt);
        let bv_status = match &res {
            SolveResult::Unsat { .. } => {
                unsat_verified += 1;
                "unsat"
            }
            SolveResult::Sat { .. } => {
                sat_checked += 1;
                "sat"
            }
            SolveResult::Unknown(_) => "unknown",
        };
        if let Some(ref z3_bin) = z3
            && let Some(z3_status) = run_z3(z3_bin, &smt)
        {
            if (bv_status == "unsat" && z3_status == "sat")
                || (bv_status == "sat" && z3_status == "unsat")
            {
                panic!(
                    "DIFFERENTIAL SOUNDNESS MISMATCH on query #{i}: bv-smt={bv_status}, z3={z3_status}\n{smt}"
                );
            }
        }
    }
    assert!(unsat_verified > 10, "expected >= 10 verified unsat fuzz cases, got {unsat_verified}");
    assert!(sat_checked > 10, "expected >= 10 sat fuzz cases, got {sat_checked}");
}

#[test]
fn test_nary_int_mul_farkas_proof_verified() {
    let smt = r#"
(set-logic ALL)
(declare-const x Int)
(assert (<= 0 x))
(assert (<= (* 2 (+ x 1) 3) 5))
(check-sat)
"#;
    match run_bv_smt(smt) {
        SolveResult::Unsat { .. } => {}
        other => panic!("expected verified Unsat for n-ary IntMul, got {other:?}"),
    }
}

#[test]
fn test_nested_mod_int2bv_setwidth_and_mask_verified() {
    // 1. `(BitVec.ofNat 64 n).setWidth 32 = BitVec.ofNat 32 n`
    //    -> `mod (mod n 2^64) 2^32 = mod n 2^32` (Case A, equality-bridged via `Int2BvMod`).
    let q1 = r#"
(set-logic ALL)
(declare-const n Int)
(assert (<= 0 n))
(assert (not (= ((_ extract 31 0) ((_ int2bv 64) n)) ((_ int2bv 32) n))))
(check-sat)
"#;
    match run_bv_smt(q1) {
        SolveResult::Unsat { .. } => {}
        other => panic!("expected verified Unsat for setWidth(int2bv 64 n), got {other:?}"),
    }

    // 2. `(BitVec.ofNat 64 d &&& 511#64) = BitVec.ofNat 64 (d % 512)`
    //    -> `mod (mod d 2^64) 512 = mod (mod d 512) 2^64` (Case A + Case B).
    let q2 = r#"
(set-logic ALL)
(declare-const d Int)
(assert (<= 0 d))
(assert (not (= (bvand ((_ int2bv 64) d) (_ bv511 64)) ((_ int2bv 64) (mod d 512)))))
(check-sat)
"#;
    match run_bv_smt(q2) {
        SolveResult::Unsat { .. } => {}
        other => panic!("expected verified Unsat for mask(int2bv 64 d) = int2bv(d mod 512), got {other:?}"),
    }

    // 3. Direct syntactic nested `IntMod` versions (both Case A and Case B).
    let q3 = r#"
(set-logic ALL)
(declare-const n Int)
(assert (not (= (mod (mod n 18446744073709551616) 4294967296) (mod n 4294967296))))
(check-sat)
"#;
    match run_bv_smt(q3) {
        SolveResult::Unsat { .. } => {}
        other => panic!("expected verified Unsat for syntactic Case A nested mod, got {other:?}"),
    }

    let q4 = r#"
(set-logic ALL)
(declare-const d Int)
(assert (not (= (mod (mod d 18446744073709551616) 512) (mod (mod d 512) 18446744073709551616))))
(check-sat)
"#;
    match run_bv_smt(q4) {
        SolveResult::Unsat { .. } => {}
        other => panic!("expected verified Unsat for syntactic Case A+B nested mod, got {other:?}"),
    }
}

/// Hard 64-bit semiprime factoring query that causes CaDiCaL bit-blasting to run for seconds+.
const HARD_FACTORING_SMT: &str = r#"
(set-logic QF_BV)
(declare-const x (_ BitVec 64))
(declare-const y (_ BitVec 64))
(assert (= (bvmul x y) #xf83f1d1f21a1a759))
(assert (bvugt x #x0000000000000001))
(assert (bvugt y #x0000000000000001))
(assert (bvult x #x0000000100000000))
(assert (bvult y #x0000000100000000))
(check-sat)
"#;

#[test]
fn test_timeout_aborts_cadical_bitblast_promptly() {
    let mut prob = parse_smt2(HARD_FACTORING_SMT).expect("parse_smt2 failed");
    let cfg = SolverConfig {
        timeout_ms: Some(25),
        enable_bitblast: true,
        ..SolverConfig::default()
    };
    let start = std::time::Instant::now();
    let res = solve_problem(&mut prob, &cfg).expect("solve_problem failed");
    let elapsed = start.elapsed();
    assert!(
        matches!(res, SolveResult::Unknown(ref r) if r == "timeout"),
        "expected Unknown(timeout), got {res:?}"
    );
    assert!(
        elapsed.as_millis() < 500,
        "timeout took too long: {elapsed:?}"
    );
}

#[test]
fn test_timeout_aborts_cdcl_lia_promptly() {
    // Hard pigeonhole-like propositional/LIA search with bitblasting disabled.
    let mut smt = String::from("(set-logic ALL)\n");
    let pigeons = 10usize;
    let holes = 9usize;
    for p in 0..pigeons {
        for h in 0..holes {
            smt.push_str(&format!("(declare-const p_{p}_{h} Bool)\n"));
        }
    }
    for p in 0..pigeons {
        smt.push_str("(assert (or");
        for h in 0..holes {
            smt.push_str(&format!(" p_{p}_{h}"));
        }
        smt.push_str("))\n");
    }
    for h in 0..holes {
        for p1 in 0..pigeons {
            for p2 in (p1 + 1)..pigeons {
                smt.push_str(&format!("(assert (or (not p_{p1}_{h}) (not p_{p2}_{h})))\n"));
            }
        }
    }
    smt.push_str("(check-sat)\n");

    let mut prob = parse_smt2(&smt).expect("parse_smt2 failed");
    let cfg = SolverConfig {
        max_conflicts: 10_000_000,
        timeout_ms: Some(1),
        enable_bitblast: false,
        ..SolverConfig::default()
    };
    let start = std::time::Instant::now();
    let res = solve_problem(&mut prob, &cfg).expect("solve_problem failed");
    let elapsed = start.elapsed();
    assert!(
        matches!(res, SolveResult::Unknown(ref r) if r == "timeout"),
        "expected Unknown(timeout), got {res:?}"
    );
    assert!(
        elapsed.as_millis() < 500,
        "CDCL timeout took too long: {elapsed:?}"
    );
}

#[test]
fn test_cli_timeout_ms_flag_exits_zero_with_unknown() {
    let bin = env!("CARGO_BIN_EXE_bv-smt");
    let start = std::time::Instant::now();
    let mut child = Command::new(bin)
        .args(["--timeout-ms", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn bv-smt CLI");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(HARD_FACTORING_SMT.as_bytes())
        .expect("failed to write SMT input");
    let out = child.wait_with_output().expect("failed to wait on bv-smt");
    let elapsed = start.elapsed();
    assert!(
        out.status.success(),
        "expected exit code 0 on timeout, got {:?}",
        out.status
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.trim(), "unknown", "unexpected stdout: {stdout:?}");
    assert!(
        elapsed.as_millis() < 500,
        "CLI --timeout-ms 1 took too long: {elapsed:?}"
    );
}
