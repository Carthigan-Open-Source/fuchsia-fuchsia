// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Integration tests for `bv-smt --solve-limb` (multi-limb polynomial quotient & carry-witness
//! solver) across standard cryptographic arithmetic patterns and negative cases.

use bv_smt::bigint::BigInt;
use bv_smt::limb::{LimbHyp, LimbRequest, LimbResponse, PolyExpr, mod_inv, solve_limb, verify_witness};
use std::io::Write;
use std::process::{Command, Stdio};

fn c_u64(v: u64) -> PolyExpr {
    PolyExpr::constant(BigInt::from_u64(v))
}

fn c_pow2(exp: u32) -> PolyExpr {
    PolyExpr::constant(BigInt::pow2(exp))
}

fn c_bi(v: BigInt) -> PolyExpr {
    PolyExpr::constant(v)
}

fn v(id: u32) -> PolyExpr {
    PolyExpr::var(id)
}

fn add(a: PolyExpr, b: PolyExpr) -> PolyExpr {
    PolyExpr::add(a, b)
}

fn sub(a: PolyExpr, b: PolyExpr) -> PolyExpr {
    PolyExpr::sub(a, b)
}

fn mul(a: PolyExpr, b: PolyExpr) -> PolyExpr {
    PolyExpr::mul(a, b)
}

fn sum_exprs(exprs: Vec<PolyExpr>) -> PolyExpr {
    exprs.into_iter().reduce(add).unwrap_or_else(PolyExpr::zero)
}

fn radix_poly(vars: &[u32], radix_bits: u32) -> PolyExpr {
    let terms: Vec<PolyExpr> = vars
        .iter()
        .enumerate()
        .map(|(i, &id)| {
            if i == 0 {
                v(id)
            } else {
                mul(c_pow2((i as u32) * radix_bits), v(id))
            }
        })
        .collect();
    sum_exprs(terms)
}

fn assert_proved(req: &LimbRequest) -> (PolyExpr, Vec<PolyExpr>) {
    let resp = solve_limb(req);
    match resp {
        LimbResponse::Proved { quotient, cofactors } => {
            assert_eq!(cofactors.len(), req.hyps.len(), "cofactors length mismatch");
            assert!(
                verify_witness(req, &quotient, &cofactors),
                "witness failed independent verification"
            );
            (quotient, cofactors)
        }
        LimbResponse::Unknown { reason } => {
            panic!("expected Proved, got Unknown: {reason}");
        }
    }
}

fn assert_unknown(req: &LimbRequest) {
    let resp = solve_limb(req);
    match resp {
        LimbResponse::Unknown { .. } => {}
        LimbResponse::Proved { quotient, cofactors } => {
            panic!("expected Unknown, got Proved(q={quotient:?}, k={cofactors:?})");
        }
    }
}

/// Pattern 1: 64x64->128 MUL+UMULH widening product and 2-product column MAC
/// (`H + y*a + z*b = L + H' * 2^64`).
#[test]
fn pattern1_mul_umulh_and_two_product_column_mac() {
    // 1a. Single widening product: lo + 2^64 * hi = x * y
    let req_mul = LimbRequest {
        lhs: add(v(2), mul(c_pow2(64), v(3))),
        rhs: mul(v(0), v(1)),
        modulus: BigInt::zero(),
        hyps: vec![LimbHyp {
            lhs: add(v(2), mul(c_pow2(64), v(3))),
            rhs: mul(v(0), v(1)),
        }],
        timeout_ms: 2000,
    };
    assert_proved(&req_mul);

    // 1b. Two-product column MAC: H + y*a + z*b = L + H' * 2^64
    // Inputs: H=0, y=1, a=2, z=3, b=4
    // Intermediates: p1_lo=5, p1_hi=6, p2_lo=7, p2_hi=8, s1=9, c1=10, L=11, c2=12, H'=13
    let hyps = vec![
        LimbHyp { lhs: add(v(5), mul(c_pow2(64), v(6))), rhs: mul(v(1), v(2)) },
        LimbHyp { lhs: add(v(7), mul(c_pow2(64), v(8))), rhs: mul(v(3), v(4)) },
        LimbHyp { lhs: add(v(9), mul(c_pow2(64), v(10))), rhs: add(v(0), v(5)) },
        LimbHyp { lhs: add(v(11), mul(c_pow2(64), v(12))), rhs: add(v(9), v(7)) },
        LimbHyp {
            lhs: v(13),
            rhs: sum_exprs(vec![v(6), v(8), v(10), v(12)]),
        },
    ];
    let req_mac = LimbRequest {
        lhs: sum_exprs(vec![v(0), mul(v(1), v(2)), mul(v(3), v(4))]),
        rhs: add(v(11), mul(c_pow2(64), v(13))),
        modulus: BigInt::zero(),
        hyps,
        timeout_ms: 2000,
    };
    let (q, _) = assert_proved(&req_mac);
    assert_eq!(q, PolyExpr::zero());
}

