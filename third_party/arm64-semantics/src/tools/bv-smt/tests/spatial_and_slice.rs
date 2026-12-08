// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Integration tests for `bv-smt --plan-spatial` and `bv-smt --solve-slice`.

use bv_smt::slice::{
    SliceExpr, SliceProof, SliceRequest, SliceResponse, solve_slice, verify_slice_proof,
};
use bv_smt::spatial::{LhsChunk, SpatialPlan, SpatialRequest, TargetChunk, plan_spatial};
use std::io::Write;
use std::process::{Command, Stdio};

fn var(id: u32, len: &str) -> SliceExpr {
    SliceExpr::Var { id, len: len.to_string() }
}

fn read_slice(base: SliceExpr, off: &str, len: &str) -> SliceExpr {
    SliceExpr::ReadSlice { base: Box::new(base), off: off.to_string(), len: len.to_string() }
}

fn write_slice(base: SliceExpr, off: &str, patch: SliceExpr) -> SliceExpr {
    SliceExpr::WriteSlice { base: Box::new(base), off: off.to_string(), patch: Box::new(patch) }
}

fn append(left: SliceExpr, right: SliceExpr) -> SliceExpr {
    SliceExpr::Append { left: Box::new(left), right: Box::new(right) }
}

fn assert_slice_proved(ctx: &str, lhs: SliceExpr, rhs: SliceExpr) {
    let req = SliceRequest {
        smt_context: ctx.to_string(),
        lhs: lhs.clone(),
        rhs: rhs.clone(),
        timeout_ms: 2000,
    };
    let resp = solve_slice(&req);
    match resp {
        SliceResponse::Proved { proof } => {
            verify_slice_proof(ctx, &lhs, &rhs, &proof)
                .unwrap_or_else(|e| panic!("proof failed self-verification: {e}\nproof={proof:?}"));
        }
        SliceResponse::Unknown { reason } => {
            panic!("expected Proved, got Unknown({reason})");
        }
    }
}

fn assert_slice_unknown(ctx: &str, lhs: SliceExpr, rhs: SliceExpr) {
    let req = SliceRequest {
        smt_context: ctx.to_string(),
        lhs,
        rhs,
        timeout_ms: 2000,
    };
    let resp = solve_slice(&req);
    assert!(
        matches!(resp, SliceResponse::Unknown { .. }),
        "expected Unknown, got {resp:?}"
    );
}

// ============================================================================
// Part A: Spatial Planner Tests
// ============================================================================