/// Pattern 2: 128-bit ADDS+ADC carry chain and 4-limb 64-bit squaring carry chain
/// (`L + H * 2^256 = x^2`).
#[test]
fn pattern2_adds_adc_and_4limb_squaring_carry_chain() {
    // 2a. 128-bit ADDS + ADC:
    // a0=0, a1=1, b0=2, b1=3, r0=4, c0=5, r1=6, c1=7
    let req_add128 = LimbRequest {
        lhs: add(add(v(4), mul(c_pow2(64), v(6))), mul(c_pow2(128), v(7))),
        rhs: add(add(v(0), mul(c_pow2(64), v(1))), add(v(2), mul(c_pow2(64), v(3)))),
        modulus: BigInt::zero(),
        hyps: vec![
            LimbHyp { lhs: add(v(4), mul(c_pow2(64), v(5))), rhs: add(v(0), v(2)) },
            LimbHyp {
                lhs: add(v(6), mul(c_pow2(64), v(7))),
                rhs: sum_exprs(vec![v(1), v(3), v(5)]),
            },
        ],
        timeout_ms: 2000,
    };
    assert_proved(&req_add128);

    // 2b. 4-limb 64-bit squaring: L + H * 2^256 = (x0 + x1*2^64 + x2*2^128 + x3*2^192)^2
    let mut next_id = 4u32;
    let mut fresh = || {
        let id = next_id;
        next_id += 1;
        id
    };

    let mut hyps = Vec::new();
    let mut diag = [(0u32, 0u32); 4];
    for i in 0..4u32 {
        let lo = fresh();
        let hi = fresh();
        diag[i as usize] = (lo, hi);
        hyps.push(LimbHyp {
            lhs: add(v(lo), mul(c_pow2(64), v(hi))),
            rhs: mul(v(i), v(i)),
        });
    }

    let mut cross = [[(0u32, 0u32); 4]; 4];
    for i in 0..4usize {
        for j in (i + 1)..4usize {
            let lo = fresh();
            let hi = fresh();
            cross[i][j] = (lo, hi);
            hyps.push(LimbHyp {
                lhs: add(v(lo), mul(c_pow2(64), v(hi))),
                rhs: mul(v(i as u32), v(j as u32)),
            });
        }
    }

    // Build column sums for columns 0..7 with carries c[0..7] -> output limbs r[0..8].
    let mut col_terms: Vec<Vec<PolyExpr>> = vec![Vec::new(); 8];
    for i in 0..4usize {
        col_terms[2 * i].push(v(diag[i].0));
        col_terms[2 * i + 1].push(v(diag[i].1));
    }
    for i in 0..4usize {
        for j in (i + 1)..4usize {
            col_terms[i + j].push(mul(c_u64(2), v(cross[i][j].0)));
            col_terms[i + j + 1].push(mul(c_u64(2), v(cross[i][j].1)));
        }
    }

    let mut r_limbs = Vec::with_capacity(8);
    let mut prev_carry: Option<u32> = None;
    for col in 0..7usize {
        let r_k = fresh();
        let c_k = fresh();
        let mut rhs_terms = col_terms[col].clone();
        if let Some(pc) = prev_carry {
            rhs_terms.push(v(pc));
        }
        hyps.push(LimbHyp {
            lhs: add(v(r_k), mul(c_pow2(64), v(c_k))),
            rhs: sum_exprs(rhs_terms),
        });
        r_limbs.push(r_k);
        prev_carry = Some(c_k);
    }
    // Top limb r_7 = col_terms[7] + c_6.
    let r_7 = fresh();
    let mut top_terms = col_terms[7].clone();
    top_terms.push(v(prev_carry.unwrap()));
    hyps.push(LimbHyp { lhs: v(r_7), rhs: sum_exprs(top_terms) });
    r_limbs.push(r_7);

    let x_expr = radix_poly(&[0, 1, 2, 3], 64);
    let l_expr = radix_poly(&r_limbs[0..4], 64);
    let h_expr = radix_poly(&r_limbs[4..8], 64);

    let req_sq = LimbRequest {
        lhs: add(l_expr, mul(c_pow2(256), h_expr)),
        rhs: PolyExpr::pow(x_expr, 2),
        modulus: BigInt::zero(),
        hyps,
        timeout_ms: 2000,
    };
    let (q, _) = assert_proved(&req_sq);
    assert_eq!(q, PolyExpr::zero());
}

/// Pattern 3: Radix-2^51 5-limb carry propagation & Solinas reduction mod (2^255 - 19).
#[test]
fn pattern3_radix51_5limb_carry_and_solinas_mod_2p255_minus_19() {
    let p = &BigInt::pow2(255) - &BigInt::from_u64(19);
    // Input limbs: x0..x4 = 0..4
    // Carry pass: y0..y4 = 5..9, c0..c4 = 10..14
    // Fold pass: z0 = 15 (y0 + 19*c4), w0 = 16, c5 = 17, w1 = 18
    let hyps = vec![
        LimbHyp { lhs: add(v(5), mul(c_pow2(51), v(10))), rhs: v(0) },
        LimbHyp { lhs: add(v(6), mul(c_pow2(51), v(11))), rhs: add(v(1), v(10)) },
        LimbHyp { lhs: add(v(7), mul(c_pow2(51), v(12))), rhs: add(v(2), v(11)) },
        LimbHyp { lhs: add(v(8), mul(c_pow2(51), v(13))), rhs: add(v(3), v(12)) },
        LimbHyp { lhs: add(v(9), mul(c_pow2(51), v(14))), rhs: add(v(4), v(13)) },
        LimbHyp { lhs: v(15), rhs: add(v(5), mul(c_u64(19), v(14))) },
        LimbHyp { lhs: add(v(16), mul(c_pow2(51), v(17))), rhs: v(15) },
        LimbHyp { lhs: v(18), rhs: add(v(6), v(17)) },
    ];
    let req = LimbRequest {
        lhs: radix_poly(&[16, 18, 7, 8, 9], 51),
        rhs: radix_poly(&[0, 1, 2, 3, 4], 51),
        modulus: p.clone(),
        hyps,
        timeout_ms: 2000,
    };
    let (q, _) = assert_proved(&req);
    assert_eq!(q, PolyExpr::neg(v(14)));

    // Also verify schoolbook 5x5 multiplication with Solinas 19-fold (pure mod-p, no hyps).
    let a = [0, 1, 2, 3, 4];
    let b = [5, 6, 7, 8, 9];
    let mut h_limbs = Vec::new();
    for k in 0..5usize {
        let mut terms = Vec::new();
        for i in 0..5usize {
            for j in 0..5usize {
                if i + j == k {
                    terms.push(mul(v(a[i]), v(b[j])));
                } else if i + j == k + 5 {
                    terms.push(mul(c_u64(19), mul(v(a[i]), v(b[j]))));
                }
            }
        }
        let coeff = if k == 0 {
            sum_exprs(terms)
        } else {
            mul(c_pow2((k as u32) * 51), sum_exprs(terms))
        };
        h_limbs.push(coeff);
    }
    let req_mul = LimbRequest {
        lhs: sum_exprs(h_limbs),
        rhs: mul(radix_poly(&a, 51), radix_poly(&b, 51)),
        modulus: p,
        hyps: vec![],
        timeout_ms: 2000,
    };
    assert_proved(&req_mul);
}