#[test]
fn spatial_reassociated_sp_sub_add() {
    let req = SpatialRequest {
        smt_context: "(declare-const sp (_ BitVec 64))".to_string(),
        lhs: vec![LhsChunk {
            slot: 0,
            base: "(bvsub sp (_ bv64 64))".to_string(),
            len: "64".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "(bvsub sp (_ bv48 64))".to_string(),
            len: "32".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    let resp = plan_spatial(&req);
    assert_eq!(
        resp.plans,
        vec![SpatialPlan {
            target_idx: 0,
            src_slots: vec![0],
            rel_offset_const: Some(16),
            exact_match: false,
            prefix_zero: false,
            suffix_zero: false,
        }]
    );
}

#[test]
fn spatial_shifted_index_symbolic_offset() {
    let req = SpatialRequest {
        smt_context: "(declare-const base (_ BitVec 64))\n\
                      (declare-const i (_ BitVec 64))\n\
                      (assert (bvult i (_ bv8 64)))"
            .to_string(),
        lhs: vec![LhsChunk {
            slot: 2,
            base: "base".to_string(),
            len: "64".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "(bvadd base (bvshl i (_ bv3 64)))".to_string(),
            len: "8".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    let resp = plan_spatial(&req);
    assert_eq!(
        resp.plans,
        vec![SpatialPlan {
            target_idx: 0,
            src_slots: vec![2],
            rel_offset_const: None,
            exact_match: false,
            prefix_zero: false,
            suffix_zero: false,
        }]
    );
}

#[test]
fn spatial_local_hyp_alias() {
    let req = SpatialRequest {
        smt_context: "(declare-const base (_ BitVec 64))\n\
                      (declare-const p (_ BitVec 64))\n\
                      (assert (= p (bvadd base (_ bv32 64))))"
            .to_string(),
        lhs: vec![LhsChunk {
            slot: 0,
            base: "base".to_string(),
            len: "64".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "p".to_string(),
            len: "32".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    let resp = plan_spatial(&req);
    assert_eq!(
        resp.plans,
        vec![SpatialPlan {
            target_idx: 0,
            src_slots: vec![0],
            rel_offset_const: Some(32),
            exact_match: false,
            prefix_zero: false,
            suffix_zero: true,
        }]
    );
}

#[test]
fn spatial_3chunk_coalescing_and_mid_carve() {
    // Three adjacent 16-byte chunks given out of order: slots 5 (off 32), 1 (off 0), 3 (off 16).
    // Target spans bytes [8, 40) across all three chunks.
    let req = SpatialRequest {
        smt_context: "(declare-const sp (_ BitVec 64))".to_string(),
        lhs: vec![
            LhsChunk {
                slot: 5,
                base: "(bvadd sp (_ bv32 64))".to_string(),
                len: "16".to_string(),
                kind: "ptsTo".to_string(),
                frac: "full".to_string(),
            },
            LhsChunk {
                slot: 1,
                base: "sp".to_string(),
                len: "16".to_string(),
                kind: "ptsTo".to_string(),
                frac: "full".to_string(),
            },
            LhsChunk {
                slot: 3,
                base: "(bvadd sp (_ bv16 64))".to_string(),
                len: "16".to_string(),
                kind: "ptsTo".to_string(),
                frac: "full".to_string(),
            },
        ],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "(bvadd sp (_ bv8 64))".to_string(),
            len: "32".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    let resp = plan_spatial(&req);
    assert_eq!(
        resp.plans,
        vec![SpatialPlan {
            target_idx: 0,
            src_slots: vec![1, 3, 5],
            rel_offset_const: Some(8),
            exact_match: false,
            prefix_zero: false,
            suffix_zero: false,
        }]
    );
}

#[test]
fn spatial_4chunk_coalescing_prunes_to_minimal_subrange() {
    // Four adjacent 16-byte chunks at [0,16), [16,32), [32,48), [48,64).
    // Target wants [20, 44) -> should prune chunks 0 and 3, returning only slots [1, 2] with offset 4!
    let req = SpatialRequest {
        smt_context: "(declare-const base (_ BitVec 64))".to_string(),
        lhs: vec![
            LhsChunk {
                slot: 0,
                base: "base".to_string(),
                len: "16".to_string(),
                kind: "ptsTo".to_string(),
                frac: "full".to_string(),
            },
            LhsChunk {
                slot: 1,
                base: "(bvadd base (_ bv16 64))".to_string(),
                len: "16".to_string(),
                kind: "ptsTo".to_string(),
                frac: "full".to_string(),
            },
            LhsChunk {
                slot: 2,
                base: "(bvadd base (_ bv32 64))".to_string(),
                len: "16".to_string(),
                kind: "ptsTo".to_string(),
                frac: "full".to_string(),
            },
            LhsChunk {
                slot: 3,
                base: "(bvadd base (_ bv48 64))".to_string(),
                len: "16".to_string(),
                kind: "ptsTo".to_string(),
                frac: "full".to_string(),
            },
        ],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "(bvadd base (_ bv20 64))".to_string(),
            len: "24".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    let resp = plan_spatial(&req);
    assert_eq!(
        resp.plans,
        vec![SpatialPlan {
            target_idx: 0,
            src_slots: vec![1, 2],
            rel_offset_const: Some(4),
            exact_match: false,
            prefix_zero: false,
            suffix_zero: false,
        }]
    );
}

#[test]
fn spatial_4chunk_full_coalesce_exact_match() {
    let req = SpatialRequest {
        smt_context: "(declare-const base (_ BitVec 64))".to_string(),
        lhs: vec![
            LhsChunk {
                slot: 10,
                base: "(bvadd base (_ bv48 64))".to_string(),
                len: "16".to_string(),
                kind: "ptsToUninit".to_string(),
                frac: "full".to_string(),
            },
            LhsChunk {
                slot: 7,
                base: "base".to_string(),
                len: "16".to_string(),
                kind: "ptsToUninit".to_string(),
                frac: "full".to_string(),
            },
            LhsChunk {
                slot: 9,
                base: "(bvadd base (_ bv32 64))".to_string(),
                len: "16".to_string(),
                kind: "ptsToUninit".to_string(),
                frac: "full".to_string(),
            },
            LhsChunk {
                slot: 8,
                base: "(bvadd base (_ bv16 64))".to_string(),
                len: "16".to_string(),
                kind: "ptsToUninit".to_string(),
                frac: "full".to_string(),
            },
        ],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "base".to_string(),
            len: "64".to_string(),
            kind: "ptsToUninit".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    let resp = plan_spatial(&req);
    assert_eq!(
        resp.plans,
        vec![SpatialPlan {
            target_idx: 0,
            src_slots: vec![7, 8, 9, 10],
            rel_offset_const: Some(0),
            exact_match: true,
            prefix_zero: true,
            suffix_zero: true,
        }]
    );
}

#[test]
fn spatial_symbolic_offset_and_length_containment() {
    let req = SpatialRequest {
        smt_context: "(declare-const buf (_ BitVec 64))\n\
                      (declare-const off Int)\n\
                      (declare-const k Int)\n\
                      (declare-const n Int)\n\
                      (assert (<= 0 off))\n\
                      (assert (<= 0 k))\n\
                      (assert (<= (+ off k) n))\n\
                      (assert (< n 4096))"
            .to_string(),
        lhs: vec![LhsChunk {
            slot: 0,
            base: "buf".to_string(),
            len: "n".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "(bvadd buf ((_ int2bv 64) off))".to_string(),
            len: "k".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    let resp = plan_spatial(&req);
    assert_eq!(
        resp.plans,
        vec![SpatialPlan {
            target_idx: 0,
            src_slots: vec![0],
            rel_offset_const: None,
            exact_match: false,
            prefix_zero: false,
            suffix_zero: false,
        }]
    );
}

#[test]
fn spatial_pts_to_satisfies_uninit_full() {
    let req = SpatialRequest {
        smt_context: "(declare-const sp (_ BitVec 64))".to_string(),
        lhs: vec![LhsChunk {
            slot: 0,
            base: "sp".to_string(),
            len: "32".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "(bvadd sp (_ bv8 64))".to_string(),
            len: "16".to_string(),
            kind: "ptsToUninit".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    let resp = plan_spatial(&req);
    assert_eq!(resp.plans.len(), 1);
    assert_eq!(resp.plans[0].src_slots, vec![0]);
    assert_eq!(resp.plans[0].rel_offset_const, Some(8));
}

#[test]
fn spatial_negative_out_of_bounds_and_mismatches() {
    // 1. Out of bounds on the right: offset 48 + len 32 > 64.
    let oob_right = SpatialRequest {
        smt_context: "(declare-const sp (_ BitVec 64))".to_string(),
        lhs: vec![LhsChunk {
            slot: 0,
            base: "sp".to_string(),
            len: "64".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "(bvadd sp (_ bv48 64))".to_string(),
            len: "32".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    assert!(plan_spatial(&oob_right).plans.is_empty());

    // 2. Out of bounds on the left: sp - 8 is not in [sp, sp + 64).
    let oob_left = SpatialRequest {
        smt_context: "(declare-const sp (_ BitVec 64))".to_string(),
        lhs: vec![LhsChunk {
            slot: 0,
            base: "sp".to_string(),
            len: "64".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "(bvsub sp (_ bv8 64))".to_string(),
            len: "16".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    assert!(plan_spatial(&oob_left).plans.is_empty());

    // 3. Uninit cannot satisfy initialized ptsTo.
    let uninit_to_init = SpatialRequest {
        smt_context: "(declare-const sp (_ BitVec 64))".to_string(),
        lhs: vec![LhsChunk {
            slot: 0,
            base: "sp".to_string(),
            len: "64".to_string(),
            kind: "ptsToUninit".to_string(),
            frac: "full".to_string(),
        }],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "sp".to_string(),
            len: "64".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    assert!(plan_spatial(&uninit_to_init).plans.is_empty());

    // 4. Fractional permission mismatch.
    let frac_mismatch = SpatialRequest {
        smt_context: "(declare-const sp (_ BitVec 64))".to_string(),
        lhs: vec![LhsChunk {
            slot: 0,
            base: "sp".to_string(),
            len: "64".to_string(),
            kind: "ptsTo".to_string(),
            frac: "half".to_string(),
        }],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "sp".to_string(),
            len: "64".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    assert!(plan_spatial(&frac_mismatch).plans.is_empty());

    // 5. Symbolic offset with insufficient bound.
    let bad_sym = SpatialRequest {
        smt_context: "(declare-const base (_ BitVec 64))\n\
                      (declare-const i (_ BitVec 64))\n\
                      (assert (bvult i (_ bv9 64)))"
            .to_string(),
        lhs: vec![LhsChunk {
            slot: 0,
            base: "base".to_string(),
            len: "64".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        targets: vec![TargetChunk {
            target_idx: 0,
            base: "(bvadd base (bvshl i (_ bv3 64)))".to_string(),
            len: "8".to_string(),
            kind: "ptsTo".to_string(),
            frac: "full".to_string(),
        }],
        timeout_ms: 1500,
    };
    assert!(plan_spatial(&bad_sym).plans.is_empty());
}

// ============================================================================
// Part B: Byte-Slice / Read-Over-Write Theory Tests
// ============================================================================

#[test]
fn slice_seven_nested_writes_cross_write_stitch() {
    let bs = var(0, "64");
    let p0 = var(1, "8");
    let p1 = var(2, "8");
    let p2 = var(3, "8");
    let p3 = var(4, "8");
    let p4 = var(5, "8");
    let p5 = var(6, "8");
    let p6 = var(7, "8");

    // 7 nested writes covering [0..56) in non-monotonic order.
    let state = write_slice(
        write_slice(
            write_slice(
                write_slice(
                    write_slice(
                        write_slice(
                            write_slice(bs, "0", p0.clone()),
                            "32",
                            p4,
                        ),
                        "8",
                        p1.clone(),
                    ),
                    "48",
                    p6,
                ),
                "16",
                p2.clone(),
            ),
            "40",
            p5,
        ),
        "24",
        p3,
    );

    // Read bytes [4, 20) straddling p0[4..8), p1[0..8), and p2[0..4).
    let lhs = read_slice(state, "4", "16");
    let rhs = append(
        read_slice(p0, "4", "4"),
        append(p1, read_slice(p2, "0", "4")),
    );
    assert_slice_proved("", lhs, rhs);
}

#[test]
fn slice_four_write_struct_disjointness() {
    let bs = var(0, "64");
    let w0 = write_slice(bs.clone(), "0", var(1, "8"));
    let w1 = write_slice(w0, "8", var(2, "8"));
    let w2 = write_slice(w1, "16", var(3, "8"));
    let w3 = write_slice(w2, "40", var(4, "16"));

    // Read untouched field at [24, 40).
    let lhs = read_slice(w3, "24", "16");
    let rhs = read_slice(bs, "24", "16");
    assert_slice_proved("", lhs, rhs);
}

#[test]
fn slice_symbolic_left_right_disjointness() {
    let ctx = "(declare-const n Int)\n\
               (declare-const wOff Int)\n\
               (declare-const rOff Int)\n\
               (declare-const rLen Int)\n\
               (assert (<= 0 wOff))\n\
               (assert (<= 0 rOff))\n\
               (assert (<= 0 rLen))\n\
               (assert (<= (+ wOff 8) n))\n\
               (assert (or (<= (+ rOff rLen) wOff) (<= (+ wOff 8) rOff)))";
    let bs = var(0, "n");
    let patch = var(1, "8");
    let lhs = read_slice(write_slice(bs.clone(), "wOff", patch), "rOff", "rLen");
    let rhs = read_slice(bs, "rOff", "rLen");
    assert_slice_proved(ctx, lhs, rhs);
}

#[test]
fn slice_adjacent_write_coalescing() {
    let bs = var(0, "64");
    let p0 = var(1, "8");
    let p1 = var(2, "8");
    let p2 = var(3, "8");

    // Forward 2-write coalescing.
    let lhs = write_slice(write_slice(bs.clone(), "8", p0.clone()), "16", p1.clone());
    let rhs = write_slice(bs.clone(), "8", append(p0.clone(), p1.clone()));
    assert_slice_proved("", lhs, rhs);

    // Reverse-ordered 3-write adjacent coalescing (uses WriteWriteComm + WriteWriteAdjacent).
    let rev = write_slice(
        write_slice(write_slice(bs.clone(), "24", p2.clone()), "8", p0.clone()),
        "16",
        p1.clone(),
    );
    let merged = write_slice(bs, "8", append(p0, append(p1, p2)));
    assert_slice_proved("", rev, merged);
}

#[test]
fn slice_write_of_read_idempotence() {
    let ctx = "(declare-const n Int)\n\
               (declare-const off Int)\n\
               (declare-const len Int)\n\
               (assert (<= 0 off))\n\
               (assert (<= 0 len))\n\
               (assert (<= (+ off len) n))";
    let bs = var(0, "n");
    let lhs = write_slice(bs.clone(), "off", read_slice(bs.clone(), "off", "len"));
    assert_slice_proved(ctx, lhs, bs);
}

#[test]
fn slice_disjoint_write_commutation() {
    // Concrete offsets in opposite orders.
    let bs = var(0, "64");
    let p1 = var(1, "8");
    let p2 = var(2, "16");
    let lhs = write_slice(write_slice(bs.clone(), "0", p1.clone()), "32", p2.clone());
    let rhs = write_slice(write_slice(bs.clone(), "32", p2.clone()), "0", p1.clone());
    assert_slice_proved("", lhs, rhs);

    // Symbolic disjoint offsets (only disjunction known!).
    let ctx = "(declare-const n Int)\n\
               (declare-const o1 Int)\n\
               (declare-const o2 Int)\n\
               (assert (<= 0 o1))\n\
               (assert (<= 0 o2))\n\
               (assert (<= (+ o1 8) n))\n\
               (assert (<= (+ o2 16) n))\n\
               (assert (or (<= (+ o1 8) o2) (<= (+ o2 16) o1)))";
    let sbs = var(0, "n");
    let slhs = write_slice(write_slice(sbs.clone(), "o1", p1.clone()), "o2", p2.clone());
    let srhs = write_slice(write_slice(sbs, "o2", p2), "o1", p1);
    assert_slice_proved(ctx, slhs, srhs);
}

#[test]
fn slice_read_read_and_take_drop_composition() {
    let bs = var(0, "64");
    // `readSlice (readSlice bs 8 32) 4 12 = (bs.drop 12).take 12`
    let lhs = read_slice(read_slice(bs.clone(), "8", "32"), "4", "12");
    let rhs = SliceExpr::Take {
        base: Box::new(SliceExpr::Drop { base: Box::new(bs), n: "12".to_string() }),
        n: "12".to_string(),
    };
    assert_slice_proved("", lhs, rhs);
}

#[test]
fn slice_le_bytes_word_of_bytes_16byte_split() {
    let bs = var(0, "64");
    let lo = SliceExpr::WordOfBytes { width: 64, base: Box::new(bs.clone()), off: "16".to_string() };
    let hi = SliceExpr::WordOfBytes { width: 64, base: Box::new(bs.clone()), off: "24".to_string() };
    let lhs = append(lo, hi);

    // Equals `readSlice bs 16 16`.
    assert_slice_proved("", lhs.clone(), read_slice(bs.clone(), "16", "16"));

    // Also equals `leBytes128 (word128OfBytesLE bs 16)`.
    let full128 = SliceExpr::WordOfBytes { width: 128, base: Box::new(bs), off: "16".to_string() };
    assert_slice_proved("", lhs, full128);

    // Whole 16-byte buffer split into two 8-byte little-endian words (exercises Symm(ReadFull) + ReadSplit).
    let buf16 = var(9, "16");
    let split16 = append(
        SliceExpr::WordOfBytes { width: 64, base: Box::new(buf16.clone()), off: "0".to_string() },
        SliceExpr::WordOfBytes { width: 64, base: Box::new(buf16.clone()), off: "8".to_string() },
    );
    assert_slice_proved("", buf16.clone(), split16.clone());
    assert_slice_proved("", split16, buf16);
}

#[test]
fn slice_write_overwrite_same_and_append_read() {
    let bs = var(0, "64");
    let p1 = var(1, "8");
    let p2 = var(2, "8");
    let lhs = write_slice(write_slice(bs.clone(), "16", p1), "16", p2.clone());
    let rhs = write_slice(bs, "16", p2);
    assert_slice_proved("", lhs, rhs);

    // Spanning read over append `a ++ b`.
    let a = var(3, "16");
    let b = var(4, "16");
    let span_lhs = read_slice(append(a.clone(), b.clone()), "10", "12");
    let span_rhs = append(read_slice(a, "10", "6"), read_slice(b, "0", "6"));
    assert_slice_proved("", span_lhs, span_rhs);
}

#[test]
fn slice_cong_non_forward_with_distinct_syntax_offsets() {
    let ctx = "(declare-const off Int)\n\
               (declare-const len Int)\n\
               (assert (<= 0 off))\n\
               (assert (<= 0 len))\n\
               (assert (<= (+ off len) 64))\n\
               (assert (<= (+ off 4) 64))";

    // 1. ReadSlice congruence with non-forward base proof (`EqBase`) and distinct-syntax
    //    offset/length (`(+ off 0)` vs `off`, `len` vs `(+ len 0)`).
    let read_lhs = read_slice(var(0, "64"), "(+ off 0)", "len");
    let read_rhs = read_slice(var(0, "(+ 64 0)"), "off", "(+ len 0)");
    let read_resp = solve_slice(&SliceRequest {
        smt_context: ctx.to_string(),
        lhs: read_lhs.clone(),
        rhs: read_rhs.clone(),
        timeout_ms: 2000,
    });
    match read_resp {
        SliceResponse::Proved { proof } => {
            assert!(
                matches!(
                    &proof,
                    SliceProof::Trans { p1, p2 }
                        if matches!(p1.as_ref(), SliceProof::CongRead { .. })
                            && matches!(p2.as_ref(), SliceProof::EqBv)
                ),
                "expected Trans(CongRead, EqBv), got {proof:?}"
            );
            verify_slice_proof(ctx, &read_lhs, &read_rhs, &proof)
                .unwrap_or_else(|e| panic!("ReadSlice proof failed verification: {e}\nproof={proof:?}"));
        }
        SliceResponse::Unknown { reason } => panic!("expected Proved, got Unknown({reason})"),
    }

    // 2. WriteSlice congruence with non-forward base & patch proofs (`EqBase`) and
    //    distinct-syntax offset (`(+ off 0)` vs `off`).
    let write_lhs = write_slice(
        var(0, "64"),
        "(+ off 0)",
        SliceExpr::RepeatZero { len: "4".to_string() },
    );
    let write_rhs = write_slice(
        var(0, "(+ 64 0)"),
        "off",
        SliceExpr::LitBytes { bytes: vec![0, 0, 0, 0] },
    );
    let write_resp = solve_slice(&SliceRequest {
        smt_context: ctx.to_string(),
        lhs: write_lhs.clone(),
        rhs: write_rhs.clone(),
        timeout_ms: 2000,
    });
    match write_resp {
        SliceResponse::Proved { proof } => {
            assert!(
                matches!(
                    &proof,
                    SliceProof::Trans { p1, p2 }
                        if matches!(p1.as_ref(), SliceProof::CongWrite { .. })
                            && matches!(p2.as_ref(), SliceProof::EqBv)
                ),
                "expected Trans(CongWrite, EqBv), got {proof:?}"
            );
            verify_slice_proof(ctx, &write_lhs, &write_rhs, &proof)
                .unwrap_or_else(|e| panic!("WriteSlice proof failed verification: {e}\nproof={proof:?}"));
        }
        SliceResponse::Unknown { reason } => panic!("expected Proved, got Unknown({reason})"),
    }

    // 3. Whitespace-padded offsets/lengths emit plain `CongRead`/`CongWrite` without `EqBv`.
    assert_slice_proved(
        ctx,
        read_slice(var(0, "64"), " off ", " len "),
        read_slice(var(0, "(+ 64 0)"), "off", "len"),
    );
    assert_slice_proved(
        ctx,
        write_slice(var(0, "64"), " off ", SliceExpr::RepeatZero { len: "4".to_string() }),
        write_slice(var(0, "(+ 64 0)"), "off", SliceExpr::LitBytes { bytes: vec![0, 0, 0, 0] }),
    );
}

#[test]
fn slice_negative_false_equalities_return_unknown() {
    let bs = var(0, "64");
    let p1 = var(1, "8");

    // 1. Reading overwritten slice does NOT equal original slice.
    assert_slice_unknown(
        "",
        read_slice(write_slice(bs.clone(), "0", p1.clone()), "0", "8"),
        read_slice(bs.clone(), "0", "8"),
    );

    // 2. Symbolic offsets without disjointness assumption cannot skip write.
    let ctx = "(declare-const o1 Int)\n\
               (declare-const o2 Int)\n\
               (assert (<= 0 o1))\n\
               (assert (<= 0 o2))\n\
               (assert (<= (+ o1 8) 64))\n\
               (assert (<= (+ o2 8) 64))";
    assert_slice_unknown(
        ctx,
        read_slice(write_slice(bs.clone(), "o1", p1.clone()), "o2", "8"),
        read_slice(bs.clone(), "o2", "8"),
    );

    // 3. Out-of-bounds write cannot fire ReadWriteSame.
    assert_slice_unknown(
        "",
        read_slice(write_slice(bs, "60", p1.clone()), "60", "8"),
        p1,
    );
}

// ============================================================================
// CLI Round-Trip Tests (`--plan-spatial` and `--solve-slice`)
// ============================================================================

#[test]
fn cli_plan_spatial_and_solve_slice_roundtrip() {
    let bin = env!("CARGO_BIN_EXE_bv-smt");

    // --plan-spatial
    let spatial_json = r#"{
        "smt_context": "(declare-const sp (_ BitVec 64))",
        "lhs": [{"slot": 0, "base": "sp", "len": "64", "kind": "ptsTo", "frac": "full"}],
        "targets": [{"target_idx": 0, "base": "(bvadd sp (_ bv16 64))", "len": "32", "kind": "ptsTo", "frac": "full"}],
        "timeout_ms": 1500
    }"#;
    let mut child = Command::new(bin)
        .arg("--plan-spatial")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn bv-smt --plan-spatial");
    child.stdin.as_mut().unwrap().write_all(spatial_json.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let parsed: bv_smt::spatial::SpatialResponse =
        serde_json::from_slice(&out.stdout).expect("parse SpatialResponse");
    assert_eq!(parsed.plans.len(), 1);
    assert_eq!(parsed.plans[0].rel_offset_const, Some(16));

    // --solve-slice
    let slice_json = r#"{
        "smt_context": "",
        "lhs": {
            "op": "ReadSlice",
            "base": {
                "op": "WriteSlice",
                "base": {"op": "Var", "id": 0, "len": "64"},
                "off": "0",
                "patch": {"op": "Var", "id": 1, "len": "8"}
            },
            "off": "16",
            "len": "8"
        },
        "rhs": {
            "op": "ReadSlice",
            "base": {"op": "Var", "id": 0, "len": "64"},
            "off": "16",
            "len": "8"
        },
        "timeout_ms": 2000
    }"#;
    let mut child = Command::new(bin)
        .arg("--solve-slice")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn bv-smt --solve-slice");
    child.stdin.as_mut().unwrap().write_all(slice_json.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let parsed: SliceResponse = serde_json::from_slice(&out.stdout).expect("parse SliceResponse");
    assert!(matches!(parsed, SliceResponse::Proved { .. }));
}