/// Pattern 4: Radix-2^52 5-limb CIOS Montgomery multiplication
/// (`R = 2^260`, `p = 2^252 + 27742317777372353535851937790883648493`).
#[test]
fn pattern4_radix52_5limb_cios_montgomery() {
    let p = &BigInt::pow2(252)
        + &BigInt::parse_dec("27742317777372353535851937790883648493").unwrap();
    let b_const = c_pow2(52);
    let r_const = c_pow2(260);

    // 4a. Macro 5-iteration CIOS:
    // a0..a4 = 0..4, b = 5, t0..t4 = 6..10, u = 11, m0..m4 = 12..16
    let mut hyps = vec![LimbHyp { lhs: v(6), rhs: PolyExpr::zero() }];
    let states = [6, 7, 8, 9, 10, 11];
    for i in 0..5usize {
        hyps.push(LimbHyp {
            lhs: mul(b_const.clone(), v(states[i + 1])),
            rhs: sum_exprs(vec![
                v(states[i]),
                mul(v(i as u32), v(5)),
                mul(v(12 + i as u32), c_bi(p.clone())),
            ]),
        });
    }

    // Target A: u * R == a * b (mod p)
    let req_a = LimbRequest {
        lhs: mul(v(11), r_const),
        rhs: mul(radix_poly(&[0, 1, 2, 3, 4], 52), v(5)),
        modulus: p.clone(),
        hyps: hyps.clone(),
        timeout_ms: 2000,
    };
    assert_proved(&req_a);

    // Target B (modular inverse form): u == R^{-1} * a * b (mod p)
    let r_inv = mod_inv(&BigInt::pow2(260), &p).unwrap();
    let req_b = LimbRequest {
        lhs: v(11),
        rhs: mul(c_bi(r_inv), mul(radix_poly(&[0, 1, 2, 3, 4], 52), v(5))),
        modulus: p.clone(),
        hyps,
        timeout_ms: 2000,
    };
    assert_proved(&req_b);

    // 4b. Full limb-level single CIOS reduction step:
    // Input accumulator t0..t5 = 0..5, quotient digit m = 6,
    // carries c0..c5 = 7..12, output limbs u0..u4 = 13..17 (with u5 = c5).
    let mask52 = BigInt::mask(52);
    let p_limbs: Vec<BigInt> = (0..5)
        .map(|i| p.shr((i as u32) * 52).bitand(&mask52))
        .collect();
    let mut limb_hyps = vec![LimbHyp {
        lhs: mul(c_pow2(52), v(7)),
        rhs: add(v(0), mul(v(6), c_bi(p_limbs[0].clone()))),
    }];
    for k in 0..4usize {
        limb_hyps.push(LimbHyp {
            lhs: add(v(13 + k as u32), mul(c_pow2(52), v(8 + k as u32))),
            rhs: sum_exprs(vec![
                v(1 + k as u32),
                mul(v(6), c_bi(p_limbs[k + 1].clone())),
                v(7 + k as u32),
            ]),
        });
    }
    limb_hyps.push(LimbHyp {
        lhs: add(v(17), mul(c_pow2(52), v(12))),
        rhs: add(v(5), v(11)),
    });
    let req_limb = LimbRequest {
        lhs: mul(c_pow2(52), radix_poly(&[13, 14, 15, 16, 17, 12], 52)),
        rhs: radix_poly(&[0, 1, 2, 3, 4, 5], 52),
        modulus: p,
        hyps: limb_hyps,
        timeout_ms: 2000,
    };
    let (q, _) = assert_proved(&req_limb);
    assert_eq!(q, v(6));
}

/// Pattern 5: Radix-2^64 6-limb 384-bit CIOS Montgomery step
/// (`R = 2^384`, `p = 2^384 - 2^128 - 2^96 + 2^32 - 1`).
#[test]
fn pattern5_radix64_6limb_p384_cios_montgomery() {
    let p384 = &(&(&(&BigInt::pow2(384) - &BigInt::pow2(128)) - &BigInt::pow2(96))
        + &BigInt::pow2(32))
        - &BigInt::one();

    // 5a. 6-iteration CIOS chain: u * 2^384 == a * b (mod P-384)
    // a0..a5 = 0..5, b = 6, t0..t5 = 7..12, u = 13, m0..m5 = 14..19
    let mut hyps = vec![LimbHyp { lhs: v(7), rhs: PolyExpr::zero() }];
    let states = [7, 8, 9, 10, 11, 12, 13];
    for i in 0..6usize {
        hyps.push(LimbHyp {
            lhs: mul(c_pow2(64), v(states[i + 1])),
            rhs: sum_exprs(vec![
                v(states[i]),
                mul(v(i as u32), v(6)),
                mul(v(14 + i as u32), c_bi(p384.clone())),
            ]),
        });
    }
    let req_macro = LimbRequest {
        lhs: mul(v(13), c_pow2(384)),
        rhs: mul(radix_poly(&[0, 1, 2, 3, 4, 5], 64), v(6)),
        modulus: p384.clone(),
        hyps,
        timeout_ms: 2000,
    };
    assert_proved(&req_macro);

    // 5b. Full limb-level 6-limb CIOS step with MUL+UMULH and carry chain:
    // t0..t6 = 0..6, m = 7
    // p_lo[0..6] = 8..13, p_hi[0..6] = 14..19
    // c[0..6] = 20..25, u[0..6] = 26..31 (with top carry c6 = 26_carry = 32)
    let mask64 = BigInt::mask(64);
    let p_limbs: Vec<BigInt> = (0..6)
        .map(|i| p384.shr((i as u32) * 64).bitand(&mask64))
        .collect();
    let mut limb_hyps = Vec::new();
    for k in 0..6usize {
        limb_hyps.push(LimbHyp {
            lhs: add(v(8 + k as u32), mul(c_pow2(64), v(14 + k as u32))),
            rhs: mul(v(7), c_bi(p_limbs[k].clone())),
        });
    }
    // Step 0 cancels low 64 bits: 0 + 2^64 * c0 = t0 + p_lo[0]
    limb_hyps.push(LimbHyp {
        lhs: mul(c_pow2(64), v(20)),
        rhs: add(v(0), v(8)),
    });
    // Steps k = 1..5: u_{k-1} + 2^64 * c_k = t_k + p_lo[k] + p_hi[k-1] + c_{k-1}
    for k in 1..6usize {
        limb_hyps.push(LimbHyp {
            lhs: add(v(26 + (k - 1) as u32), mul(c_pow2(64), v(20 + k as u32))),
            rhs: sum_exprs(vec![
                v(k as u32),
                v(8 + k as u32),
                v(14 + (k - 1) as u32),
                v(20 + (k - 1) as u32),
            ]),
        });
    }
    // Final column: u_5 + 2^64 * c_6 = t_6 + p_hi[5] + c_5
    limb_hyps.push(LimbHyp {
        lhs: add(v(31), mul(c_pow2(64), v(32))),
        rhs: sum_exprs(vec![v(6), v(19), v(25)]),
    });

    let req_step = LimbRequest {
        lhs: mul(c_pow2(64), radix_poly(&[26, 27, 28, 29, 30, 31, 32], 64)),
        rhs: radix_poly(&[0, 1, 2, 3, 4, 5, 6], 64),
        modulus: p384,
        hyps: limb_hyps,
        timeout_ms: 2000,
    };
    let (q, _) = assert_proved(&req_step);
    assert_eq!(q, v(7));
}

/// Pattern 6: Radix-2^26 5-limb carry & fold mod (2^130 - 5).
#[test]
fn pattern6_radix26_5limb_carry_and_fold_mod_2p130_minus_5() {
    let p = &BigInt::pow2(130) - &BigInt::from_u64(5);
    // x0..x4 = 0..4, y0..y4 = 5..9, c0..c4 = 10..14, z0 = 15, w0 = 16, c5 = 17, w1 = 18
    let hyps = vec![
        LimbHyp { lhs: add(v(5), mul(c_pow2(26), v(10))), rhs: v(0) },
        LimbHyp { lhs: add(v(6), mul(c_pow2(26), v(11))), rhs: add(v(1), v(10)) },
        LimbHyp { lhs: add(v(7), mul(c_pow2(26), v(12))), rhs: add(v(2), v(11)) },
        LimbHyp { lhs: add(v(8), mul(c_pow2(26), v(13))), rhs: add(v(3), v(12)) },
        LimbHyp { lhs: add(v(9), mul(c_pow2(26), v(14))), rhs: add(v(4), v(13)) },
        LimbHyp { lhs: v(15), rhs: add(v(5), mul(c_u64(5), v(14))) },
        LimbHyp { lhs: add(v(16), mul(c_pow2(26), v(17))), rhs: v(15) },
        LimbHyp { lhs: v(18), rhs: add(v(6), v(17)) },
    ];
    let req = LimbRequest {
        lhs: radix_poly(&[16, 18, 7, 8, 9], 26),
        rhs: radix_poly(&[0, 1, 2, 3, 4], 26),
        modulus: p,
        hyps,
        timeout_ms: 2000,
    };
    let (q, _) = assert_proved(&req);
    assert_eq!(q, PolyExpr::neg(v(14)));
}

/// Pattern 7: Barrett reduction (q = 3329) and Montgomery reduction (R = 2^16, q = 3329).
#[test]
fn pattern7_barrett_and_montgomery_mod_3329() {
    let q = BigInt::from_u64(3329);

    // 7a. Barrett reduction:
    // a = 0, prod = 1, t = 2, r = 3, tq = 4, res = 5
    // Unused intermediate hyps (prod, t*2^26 + r) must receive cofactor 0.
    let req_barrett = LimbRequest {
        lhs: v(5),
        rhs: v(0),
        modulus: q.clone(),
        hyps: vec![
            LimbHyp { lhs: v(1), rhs: mul(c_u64(20159), v(0)) },
            LimbHyp {
                lhs: add(mul(c_pow2(26), v(2)), v(3)),
                rhs: add(v(1), c_pow2(25)),
            },
            LimbHyp { lhs: v(4), rhs: mul(c_u64(3329), v(2)) },
            LimbHyp { lhs: v(5), rhs: sub(v(0), v(4)) },
        ],
        timeout_ms: 2000,
    };
    let (quot, k) = assert_proved(&req_barrett);
    assert_eq!(quot, PolyExpr::neg(v(2)));
    assert_eq!(k[0], PolyExpr::zero());
    assert_eq!(k[1], PolyExpr::zero());

    // 7b. Montgomery reduction (R = 2^16, q = 3329):
    // a = 0, t = 1, u = 2, hyp: 2^16 * u = a - 3329 * t
    let mont_hyp = LimbHyp {
        lhs: mul(c_pow2(16), v(2)),
        rhs: sub(v(0), mul(c_u64(3329), v(1))),
    };

    // Form 1: u * 2^16 == a (mod 3329)
    let req_mont_a = LimbRequest {
        lhs: mul(c_pow2(16), v(2)),
        rhs: v(0),
        modulus: q.clone(),
        hyps: vec![mont_hyp.clone()],
        timeout_ms: 2000,
    };
    let (quot_a, _) = assert_proved(&req_mont_a);
    assert_eq!(quot_a, PolyExpr::neg(v(1)));

    // Form 2: u == 169 * a (mod 3329), since 169 * 2^16 == 1 (mod 3329)
    let req_mont_b = LimbRequest {
        lhs: v(2),
        rhs: mul(c_u64(169), v(0)),
        modulus: q,
        hyps: vec![mont_hyp],
        timeout_ms: 2000,
    };
    assert_proved(&req_mont_b);
}

/// Pattern 8: Negative tests must cleanly return `{"status": "unknown", ...}`.
#[test]
fn pattern8_negative_cases_return_unknown() {
    // 8a. False ring identity: x + 1 = x
    assert_unknown(&LimbRequest {
        lhs: add(v(0), PolyExpr::one()),
        rhs: v(0),
        modulus: BigInt::zero(),
        hyps: vec![],
        timeout_ms: 2000,
    });

    // 8b. False mod-p congruence: 2^255 * c == 18 * c (mod 2^255 - 19)
    let p25519 = &BigInt::pow2(255) - &BigInt::from_u64(19);
    assert_unknown(&LimbRequest {
        lhs: mul(c_pow2(255), v(0)),
        rhs: mul(c_u64(18), v(0)),
        modulus: p25519,
        hyps: vec![],
        timeout_ms: 2000,
    });

    // 8c. Exact integer non-divisibility: hyp 2*x = 2*y cannot prove x = y in Z[x,y]
    assert_unknown(&LimbRequest {
        lhs: v(0),
        rhs: v(1),
        modulus: BigInt::zero(),
        hyps: vec![LimbHyp { lhs: mul(c_u64(2), v(0)), rhs: mul(c_u64(2), v(1)) }],
        timeout_ms: 2000,
    });

    // 8d. Composite modulus non-invertibility: hyp 2*x = 0 cannot prove x == 0 (mod 6)
    assert_unknown(&LimbRequest {
        lhs: v(0),
        rhs: PolyExpr::zero(),
        modulus: BigInt::from_u64(6),
        hyps: vec![LimbHyp { lhs: mul(c_u64(2), v(0)), rhs: PolyExpr::zero() }],
        timeout_ms: 2000,
    });
}

/// Extra test: cyclic linear algebra fallback and nonlinear S-polynomial ideal membership.
#[test]
fn linear_algebra_and_nonlinear_spoly_fallbacks() {
    // Cyclic linear system over Z: a + b = 10, a - b = 4 => 2*a = 14
    let req_lin = LimbRequest {
        lhs: mul(c_u64(2), v(0)),
        rhs: c_u64(14),
        modulus: BigInt::zero(),
        hyps: vec![
            LimbHyp { lhs: add(v(0), v(1)), rhs: c_u64(10) },
            LimbHyp { lhs: sub(v(0), v(1)), rhs: c_u64(4) },
        ],
        timeout_ms: 2000,
    };
    assert_proved(&req_lin);

    // Nonlinear ideal membership: x^2 = y, x*z = w => y*z = x*w
    let req_nl = LimbRequest {
        lhs: mul(v(1), v(2)),
        rhs: mul(v(0), v(3)),
        modulus: BigInt::zero(),
        hyps: vec![
            LimbHyp { lhs: PolyExpr::pow(v(0), 2), rhs: v(1) },
            LimbHyp { lhs: mul(v(0), v(2)), rhs: v(3) },
        ],
        timeout_ms: 2000,
    };
    assert_proved(&req_nl);
}

/// CLI end-to-end wire-schema test for `bv-smt --solve-limb`.
#[test]
fn cli_solve_limb_wire_schema_roundtrip() {
    let bin = env!("CARGO_BIN_EXE_bv-smt");
    let req_json = r#"{
        "lhs": {"op": "Mul", "a": {"op": "Const", "val": "65536"}, "b": {"op": "Var", "id": 2}},
        "rhs": {"op": "Var", "id": 0},
        "modulus": "3329",
        "hyps": [
            {
                "lhs": {"op": "Mul", "a": {"op": "Const", "val": "65536"}, "b": {"op": "Var", "id": 2}},
                "rhs": {"op": "Sub", "a": {"op": "Var", "id": 0}, "b": {"op": "Mul", "a": {"op": "Const", "val": "3329"}, "b": {"op": "Var", "id": 1}}}
            }
        ],
        "timeout_ms": 2000
    }"#;

    let mut child = Command::new(bin)
        .arg("--solve-limb")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bv-smt");
    child.stdin.as_mut().unwrap().write_all(req_json.as_bytes()).unwrap();
    let out = child.wait_with_output().expect("wait bv-smt");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "expected single-line JSON output, got: {stdout}");

    let req: LimbRequest = serde_json::from_str(req_json).unwrap();
    let resp: LimbResponse = serde_json::from_str(stdout.trim()).unwrap();
    match resp {
        LimbResponse::Proved { quotient, cofactors } => {
            assert!(verify_witness(&req, &quotient, &cofactors));
        }
        other => panic!("expected Proved, got {other:?}"),
    }

    // Negative CLI case: omitted `modulus` and `hyps` default cleanly.
    let neg_json = r#"{
        "lhs": {"op": "Add", "a": {"op": "Var", "id": 0}, "b": {"op": "Const", "val": "1"}},
        "rhs": {"op": "Var", "id": 0}
    }"#;
    let mut child2 = Command::new(bin)
        .arg("--solve-limb")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bv-smt");
    child2.stdin.as_mut().unwrap().write_all(neg_json.as_bytes()).unwrap();
    let out2 = child2.wait_with_output().expect("wait bv-smt");
    assert!(out2.status.success());
    let stdout2 = String::from_utf8(out2.stdout).unwrap();
    assert_eq!(stdout2.lines().count(), 1);
    let resp2: LimbResponse = serde_json::from_str(stdout2.trim()).unwrap();
    assert!(matches!(resp2, LimbResponse::Unknown { .. }));
}
