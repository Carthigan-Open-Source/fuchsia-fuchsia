/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.IR.WP
import ProofLib.BV.MemEval
import ProofLib.Sep.Tactics
import ProofLib.Sep.Focus

/-!
# `IRProofLib` Spatial Focus & Memory-Op Combinators (`VDec.IR.Focus`)

- **Layer / Role**: Untrusted proof combinators (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - `wpOps_load64_at`, `wpOps_load64_dq_at`, `wpOps_load32_u32_at`, `wpOps_load16_u32_at`,
    `wpOps_load8_u32_at`, `wpOps_loadPair32_as64_at`, `wpOps_loadPair64_at`, `wpOps_loadQ_at`,
    `wpOps_loadQ_u128_at`, `wpOps_loadPairQ_at`, `wpOps_loadPairQ_pair`, `wpOps_loadPairQ_32_at`,
    `wpOps_store64_at`, `wpOps_store64_uninit_at`, `wpOps_store32_at`, `wpOps_store32_uninit_at`,
    `wpOps_store16_at`, `wpOps_store16_uninit_at`, `wpOps_store8_at`, `wpOps_store8_uninit_at`,
    `wpOps_storeQ_at`, `wpOps_storeQ_u128_at`, `wpOps_storeQ_uninit_at`,
    `wpOps_storePairQ_at`, `wpOps_storePairQ_pair`, `wpOps_storePairQ_uninit_at`,
    `wpOps_storePair64_at`, `wpOps_storePair64_uninit_at`, `wpOps_storePair64_uninit8_at`,
    `wpOps_storePair64_uninit_init_at`, `wpOps_storePair64_init_uninit_at` (and `_pair`
    variants): address-rewrite-friendly `wpOps` combinators that keep the surrounding frame
    untouched.
  - `wpOps_load8_u32_byte_dq`, `wpOps_load16_u32_slice`, `wpOps_store16_slice`: byte and
    little-endian 16-bit halfword slice combinators over `ptsTo base dq bs`.
  - `wpOps_load64_focus`: one-step focus/unfocus combinator around an abstract container
    ownership predicate.
  - `ptsToUninit_16_split`, `allocaSlotsUninit`, `ptsToUninit_split_slots`,
    `ptsToUninit_split_slots_ent`, `ptsToUninit_reclaim_slots`, `ptsToUninit_join_pair`,
    `ptsTo_to_uninit_len`, `ptsToU{8,16,32,64,128}_to_uninit`, `wpOps_alloca_{split,reclaim}`,
    `IRReaches.alloca_{split,reclaim}`: multi-slot escaped-alloca split, forget, and reclaim
    combinators.
-/

public section

set_option autoImplicit false

namespace VDec.IR

open Arm64 Carbon

/-- Split `ptsToUninit addr 16` into two contiguous 8-byte uninitialized halves. -/
theorem ptsToUninit_16_split (addr : BitVec 64) :
    ptsToUninit addr 16 = (ptsToUninit addr 8 ∗ ptsToUninit (addr + 8#64) 8) := by
  have h := ptsToUninit_split_three (base := addr) (totalLen := 16) (off := 0) (width := 8)
    (by omega) (by omega)
  simp only [Nat.zero_add, BitVec.add_zero] at h
  rw [h, ptsToUninit_zero]
  sep_perm

/-- 64-bit load with explicit address equality `haddr`. -/
theorem wpOps_load64_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr : BitVec 64} {dq : Dfrac} {v : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU64 addr dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.i64 v :: env) (ptsToU64 addr dq v ∗ R) k) :
    wpOps callees allocaBase (.load .X64 false true addrIdx :: rest) env P k := by
  refine wpOps_load64 (dq := dq) (v := v) (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr]; exact hnext

/-- 64-bit load keeping the original precondition `P` intact via a bi-entailment. -/
theorem wpOps_load64_focus {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr : BitVec 64} {dq : Dfrac} {v : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hsplit : P ⊢ ptsToU64 addr dq v ∗ R)
    (hmerge : ptsToU64 addr dq v ∗ R ⊢ P)
    (hnext : wpOps callees allocaBase rest (.i64 v :: env) P k) :
    wpOps callees allocaBase (.load .X64 false true addrIdx :: rest) env P k :=
  wpOps_load64_at haddr hsplit (.conseq hmerge hnext)

/-- 128-bit pair load (`ldp x, y, [addr]`) with explicit address equality `haddr`. -/
theorem wpOps_loadPair64_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr : BitVec 64} {dq : Dfrac} {v1 v2 : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU64 addr dq v1 ∗ ptsToU64 (addr + 8#64) dq v2 ∗ R)
    (hnext : wpOps callees allocaBase rest (.i64 v2 :: .i64 v1 :: env)
      (ptsToU64 addr dq v1 ∗ ptsToU64 (addr + 8#64) dq v2 ∗ R) k) :
    wpOps callees allocaBase (.loadPair64 addrIdx :: rest) env P k := by
  refine wpOps_loadPair64_u64 (dq := dq) (v1 := v1) (v2 := v2) (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr]; exact hnext

/-- 64-bit store over an initialized `ptsToU64` with explicit address equality `haddr`. -/
theorem wpOps_store64_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr oldV newV : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hval : (envGet env valIdx).as64 = newV)
    (hent : P ⊢ ptsToU64 addr .full oldV ∗ R)
    (hnext : wpOps callees allocaBase rest env (ptsToU64 addr .full newV ∗ R) k) :
    wpOps callees allocaBase (.store .X64 addrIdx valIdx :: rest) env P k := by
  refine wpOps_store64 (oldV := oldV) (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr, hval]; exact hnext

/-- 64-bit store (`str x, [addr]`) over `ptsToUninit addr 8` with explicit address and value equalities. -/
theorem wpOps_store64_uninit_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr newV : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hval : (envGet env valIdx).as64 = newV)
    (hent : P ⊢ ptsToUninit addr 8 ∗ R)
    (hnext : wpOps callees allocaBase rest env (ptsToU64 addr .full newV ∗ R) k) :
    wpOps callees allocaBase (.store .X64 addrIdx valIdx :: rest) env P k := by
  refine wpOps_store64_uninit (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr, hval]; exact hnext

/-- 128-bit pair store (`stp x, y, [addr]`) over two initialized `ptsToU64` cells with explicit
    address and value equalities. -/
theorem wpOps_storePair64_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx v1Idx v2Idx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr old1 old2 new1 new2 : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hv1 : (envGet env v1Idx).as64 = new1)
    (hv2 : (envGet env v2Idx).as64 = new2)
    (hent : P ⊢ ptsToU64 addr .full old1 ∗ ptsToU64 (addr + 8#64) .full old2 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 addr .full new1 ∗ ptsToU64 (addr + 8#64) .full new2 ∗ R) k) :
    wpOps callees allocaBase (.storePair64 addrIdx v1Idx v2Idx :: rest) env P k := by
  refine wpOps_storePair64_u64 (old1 := old1) (old2 := old2) (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr, hv1, hv2]; exact hnext

/-- 128-bit pair store (`stp x, y, [addr]`) over `ptsToUninit addr 16` with explicit address and
    value equalities. -/
theorem wpOps_storePair64_uninit_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx v1Idx v2Idx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr new1 new2 : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hv1 : (envGet env v1Idx).as64 = new1)
    (hv2 : (envGet env v2Idx).as64 = new2)
    (hent : P ⊢ ptsToUninit addr 16 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 addr .full new1 ∗ ptsToU64 (addr + 8#64) .full new2 ∗ R) k) :
    wpOps callees allocaBase (.storePair64 addrIdx v1Idx v2Idx :: rest) env P k := by
  refine wpOps_storePair64_uninit (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr, hv1, hv2]; exact hnext

/-- 128-bit pair store (`stp x, y, [addr]`) over two adjacent `ptsToUninit _ 8` halves with
    explicit address and value equalities. -/
theorem wpOps_storePair64_uninit8_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx v1Idx v2Idx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr new1 new2 : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hv1 : (envGet env v1Idx).as64 = new1)
    (hv2 : (envGet env v2Idx).as64 = new2)
    (hent : P ⊢ ptsToUninit addr 8 ∗ ptsToUninit (addr + 8#64) 8 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 addr .full new1 ∗ ptsToU64 (addr + 8#64) .full new2 ∗ R) k) :
    wpOps callees allocaBase (.storePair64 addrIdx v1Idx v2Idx :: rest) env P k := by
  refine wpOps_storePair64_uninit8 (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr, hv1, hv2]; exact hnext

/-- 128-bit pair store (`stp x, y, [addr1]`) over two adjacent `ptsToUninit _ 8` halves
    preserving `addr2 = addr1 + 8#64`. -/
theorem wpOps_storePair64_uninit8_pair {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx v1Idx v2Idx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr1 addr2 new1 new2 : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr1 : (envGet env addrIdx).as64 = addr1)
    (haddr2 : addr1 + 8#64 = addr2)
    (hv1 : (envGet env v1Idx).as64 = new1)
    (hv2 : (envGet env v2Idx).as64 = new2)
    (hent : P ⊢ ptsToUninit addr1 8 ∗ ptsToUninit addr2 8 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 addr1 .full new1 ∗ ptsToU64 addr2 .full new2 ∗ R) k) :
    wpOps callees allocaBase (.storePair64 addrIdx v1Idx v2Idx :: rest) env P k := by
  subst haddr2
  exact wpOps_storePair64_uninit8_at haddr1 hv1 hv2 hent hnext

/-- 128-bit pair store (`stp x, y, [addr]`) over `ptsToUninit addr 8` followed by an initialized
    `ptsToU64 (addr + 8#64) .full old2`, with explicit address and value equalities. -/
theorem wpOps_storePair64_uninit_init_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx v1Idx v2Idx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr old2 new1 new2 : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hv1 : (envGet env v1Idx).as64 = new1)
    (hv2 : (envGet env v2Idx).as64 = new2)
    (hent : P ⊢ ptsToUninit addr 8 ∗ ptsToU64 (addr + 8#64) .full old2 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 addr .full new1 ∗ ptsToU64 (addr + 8#64) .full new2 ∗ R) k) :
    wpOps callees allocaBase (.storePair64 addrIdx v1Idx v2Idx :: rest) env P k := by
  refine wpOps_step ⟨R, ?_, ?_⟩
  · rw [haddr]
    refine Entails.trans hent ?_
    have h2 : ptsToU64 (addr + 8#64) .full old2 ⊢ |==> ptsToUninit (addr + 8#64) 8 := by
      simpa [ptsToU64, leBytes64] using ptsTo_uninit_of_full (addr + 8#64) (leBytes64 old2)
    have h12 : (ptsToUninit addr 8 ∗ ptsToU64 (addr + 8#64) .full old2) ⊢
        |==> ptsToUninit addr 16 := by
      refine Entails.trans (sepConj_mono (bupd_intro _) h2) (Entails.trans (bupd_sepConj _ _) (bupd_mono ?_))
      exact Entails.of_eq (ptsToUninit_16_split addr).symm
    refine Entails.trans (Entails.of_eq (sepConj_assoc _ _ _).symm) ?_
    exact Entails.trans (sepConj_mono_left R h12) (bupd_frame_r _ _)
  · rw [haddr, hv1, hv2]; exact hnext

/-- 128-bit pair store (`stp x, y, [addr1]`) over `ptsToUninit addr1 8` followed by
    `ptsToU64 addr2 .full old2`, preserving `addr2 = addr1 + 8#64`. -/
theorem wpOps_storePair64_uninit_init_pair {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx v1Idx v2Idx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr1 addr2 old2 new1 new2 : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr1 : (envGet env addrIdx).as64 = addr1)
    (haddr2 : addr1 + 8#64 = addr2)
    (hv1 : (envGet env v1Idx).as64 = new1)
    (hv2 : (envGet env v2Idx).as64 = new2)
    (hent : P ⊢ ptsToUninit addr1 8 ∗ ptsToU64 addr2 .full old2 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 addr1 .full new1 ∗ ptsToU64 addr2 .full new2 ∗ R) k) :
    wpOps callees allocaBase (.storePair64 addrIdx v1Idx v2Idx :: rest) env P k := by
  subst haddr2
  exact wpOps_storePair64_uninit_init_at haddr1 hv1 hv2 hent hnext

/-- 128-bit pair store (`stp x, y, [addr]`) over an initialized `ptsToU64 addr .full old1`
    followed by `ptsToUninit (addr + 8#64) 8`, with explicit address and value equalities. -/
theorem wpOps_storePair64_init_uninit_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx v1Idx v2Idx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr old1 new1 new2 : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hv1 : (envGet env v1Idx).as64 = new1)
    (hv2 : (envGet env v2Idx).as64 = new2)
    (hent : P ⊢ ptsToU64 addr .full old1 ∗ ptsToUninit (addr + 8#64) 8 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 addr .full new1 ∗ ptsToU64 (addr + 8#64) .full new2 ∗ R) k) :
    wpOps callees allocaBase (.storePair64 addrIdx v1Idx v2Idx :: rest) env P k := by
  refine wpOps_step ⟨R, ?_, ?_⟩
  · rw [haddr]
    refine Entails.trans hent ?_
    have h1 : ptsToU64 addr .full old1 ⊢ |==> ptsToUninit addr 8 := by
      simpa [ptsToU64, leBytes64] using ptsTo_uninit_of_full addr (leBytes64 old1)
    have h12 : (ptsToU64 addr .full old1 ∗ ptsToUninit (addr + 8#64) 8) ⊢
        |==> ptsToUninit addr 16 := by
      refine Entails.trans (sepConj_mono h1 (bupd_intro _)) (Entails.trans (bupd_sepConj _ _) (bupd_mono ?_))
      exact Entails.of_eq (ptsToUninit_16_split addr).symm
    refine Entails.trans (Entails.of_eq (sepConj_assoc _ _ _).symm) ?_
    exact Entails.trans (sepConj_mono_left R h12) (bupd_frame_r _ _)
  · rw [haddr, hv1, hv2]; exact hnext

/-- 128-bit pair store (`stp x, y, [addr1]`) over `ptsToU64 addr1 .full old1` followed by
    `ptsToUninit addr2 8`, preserving `addr2 = addr1 + 8#64`. -/
theorem wpOps_storePair64_init_uninit_pair {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx v1Idx v2Idx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {addr1 addr2 old1 new1 new2 : BitVec 64}
    {k : List Val → SepProp → Prop}
    (haddr1 : (envGet env addrIdx).as64 = addr1)
    (haddr2 : addr1 + 8#64 = addr2)
    (hv1 : (envGet env v1Idx).as64 = new1)
    (hv2 : (envGet env v2Idx).as64 = new2)
    (hent : P ⊢ ptsToU64 addr1 .full old1 ∗ ptsToUninit addr2 8 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 addr1 .full new1 ∗ ptsToU64 addr2 .full new2 ∗ R) k) :
    wpOps callees allocaBase (.storePair64 addrIdx v1Idx v2Idx :: rest) env P k := by
  subst haddr2
  exact wpOps_storePair64_init_uninit_at haddr1 hv1 hv2 hent hnext

/-! ## Multi-Width Single-Cell Loads & Stores (`64`, `32`, `16`, `8`-bit) -/

/-- 64-bit load with explicit fractional permission `dq` and address equality `haddr`. -/
theorem wpOps_load64_dq_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {v : BitVec 64} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU64 addr dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.i64 v :: env) (ptsToU64 addr dq v ∗ R) k) :
    wpOps callees allocaBase (.load .X64 false true addrIdx :: rest) env P k := by
  refine wpOps_load64 (dq := dq) (v := v) (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr]; exact hnext

/-- 32-bit unsigned load (`ldr w, [addr]`) with arbitrary `dq` and explicit address equality `haddr`. -/
theorem wpOps_load32_u32_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {v : BitVec 32} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU32 addr dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.i32 v :: env) (ptsToU32 addr dq v ∗ R) k) :
    wpOps callees allocaBase (.load .W32 false false addrIdx :: rest) env P k := by
  refine wpOps_load32_u32 (dq := dq) (v := v) (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr]; exact hnext

/-- 32-bit store (`str w, [addr]`) over an initialized `ptsToU32` with explicit address and value equalities. -/
theorem wpOps_store32_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {oldV newV : BitVec 32} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hval : (envGet env valIdx).as32 = newV)
    (hent : P ⊢ ptsToU32 addr .full oldV ∗ R)
    (hnext : wpOps callees allocaBase rest env (ptsToU32 addr .full newV ∗ R) k) :
    wpOps callees allocaBase (.store .W32 addrIdx valIdx :: rest) env P k := by
  refine wpOps_store32 (oldV := oldV) (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr, hval]; exact hnext

/-- 16-bit unsigned load (`ldrh w, [addr]`) with arbitrary `dq` and explicit address equality `haddr`. -/
theorem wpOps_load16_u32_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {v : BitVec 16} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU16 addr dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.i32 (v.zeroExtend 32) :: env) (ptsToU16 addr dq v ∗ R) k) :
    wpOps callees allocaBase (.load .H16 false false addrIdx :: rest) env P k := by
  refine wpOps_step ⟨dq, leBytes16 v, R, by simp [leBytes16], by rw [haddr]; exact hent, ?_⟩
  have hdec : decodeLoadVal .H16 false false (leBytes16 v) = .i32 (v.zeroExtend 32) := by
    simp [decodeLoadVal]
  rw [hdec, haddr]
  exact hnext

/-- 16-bit store (`strh w, [addr]`) over an initialized `ptsToU16` with explicit address and value equalities. -/
theorem wpOps_store16_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {oldV newV : BitVec 16} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hval : (envGet env valIdx).as32.truncate 16 = newV)
    (hent : P ⊢ ptsToU16 addr .full oldV ∗ R)
    (hnext : wpOps callees allocaBase rest env (ptsToU16 addr .full newV ∗ R) k) :
    wpOps callees allocaBase (.store .H16 addrIdx valIdx :: rest) env P k := by
  refine wpOps_step ⟨R, Or.inr ⟨leBytes16 oldV, by simp [leBytes16], by rw [haddr]; exact hent⟩, ?_⟩
  simpa [encodeStoreVal, ptsToU16, haddr, hval] using hnext

/-- 16-bit store (`strh w, [addr]`) over `ptsToUninit addr 2` with explicit address and value equalities. -/
theorem wpOps_store16_uninit_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {newV : BitVec 16} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hval : (envGet env valIdx).as32.truncate 16 = newV)
    (hent : P ⊢ ptsToUninit addr 2 ∗ R)
    (hnext : wpOps callees allocaBase rest env (ptsToU16 addr .full newV ∗ R) k) :
    wpOps callees allocaBase (.store .H16 addrIdx valIdx :: rest) env P k := by
  refine wpOps_step ⟨R, Or.inl (by rw [haddr]; exact hent), ?_⟩
  simpa [encodeStoreVal, ptsToU16, haddr, hval] using hnext

/-- 8-bit unsigned load (`ldrb w, [addr]`) with arbitrary `dq` and explicit address equality `haddr`. -/
theorem wpOps_load8_u32_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {v : BitVec 8} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU8 addr dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.i32 (v.zeroExtend 32) :: env) (ptsToU8 addr dq v ∗ R) k) :
    wpOps callees allocaBase (.load .B8 false false addrIdx :: rest) env P k := by
  refine wpOps_load8_u32 (dq := dq) (b := v) (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr]; exact hnext

/-- 8-bit store (`strb w, [addr]`) over an initialized `ptsToU8` with explicit address and value equalities. -/
theorem wpOps_store8_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {oldV newV : BitVec 8} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hval : (envGet env valIdx).as32.truncate 8 = newV)
    (hent : P ⊢ ptsToU8 addr .full oldV ∗ R)
    (hnext : wpOps callees allocaBase rest env (ptsToU8 addr .full newV ∗ R) k) :
    wpOps callees allocaBase (.store .B8 addrIdx valIdx :: rest) env P k := by
  refine wpOps_store8 (oldB := oldV) (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr, hval]; exact hnext

/-- 8-bit store (`strb w, [addr]`) over `ptsToUninit addr 1` with explicit address and value equalities. -/
theorem wpOps_store8_uninit_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {newV : BitVec 8} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hval : (envGet env valIdx).as32.truncate 8 = newV)
    (hent : P ⊢ ptsToUninit addr 1 ∗ R)
    (hnext : wpOps callees allocaBase rest env (ptsToU8 addr .full newV ∗ R) k) :
    wpOps callees allocaBase (.store .B8 addrIdx valIdx :: rest) env P k := by
  refine wpOps_step ⟨R, Or.inl (by rw [haddr]; exact hent), ?_⟩
  simpa [encodeStoreVal, ptsToU8, haddr, hval] using hnext

/-- 32-bit signed load to 64-bit (`ldrsw x, [addr]`) with arbitrary `dq` and explicit address equality. -/
theorem wpOps_load32_s64_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {v : BitVec 32} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU32 addr dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.i64 (v.signExtend 64) :: env) (ptsToU32 addr dq v ∗ R) k) :
    wpOps callees allocaBase (.load .W32 true true addrIdx :: rest) env P k := by
  refine wpOps_step ⟨dq, leBytes32 v, R, by simp [leBytes32], by rw [haddr]; exact hent, ?_⟩
  have hdec : decodeLoadVal .W32 true true (leBytes32 v) = .i64 (v.signExtend 64) := by
    simp [decodeLoadVal]
  rw [hdec, haddr]
  exact hnext

/-- 16-bit signed load to 64-bit (`ldrsh x, [addr]`) with arbitrary `dq` and explicit address equality. -/
theorem wpOps_load16_s64_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {v : BitVec 16} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU16 addr dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.i64 (v.signExtend 64) :: env) (ptsToU16 addr dq v ∗ R) k) :
    wpOps callees allocaBase (.load .H16 true true addrIdx :: rest) env P k := by
  refine wpOps_step ⟨dq, leBytes16 v, R, by simp [leBytes16], by rw [haddr]; exact hent, ?_⟩
  have hdec : decodeLoadVal .H16 true true (leBytes16 v) = .i64 (v.signExtend 64) := by
    simp [decodeLoadVal]
  rw [hdec, haddr]
  exact hnext

/-- 16-bit signed load to 32-bit (`ldrsh w, [addr]`) with arbitrary `dq` and explicit address equality. -/
theorem wpOps_load16_s32_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {v : BitVec 16} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU16 addr dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.i32 (v.signExtend 32) :: env) (ptsToU16 addr dq v ∗ R) k) :
    wpOps callees allocaBase (.load .H16 true false addrIdx :: rest) env P k := by
  refine wpOps_step ⟨dq, leBytes16 v, R, by simp [leBytes16], by rw [haddr]; exact hent, ?_⟩
  have hdec : decodeLoadVal .H16 true false (leBytes16 v) = .i32 (v.signExtend 32) := by
    simp [decodeLoadVal]
  rw [hdec, haddr]
  exact hnext

/-- 8-bit signed load to 64-bit (`ldrsb x, [addr]`) with arbitrary `dq` and explicit address equality. -/
theorem wpOps_load8_s64_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {v : BitVec 8} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU8 addr dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.i64 (v.signExtend 64) :: env) (ptsToU8 addr dq v ∗ R) k) :
    wpOps callees allocaBase (.load .B8 true true addrIdx :: rest) env P k := by
  refine wpOps_step ⟨dq, [v], R, rfl, by rw [haddr]; exact hent, ?_⟩
  rw [haddr]
  exact hnext

/-- 8-bit signed load to 32-bit (`ldrsb w, [addr]`) with arbitrary `dq` and explicit address equality. -/
theorem wpOps_load8_s32_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {v : BitVec 8} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU8 addr dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.i32 (v.signExtend 32) :: env) (ptsToU8 addr dq v ∗ R) k) :
    wpOps callees allocaBase (.load .B8 true false addrIdx :: rest) env P k := by
  refine wpOps_step ⟨dq, [v], R, rfl, by rw [haddr]; exact hent, ?_⟩
  rw [haddr]
  exact hnext

/-! ## Contiguous 32-Bit Pair Load (`ldp w1, w2` lowered as `.load .X64 false true`) -/

@[simp] theorem packPair32_lo (v1 v2 : BitVec 32) :
    (v1.zeroExtend 64 ||| (v2.zeroExtend 64 <<< 32)).truncate 32 = v1 := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp [hi]

@[simp] theorem packPair32_hi (v1 v2 : BitVec 32) :
    ((v1.zeroExtend 64 ||| (v2.zeroExtend 64 <<< 32)) >>> 32).truncate 32 = v2 := by
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp [hi, show 32 + i < 64 by omega, show ¬(32 + i < 32) by omega, show i < 64 by omega]

theorem leBytes64_eq_leBytes32_append (v : BitVec 64) :
    leBytes64 v = leBytes32 (v.truncate 32) ++ leBytes32 ((v >>> 32).truncate 32) := by
  simp only [leBytes64, leBytes32, List.cons_append, List.nil_append, List.cons.injEq, and_true]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · apply BitVec.eq_of_getLsbD_eq; intro i hi; simp [hi, show i < 32 by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi; simp [hi, show 8 + i < 32 by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi; simp [hi, show 16 + i < 32 by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi; simp [hi, show 24 + i < 32 by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi; simp [hi, show i < 32 by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi; simp [hi, show 8 + i < 32 by omega, show 32 + (8 + i) = 40 + i by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi; simp [hi, show 16 + i < 32 by omega, show 32 + (16 + i) = 48 + i by omega]
  · apply BitVec.eq_of_getLsbD_eq; intro i hi; simp [hi, show 24 + i < 32 by omega, show 32 + (24 + i) = 56 + i by omega]

theorem leBytes64_packPair32 (v1 v2 : BitVec 32) :
    leBytes64 (v1.zeroExtend 64 ||| (v2.zeroExtend 64 <<< 32)) =
      leBytes32 v1 ++ leBytes32 v2 := by
  rw [leBytes64_eq_leBytes32_append, packPair32_lo, packPair32_hi]

theorem word64OfBytesLE_leBytes32_append (v1 v2 : BitVec 32) :
    Arm64.word64OfBytesLE (leBytes32 v1 ++ leBytes32 v2) 0 =
      v1.zeroExtend 64 ||| (v2.zeroExtend 64 <<< 32) := by
  have h1 : Arm64.word32OfBytesLE (leBytes32 v1 ++ leBytes32 v2) 0 = v1 := by
    have h := Carbon.Pure.word32OfBytesLE_leBytes32 v1
    simpa [Arm64.word32OfBytesLE, leBytes32] using h
  have h2 : Arm64.word32OfBytesLE (leBytes32 v1 ++ leBytes32 v2) 4 = v2 := by
    have h := Carbon.Pure.word32OfBytesLE_leBytes32 v2
    simpa [Arm64.word32OfBytesLE, leBytes32] using h
  rw [Arm64.word64OfBytesLE, Nat.zero_add, h1, h2]
  apply BitVec.eq_of_getLsbD_eq; intro i hi
  simp only [BitVec.getLsbD_append, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft,
    hi, decide_true, Bool.true_and]
  by_cases h32 : i < 32
  · simp [h32, show i < 64 by omega]
  · have hv1 : v1.getLsbD i = false :=
      Nat.testBit_lt_two_pow (Nat.lt_of_lt_of_le v1.isLt (Nat.pow_le_pow_right (by omega) (by omega)))
    simp [h32, show i - 32 < 64 by omega, hv1]

/-- 32-bit store (`str w, [addr]`) over `ptsToUninit addr 4` with explicit address/value equalities. -/
theorem wpOps_store32_uninit_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {newV : BitVec 32} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hval : (envGet env valIdx).as32 = newV)
    (hent : P ⊢ ptsToUninit addr 4 ∗ R)
    (hnext : wpOps callees allocaBase rest env (ptsToU32 addr .full newV ∗ R) k) :
    wpOps callees allocaBase (.store .W32 addrIdx valIdx :: rest) env P k := by
  refine wpOps_store32_uninit (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr, hval]; exact hnext

/-- 128-bit Q-register load (`ldr q, [addr]`) with explicit address equality. -/
theorem wpOps_loadQ_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hlen : bs.length = 16)
    (hent : P ⊢ ptsTo addr dq bs ∗ R)
    (hnext : wpOps callees allocaBase rest (.v128 (Arm64.word128OfBytesLE bs 0) :: env)
      (ptsTo addr dq bs ∗ R) k) :
    wpOps callees allocaBase (.loadQ addrIdx :: rest) env P k := by
  refine wpOps_loadQ (dq := dq) (bs := bs) (R := R) hlen (by rw [haddr]; exact hent) ?_
  rw [haddr]; exact hnext

/-- 128-bit Q-register store (`str q, [addr]`) over `ptsToUninit addr 16` with explicit address/value equalities. -/
theorem wpOps_storeQ_uninit_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {newV : BitVec 128} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hval : (envGet env valIdx).as128 = newV)
    (hent : P ⊢ ptsToUninit addr 16 ∗ R)
    (hnext : wpOps callees allocaBase rest env (ptsTo addr .full (leBytes128 newV) ∗ R) k) :
    wpOps callees allocaBase (.storeQ addrIdx valIdx :: rest) env P k := by
  refine wpOps_storeQ_uninit (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr, hval]; exact hnext

/-- 256-bit pair Q-register store (`stp q1, q2, [addr]`) over `ptsToUninit addr 32` with explicit address/value equalities. -/
theorem wpOps_storePairQ_uninit_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx v1Idx v2Idx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {new1 new2 : BitVec 128} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hv1 : (envGet env v1Idx).as128 = new1)
    (hv2 : (envGet env v2Idx).as128 = new2)
    (hent : P ⊢ ptsToUninit addr 32 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsTo addr .full (leBytes128 new1) ∗ ptsTo (addr + 16#64) .full (leBytes128 new2) ∗ R) k) :
    wpOps callees allocaBase (.storePairQ addrIdx v1Idx v2Idx :: rest) env P k := by
  refine wpOps_storePairQ_uninit (R := R) (by rw [haddr]; exact hent) ?_
  rw [haddr, hv1, hv2]; exact hnext

/-- 128-bit Q-register load (`ldr q, [addr]`) over a typed `ptsToU128` cell with explicit address
    equality. -/
theorem wpOps_loadQ_u128_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {v : BitVec 128} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU128 addr dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.v128 v :: env) (ptsToU128 addr dq v ∗ R) k) :
    wpOps callees allocaBase (.loadQ addrIdx :: rest) env P k := by
  refine wpOps_loadQ_at (dq := dq) (bs := leBytes128 v) (R := R) haddr (by simp [leBytes128])
    hent ?_
  simpa [ptsToU128, Carbon.word128OfBytesLE_leBytes128] using hnext

/-- 128-bit Q-register store (`str q, [addr]`) over an initialized 16-byte `ptsTo` cell with
    explicit address and value equalities. -/
theorem wpOps_storeQ_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {oldBs : List (BitVec 8)} {newV : BitVec 128}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hval : (envGet env valIdx).as128 = newV)
    (hlen : oldBs.length = 16)
    (hent : P ⊢ ptsTo addr .full oldBs ∗ R)
    (hnext : wpOps callees allocaBase rest env (ptsTo addr .full (leBytes128 newV) ∗ R) k) :
    wpOps callees allocaBase (.storeQ addrIdx valIdx :: rest) env P k := by
  refine wpOps_step ⟨R, Or.inr ⟨oldBs, hlen, by rw [haddr]; exact hent⟩, ?_⟩
  rw [haddr, hval]; exact hnext

/-- 128-bit Q-register store (`str q, [addr]`) over a typed `ptsToU128` cell with explicit address
    and value equalities. -/
theorem wpOps_storeQ_u128_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {oldV newV : BitVec 128} {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hval : (envGet env valIdx).as128 = newV)
    (hent : P ⊢ ptsToU128 addr .full oldV ∗ R)
    (hnext : wpOps callees allocaBase rest env (ptsToU128 addr .full newV ∗ R) k) :
    wpOps callees allocaBase (.storeQ addrIdx valIdx :: rest) env P k :=
  wpOps_storeQ_at haddr hval (by simp [leBytes128]) hent hnext

/-- 256-bit pair Q-register load (`ldp q1, q2, [addr]`) over two adjacent 16-byte `ptsTo` cells
    with explicit address equality `haddr`. -/
theorem wpOps_loadPairQ_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {bs1 bs2 : List (BitVec 8)}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hlen1 : bs1.length = 16)
    (hlen2 : bs2.length = 16)
    (hent : P ⊢ ptsTo addr dq bs1 ∗ ptsTo (addr + 16#64) dq bs2 ∗ R)
    (hnext : wpOps callees allocaBase rest
      (.v128 (Arm64.word128OfBytesLE bs2 0) :: .v128 (Arm64.word128OfBytesLE bs1 0) :: env)
      (ptsTo addr dq bs1 ∗ ptsTo (addr + 16#64) dq bs2 ∗ R) k) :
    wpOps callees allocaBase (.loadPairQ addrIdx :: rest) env P k := by
  refine wpOps_step ⟨dq, bs1, bs2, R, hlen1, hlen2, by rw [haddr]; exact hent, ?_⟩
  rw [haddr]; exact hnext

/-- 256-bit pair Q-register load (`ldp q1, q2, [addr1]`) over two adjacent 16-byte `ptsTo` cells
    preserving `addr2 = addr1 + 16#64`. -/
theorem wpOps_loadPairQ_pair {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr1 addr2 : BitVec 64} {dq : Dfrac} {bs1 bs2 : List (BitVec 8)}
    {k : List Val → SepProp → Prop}
    (haddr1 : (envGet env addrIdx).as64 = addr1)
    (haddr2 : addr1 + 16#64 = addr2)
    (hlen1 : bs1.length = 16)
    (hlen2 : bs2.length = 16)
    (hent : P ⊢ ptsTo addr1 dq bs1 ∗ ptsTo addr2 dq bs2 ∗ R)
    (hnext : wpOps callees allocaBase rest
      (.v128 (Arm64.word128OfBytesLE bs2 0) :: .v128 (Arm64.word128OfBytesLE bs1 0) :: env)
      (ptsTo addr1 dq bs1 ∗ ptsTo addr2 dq bs2 ∗ R) k) :
    wpOps callees allocaBase (.loadPairQ addrIdx :: rest) env P k := by
  subst haddr2
  exact wpOps_loadPairQ_at haddr1 hlen1 hlen2 hent hnext

/-- 256-bit pair Q-register load (`ldp q1, q2, [addr]`) over a single 32-byte `ptsTo addr dq bs`
    cell, splitting into `bs.take 16` and `bs.drop 16` for the load and restoring `ptsTo addr dq bs`
    immediately. -/
theorem wpOps_loadPairQ_32_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hlen : bs.length = 32)
    (hent : P ⊢ ptsTo addr dq bs ∗ R)
    (hnext : wpOps callees allocaBase rest
      (.v128 (Arm64.word128OfBytesLE (bs.drop 16) 0) ::
        .v128 (Arm64.word128OfBytesLE (bs.take 16) 0) :: env)
      (ptsTo addr dq bs ∗ R) k) :
    wpOps callees allocaBase (.loadPairQ addrIdx :: rest) env P k := by
  have h1 : (bs.take 16).length = 16 := by simp [hlen]
  have h2 : (bs.drop 16).length = 16 := by simp [hlen]
  have hsplit : ptsTo addr dq bs =
      (ptsTo addr dq (bs.take 16) ∗ ptsTo (addr + 16#64) dq (bs.drop 16)) := by
    have happ := ptsTo_append (addr := addr) (dq := dq) (bs1 := bs.take 16) (bs2 := bs.drop 16)
      (by omega)
    simpa [List.take_append_drop, h1] using happ
  refine wpOps_loadPairQ_at (dq := dq) (R := R) haddr h1 h2 ?_ ?_
  · refine Entails.trans hent ?_
    rw [hsplit]
    exact Entails.of_eq (sepConj_assoc _ _ _)
  · refine wpOps.conseq ?_ hnext
    rw [hsplit]
    exact Entails.of_eq (sepConj_assoc _ _ _).symm

/-- 256-bit pair Q-register store (`stp q1, q2, [addr]`) over two adjacent initialized 16-byte
    `ptsTo` cells with explicit address and value equalities. -/
theorem wpOps_storePairQ_at {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx v1Idx v2Idx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {oldBs1 oldBs2 : List (BitVec 8)} {new1 new2 : BitVec 128}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hv1 : (envGet env v1Idx).as128 = new1)
    (hv2 : (envGet env v2Idx).as128 = new2)
    (hlen1 : oldBs1.length = 16)
    (hlen2 : oldBs2.length = 16)
    (hent : P ⊢ ptsTo addr .full oldBs1 ∗ ptsTo (addr + 16#64) .full oldBs2 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsTo addr .full (leBytes128 new1) ∗ ptsTo (addr + 16#64) .full (leBytes128 new2) ∗ R) k) :
    wpOps callees allocaBase (.storePairQ addrIdx v1Idx v2Idx :: rest) env P k := by
  refine wpOps_step ⟨R, ?_, ?_⟩
  · rw [haddr]
    refine Entails.trans hent ?_
    have h1 : ptsTo addr .full oldBs1 ⊢ |==> ptsToUninit addr 16 := by
      simpa [hlen1] using ptsTo_uninit_of_full addr oldBs1
    have h2 : ptsTo (addr + 16#64) .full oldBs2 ⊢ |==> ptsToUninit (addr + 16#64) 16 := by
      simpa [hlen2] using ptsTo_uninit_of_full (addr + 16#64) oldBs2
    have h12 : (ptsTo addr .full oldBs1 ∗ ptsTo (addr + 16#64) .full oldBs2) ⊢
        |==> ptsToUninit addr 32 := by
      refine Entails.trans (sepConj_mono h1 h2) (Entails.trans (bupd_sepConj _ _) (bupd_mono ?_))
      exact Entails.of_eq (ptsToUninit_add (addr := addr) (m := 16) (n := 16) (by decide)).symm
    refine Entails.trans (Entails.of_eq (sepConj_assoc _ _ _).symm) ?_
    exact Entails.trans (sepConj_mono_left R h12) (bupd_frame_r _ _)
  · rw [haddr, hv1, hv2]; exact hnext

/-- 256-bit pair Q-register store (`stp q1, q2, [addr1]`) over two adjacent initialized 16-byte
    `ptsTo` cells preserving `addr2 = addr1 + 16#64`. -/
theorem wpOps_storePairQ_pair {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx v1Idx v2Idx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr1 addr2 : BitVec 64} {oldBs1 oldBs2 : List (BitVec 8)} {new1 new2 : BitVec 128}
    {k : List Val → SepProp → Prop}
    (haddr1 : (envGet env addrIdx).as64 = addr1)
    (haddr2 : addr1 + 16#64 = addr2)
    (hv1 : (envGet env v1Idx).as128 = new1)
    (hv2 : (envGet env v2Idx).as128 = new2)
    (hlen1 : oldBs1.length = 16)
    (hlen2 : oldBs2.length = 16)
    (hent : P ⊢ ptsTo addr1 .full oldBs1 ∗ ptsTo addr2 .full oldBs2 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsTo addr1 .full (leBytes128 new1) ∗ ptsTo addr2 .full (leBytes128 new2) ∗ R) k) :
    wpOps callees allocaBase (.storePairQ addrIdx v1Idx v2Idx :: rest) env P k := by
  subst haddr2
  exact wpOps_storePairQ_at haddr1 hv1 hv2 hlen1 hlen2 hent hnext

/-- Contiguous 32-bit pair load (`ldp w1, w2, [addr]` lowered to `.load .X64 false true`),
    combining `ptsToU32 addr dq v1 ∗ ptsToU32 (addr + 4#64) dq v2` for the load and splitting
    them back immediately so the residual heap stays factored into two `ptsToU32` atoms. -/
theorem wpOps_loadPair32_as64_at {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {addr : BitVec 64} {dq : Dfrac} {v1 v2 : BitVec 32}
    {k : List Val → SepProp → Prop}
    (haddr : (envGet env addrIdx).as64 = addr)
    (hent : P ⊢ ptsToU32 addr dq v1 ∗ ptsToU32 (addr + 4#64) dq v2 ∗ R)
    (hnext : wpOps callees allocaBase rest
      (.i64 (v1.zeroExtend 64 ||| (v2.zeroExtend 64 <<< 32)) :: env)
      (ptsToU32 addr dq v1 ∗ ptsToU32 (addr + 4#64) dq v2 ∗ R) k) :
    wpOps callees allocaBase (.load .X64 false true addrIdx :: rest) env P k := by
  have hjoin : ptsTo addr dq (leBytes32 v1 ++ leBytes32 v2) =
      (ptsToU32 addr dq v1 ∗ ptsToU32 (addr + 4#64) dq v2) := by
    have hlen : (leBytes32 v1).length = 4 := by simp [leBytes32]
    simpa [ptsToU32, hlen] using ptsTo_append (addr := addr) (dq := dq)
      (bs1 := leBytes32 v1) (bs2 := leBytes32 v2) (by simp [leBytes32])
  refine wpOps_step ⟨dq, leBytes32 v1 ++ leBytes32 v2, R, by simp [leBytes32], ?_, ?_⟩
  · rw [haddr, hjoin]
    exact Entails.trans hent (Entails.of_eq (sepConj_assoc _ _ _).symm)
  · have hdec : decodeLoadVal .X64 false true (leBytes32 v1 ++ leBytes32 v2) =
        .i64 (v1.zeroExtend 64 ||| (v2.zeroExtend 64 <<< 32)) := by
      simp [decodeLoadVal, word64OfBytesLE_leBytes32_append]
    rw [hdec, haddr, hjoin]
    exact .conseq (Entails.of_eq (sepConj_assoc _ _ _)) hnext

/-! ## Byte & 16-Bit Halfword Slice Combinators -/

/-- Arbitrary-`dq` unsigned byte load from a byte slice `ptsTo base dq fullBs`. -/
theorem wpOps_load8_u32_byte_dq {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)} {off : Nat}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base dq fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hoff : off < fullBs.length)
    (hnext : wpOps callees allocaBase rest
      (.i32 ((fullBs[off]'hoff).zeroExtend 32) :: env) (ptsTo base dq fullBs ∗ R) k) :
    wpOps callees allocaBase (.load .B8 false false addrIdx :: rest) env P k :=
  wpOps_load8_u32_byte hent haddr hoff hnext

/-- Arbitrary-`dq` signed 8-bit byte load to 64-bit from a byte slice `ptsTo base dq fullBs`. -/
theorem wpOps_load8_s64_byte_dq {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)} {off : Nat}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base dq fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hoff : off < fullBs.length)
    (hnext : wpOps callees allocaBase rest
      (.i64 ((fullBs[off]'hoff).signExtend 64) :: env) (ptsTo base dq fullBs ∗ R) k) :
    wpOps callees allocaBase (.load .B8 true true addrIdx :: rest) env P k :=
  wpOps_load8_s64_byte hent haddr hoff hnext

theorem word16OfBytesLE_readSlice (bs : List (BitVec 8)) (off : Nat) :
    Arm64.word16OfBytesLE (Carbon.Pure.readSlice bs off 2) 0 = Arm64.word16OfBytesLE bs off := by
  unfold Arm64.word16OfBytesLE
  simp only [Nat.zero_add, List.getD_eq_getElem?_getD, Carbon.Pure.readSlice]
  rw [List.getElem?_take_of_lt (by omega), List.getElem?_take_of_lt (by omega),
    List.getElem?_drop, List.getElem?_drop]
  simp only [Nat.add_zero]

theorem writeSlice_two_eq_set {bs : List (BitVec 8)} {off : Nat} {b0 b1 : BitVec 8}
    (h : off + 2 ≤ bs.length) :
    Carbon.Pure.writeSlice bs off [b0, b1] = (bs.set off b0).set (off + 1) b1 := by
  unfold Carbon.Pure.writeSlice
  apply List.ext_getElem
  · simp; omega
  · intro i h1 h2
    simp only [List.length_set] at h2
    rw [List.getElem_set]
    by_cases h1eq : off + 1 = i
    · subst h1eq
      simp only [↓reduceIte]
      rw [List.getElem_append_left (by simp; omega), List.getElem_append_right (by simp; omega)]
      simp [Nat.min_eq_left (by omega : off ≤ bs.length)]
    · simp only [h1eq, ↓reduceIte]
      rw [List.getElem_set]
      by_cases h0eq : off = i
      · subst h0eq
        simp only [↓reduceIte]
        rw [List.getElem_append_left (by simp; omega), List.getElem_append_right (by simp; omega)]
        simp [Nat.min_eq_left (by omega : off ≤ bs.length)]
      · simp only [h0eq, ↓reduceIte]
        by_cases hlt : i < off
        · rw [List.getElem_append_left (by simp; omega), List.getElem_append_left (by simp; omega)]
          simp
        · rw [List.getElem_append_right (by simp; omega)]
          simp only [List.length_append, List.length_take, List.length_cons, List.length_nil,
            Nat.min_eq_left (by omega : off ≤ bs.length), List.getElem_drop]
          congr 1; omega

/-- Unsigned 16-bit halfword load at `base + 2 * idx` from a byte slice `ptsTo base dq fullBs`. -/
theorem wpOps_load16_u32_slice {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)} {idx : Nat}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base dq fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 (2 * idx))
    (hbnd : 2 * idx + 2 ≤ fullBs.length)
    (hnext : wpOps callees allocaBase rest
      (.i32 ((Arm64.word16OfBytesLE fullBs (2 * idx)).zeroExtend 32) :: env)
      (ptsTo base dq fullBs ∗ R) k) :
    wpOps callees allocaBase (.load .H16 false false addrIdx :: rest) env P k := by
  have hlen : (Carbon.Pure.readSlice fullBs (2 * idx) 2).length = 2 := by
    simp [Carbon.Pure.readSlice]; omega
  refine wpOps_step ⟨dq, Carbon.Pure.readSlice fullBs (2 * idx) 2,
    PtsToFocusedRest base dq fullBs (2 * idx) 2 ∗ R, hlen, ?_, ?_⟩
  · exact Entails.trans hent (Entails.trans
      (sepConj_mono_left R (Entails.of_eq (ptsTo_focus_eq haddr hbnd)))
      (Entails.of_eq (sepConj_assoc _ _ _)))
  · have hdec : decodeLoadVal .H16 false false (Carbon.Pure.readSlice fullBs (2 * idx) 2) =
        .i32 ((Arm64.word16OfBytesLE fullBs (2 * idx)).zeroExtend 32) := by
      simp [decodeLoadVal, word16OfBytesLE_readSlice]
    rw [hdec]
    refine .conseq ?_ hnext
    rw [← sepConj_assoc]
    exact sepConj_mono_left R (ptsTo_unfocus_ro haddr rfl)

/-- 16-bit halfword store at `base + 2 * idx` into a byte slice `ptsTo base .full fullBs`,
    updating byte offsets `2 * idx` and `2 * idx + 1` in little-endian order. -/
theorem wpOps_store16_slice {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {fullBs : List (BitVec 8)} {idx : Nat}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base .full fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 (2 * idx))
    (hbnd : 2 * idx + 2 ≤ fullBs.length)
    (hnext : wpOps callees allocaBase rest env
      (ptsTo base .full
        ((fullBs.set (2 * idx) (((envGet env valIdx).as32.truncate 16).extractLsb' 0 8)).set
          (2 * idx + 1) (((envGet env valIdx).as32.truncate 16).extractLsb' 8 8)) ∗ R) k) :
    wpOps callees allocaBase (.store .H16 addrIdx valIdx :: rest) env P k := by
  have hlen : (Carbon.Pure.readSlice fullBs (2 * idx) 2).length = 2 := by
    simp [Carbon.Pure.readSlice]; omega
  refine wpOps_step ⟨PtsToFocusedRest base .full fullBs (2 * idx) 2 ∗ R,
    Or.inr ⟨Carbon.Pure.readSlice fullBs (2 * idx) 2, hlen, ?_⟩, ?_⟩
  · exact Entails.trans hent (Entails.trans
      (sepConj_mono_left R (Entails.of_eq (ptsTo_focus_eq haddr hbnd)))
      (Entails.of_eq (sepConj_assoc _ _ _)))
  · refine .conseq ?_ hnext
    rw [← sepConj_assoc]
    have hwrite : Carbon.Pure.writeSlice fullBs (2 * idx)
        (encodeStoreVal .H16 (envGet env valIdx)) =
        (fullBs.set (2 * idx) (((envGet env valIdx).as32.truncate 16).extractLsb' 0 8)).set
          (2 * idx + 1) (((envGet env valIdx).as32.truncate 16).extractLsb' 8 8) :=
      writeSlice_two_eq_set hbnd
    exact sepConj_mono_left R (ptsTo_unfocus_write haddr (by simp [encodeStoreVal, leBytes16]) hwrite)

/-! ## Word, Doubleword, & Pair-64 Slice Combinators (`ptsTo base dq fullBs`) -/

/-- 32-bit unsigned load (`ldr w, [base + off]`) focused out of a contiguous byte slice
    `ptsTo base dq fullBs` via `readSlice fullBs off 4 = leBytes32 v`. -/
theorem wpOps_load32_u32_slice {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)} {off : Nat} {v : BitVec 32}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base dq fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hbnd : off + 4 ≤ fullBs.length)
    (hslice : Carbon.Pure.readSlice fullBs off 4 = Arm64.leBytes32 v)
    (hnext : wpOps callees allocaBase rest (.i32 v :: env) (ptsTo base dq fullBs ∗ R) k) :
    wpOps callees allocaBase (.load .W32 false false addrIdx :: rest) env P k := by
  have hfeq := ptsTo_focus_eq_simplified (base := base) (dq := dq) (off := off) (len := 4)
    (haddr := rfl) hbnd hslice
  refine wpOps.conseq hent ?_
  refine wpOps_load32_u32_at (addr := base + BitVec.ofNat 64 off) (dq := dq) (v := v)
    (R := PtsToFocusedRest base dq fullBs off 4 ∗ R) haddr ?_ ?_
  · rw [hfeq]; exact Entails.of_eq (sepConj_assoc _ _ _)
  · refine wpOps.conseq ?_ hnext
    rw [hfeq]; exact Entails.of_eq (sepConj_assoc _ _ _).symm

/-- 64-bit load (`ldr x, [base + off]`) focused out of a contiguous byte slice
    `ptsTo base dq fullBs` via `readSlice fullBs off 8 = leBytes64 v`. -/
theorem wpOps_load64_slice {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)} {off : Nat} {v : BitVec 64}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base dq fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hbnd : off + 8 ≤ fullBs.length)
    (hslice : Carbon.Pure.readSlice fullBs off 8 = Arm64.leBytes64 v)
    (hnext : wpOps callees allocaBase rest (.i64 v :: env) (ptsTo base dq fullBs ∗ R) k) :
    wpOps callees allocaBase (.load .X64 false true addrIdx :: rest) env P k := by
  have hfeq := ptsTo_focus_eq_simplified (base := base) (dq := dq) (off := off) (len := 8)
    (haddr := rfl) hbnd hslice
  refine wpOps.conseq hent ?_
  refine wpOps_load64_dq_at (addr := base + BitVec.ofNat 64 off) (dq := dq) (v := v)
    (R := PtsToFocusedRest base dq fullBs off 8 ∗ R) haddr ?_ ?_
  · rw [hfeq]; exact Entails.of_eq (sepConj_assoc _ _ _)
  · refine wpOps.conseq ?_ hnext
    rw [hfeq]; exact Entails.of_eq (sepConj_assoc _ _ _).symm

/-- 128-bit pair load (`ldp x1, x2, [base + off]`) focused out of a contiguous byte slice
    `ptsTo base dq fullBs` via `readSlice fullBs off 16 = leBytes64 v1 ++ leBytes64 v2`. -/
theorem wpOps_loadPair64_slice {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)} {off : Nat} {v1 v2 : BitVec 64}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base dq fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hbnd : off + 16 ≤ fullBs.length)
    (hslice : Carbon.Pure.readSlice fullBs off 16 = Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2)
    (hnext : wpOps callees allocaBase rest (.i64 v2 :: .i64 v1 :: env) (ptsTo base dq fullBs ∗ R) k) :
    wpOps callees allocaBase (.loadPair64 addrIdx :: rest) env P k := by
  have hfeq := ptsTo_focus_eq_simplified (base := base) (dq := dq) (off := off) (len := 16)
    (haddr := rfl) hbnd hslice
  have happ : ptsTo (base + BitVec.ofNat 64 off) dq (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2) =
      (ptsToU64 (base + BitVec.ofNat 64 off) dq v1 ∗
        ptsToU64 ((base + BitVec.ofNat 64 off) + 8#64) dq v2) := by
    have h := ptsTo_append (addr := base + BitVec.ofNat 64 off) (dq := dq)
      (bs1 := Arm64.leBytes64 v1) (bs2 := Arm64.leBytes64 v2) (by simp)
    simpa [ptsToU64] using h
  refine wpOps.conseq hent ?_
  refine wpOps_loadPair64_u64 (dq := dq) (v1 := v1) (v2 := v2)
    (R := PtsToFocusedRest base dq fullBs off 16 ∗ R) ?_ ?_
  · rw [haddr, hfeq, happ]; sep_perm
  · refine wpOps.conseq ?_ hnext
    rw [haddr, hfeq, happ]; sep_perm

/-- 32-bit store (`str w, [base + off]`) into a contiguous byte slice `ptsTo base .full fullBs`. -/
theorem wpOps_store32_slice {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {fullBs outBs : List (BitVec 8)} {off : Nat} {oldV newV : BitVec 32}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base .full fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hval : (envGet env valIdx).as32 = newV)
    (hbnd : off + 4 ≤ fullBs.length)
    (hslice : Carbon.Pure.readSlice fullBs off 4 = Arm64.leBytes32 oldV)
    (hout : Carbon.Pure.writeSlice fullBs off (Arm64.leBytes32 newV) = outBs)
    (hnext : wpOps callees allocaBase rest env (ptsTo base .full outBs ∗ R) k) :
    wpOps callees allocaBase (.store .W32 addrIdx valIdx :: rest) env P k := by
  have hfeq := ptsTo_focus_eq_simplified (base := base) (dq := .full) (off := off) (len := 4)
    (haddr := rfl) hbnd hslice
  have hunf := ptsTo_unfocus_write (base := base) (addr := base + BitVec.ofNat 64 off) (dq := .full)
    (fullBs := fullBs) (patch := Arm64.leBytes32 newV) (outBs := outBs) (off := off) (len := 4)
    rfl (by simp) hout
  refine wpOps.conseq hent ?_
  refine wpOps_store32_at (addr := base + BitVec.ofNat 64 off) (oldV := oldV) (newV := newV)
    (R := PtsToFocusedRest base .full fullBs off 4 ∗ R) haddr hval ?_ ?_
  · rw [hfeq]; exact Entails.of_eq (sepConj_assoc _ _ _)
  · refine wpOps.conseq ?_ hnext
    exact (Entails.of_eq (sepConj_assoc _ _ _).symm).trans (sepConj_mono hunf Entails.rfl)

/-- 64-bit store (`str x, [base + off]`) into a contiguous byte slice `ptsTo base .full fullBs`. -/
theorem wpOps_store64_slice {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {fullBs outBs : List (BitVec 8)} {off : Nat} {oldV newV : BitVec 64}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base .full fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hval : (envGet env valIdx).as64 = newV)
    (hbnd : off + 8 ≤ fullBs.length)
    (hslice : Carbon.Pure.readSlice fullBs off 8 = Arm64.leBytes64 oldV)
    (hout : Carbon.Pure.writeSlice fullBs off (Arm64.leBytes64 newV) = outBs)
    (hnext : wpOps callees allocaBase rest env (ptsTo base .full outBs ∗ R) k) :
    wpOps callees allocaBase (.store .X64 addrIdx valIdx :: rest) env P k := by
  have hfeq := ptsTo_focus_eq_simplified (base := base) (dq := .full) (off := off) (len := 8)
    (haddr := rfl) hbnd hslice
  have hunf := ptsTo_unfocus_write (base := base) (addr := base + BitVec.ofNat 64 off) (dq := .full)
    (fullBs := fullBs) (patch := Arm64.leBytes64 newV) (outBs := outBs) (off := off) (len := 8)
    rfl (by simp) hout
  refine wpOps.conseq hent ?_
  refine wpOps_store64 (oldV := oldV) (R := PtsToFocusedRest base .full fullBs off 8 ∗ R) ?_ ?_
  · rw [haddr, hfeq]; exact Entails.of_eq (sepConj_assoc _ _ _)
  · refine wpOps.conseq ?_ hnext
    rw [haddr, hval]
    exact (Entails.of_eq (sepConj_assoc _ _ _).symm).trans (sepConj_mono hunf Entails.rfl)

/-! ## Multi-Slot Escaped-Alloca Split, Forget, & Reclaim Helpers -/

/-- Auxiliary sequential uninitialized-slot list starting at `base + BitVec.ofNat 64 off`. -/
@[expose] def allocaSlotsUninitAux (base : BitVec 64) (off : Nat) : List Nat → SepProp
  | [] => emp
  | [sz] => ptsToUninit (base + BitVec.ofNat 64 off) sz
  | sz :: s2 :: rest =>
      ptsToUninit (base + BitVec.ofNat 64 off) sz ∗
        allocaSlotsUninitAux base (off + sz) (s2 :: rest)

/-- Split `base` into contiguous uninitialized slots `ptsToUninit base sz0 ∗
    ptsToUninit (base + sz0) sz1 ∗ ...` without a redundant `+ 0#64` or trailing `emp`. -/
@[expose] def allocaSlotsUninit (base : BitVec 64) : List Nat → SepProp
  | [] => emp
  | [sz] => ptsToUninit base sz
  | sz :: s2 :: rest =>
      ptsToUninit base sz ∗ allocaSlotsUninitAux base sz (s2 :: rest)

theorem allocaSlotsUninitAux_cons (base : BitVec 64) (off sz : Nat) (rest : List Nat) :
    allocaSlotsUninitAux base off (sz :: rest) =
      (ptsToUninit (base + BitVec.ofNat 64 off) sz ∗ allocaSlotsUninitAux base (off + sz) rest) := by
  cases rest with
  | nil => simp [allocaSlotsUninitAux, sepConj_emp]
  | cons _ _ => rfl

theorem allocaSlotsUninit_eq_aux (base : BitVec 64) (sizes : List Nat) :
    allocaSlotsUninit base sizes = allocaSlotsUninitAux base 0 sizes := by
  cases sizes with
  | nil => rfl
  | cons sz rest =>
      cases rest with
      | nil => simp [allocaSlotsUninit, allocaSlotsUninitAux]
      | cons _ _ => simp [allocaSlotsUninit, allocaSlotsUninitAux]

theorem ptsToUninit_split_slotsAux (base : BitVec 64) (off : Nat) (sizes : List Nat)
    (hbound : sizes.sum ≤ 2 ^ 64) :
    ptsToUninit (base + BitVec.ofNat 64 off) sizes.sum =
      allocaSlotsUninitAux base off sizes := by
  induction sizes generalizing off with
  | nil => simp [allocaSlotsUninitAux, ptsToUninit_zero]
  | cons sz rest ih =>
      simp only [List.sum_cons] at hbound ⊢
      rw [allocaSlotsUninitAux_cons, ptsToUninit_add hbound]
      have haddr : base + BitVec.ofNat 64 off + BitVec.ofNat 64 sz =
          base + BitVec.ofNat 64 (off + sz) := by
        rw [BitVec.add_assoc, ← BitVec.ofNat_add]
      rw [haddr, ih (off + sz) (by omega)]

/-- Split `ptsToUninit base total` into contiguous uninitialized slots `allocaSlotsUninit base sizes`
    when `total = sizes.sum` and `total ≤ 2 ^ 64`. -/
theorem ptsToUninit_split_slots (base : BitVec 64) (total : Nat) (sizes : List Nat)
    (htotal : total = sizes.sum) (hbound : total ≤ 2 ^ 64) :
    ptsToUninit base total = allocaSlotsUninit base sizes := by
  subst htotal
  rw [allocaSlotsUninit_eq_aux]
  simpa using ptsToUninit_split_slotsAux base 0 sizes hbound

/-- Split `ptsToUninit base total` into `allocaSlotsUninit base sizes` as a separation-logic
    entailment without requiring an external `total ≤ 2 ^ 64` proof (extracted via
    `ptsToUninit_length_le`). -/
theorem ptsToUninit_split_slots_ent (base : BitVec 64) (total : Nat) (sizes : List Nat)
    (htotal : total = sizes.sum) :
    ptsToUninit base total ⊢ allocaSlotsUninit base sizes := by
  have hdup : ptsToUninit base total ⊢ ⌜total ≤ 2 ^ 64⌝ ∗ ptsToUninit base total :=
    (sepAnd_intro (ptsToUninit_length_le base total) (Entails.refl _)).trans
      (Entails.of_eq (pers_and_eq_sepConj _ _))
  refine Entails.trans hdup (pure_sepConj_elim_left fun hbound => ?_)
  exact Entails.of_eq (ptsToUninit_split_slots base total sizes htotal hbound)

/-- Recombine contiguous uninitialized slots `allocaSlotsUninit base sizes` back into
    `ptsToUninit base total` when `total = sizes.sum` and `total ≤ 2 ^ 64`. -/
theorem ptsToUninit_reclaim_slots (base : BitVec 64) (total : Nat) (sizes : List Nat)
    (htotal : total = sizes.sum) (hbound : total ≤ 2 ^ 64) :
    allocaSlotsUninit base sizes ⊢ ptsToUninit base total :=
  Entails.of_eq (ptsToUninit_split_slots base total sizes htotal hbound).symm

/-- Merge two contiguous uninitialized ranges at `base` (size `m`) and `addr2 = base + m` (size `n`)
    into `ptsToUninit base outSz` where `m + n = outSz`. -/
theorem ptsToUninit_join_pair {base addr2 : BitVec 64} {m n outSz : Nat}
    (haddr : addr2 = base + BitVec.ofNat 64 m)
    (hout : m + n = outSz)
    (hbound : outSz ≤ 2 ^ 64) :
    (ptsToUninit base m ∗ ptsToUninit addr2 n) = ptsToUninit base outSz := by
  subst haddr; subst hout
  exact (ptsToUninit_add hbound).symm

/-- Forget an exclusive `ptsTo addr .full bs` slice of length `n` back into `ptsToUninit addr n`
    via `|==>`. -/
theorem ptsTo_to_uninit_len {addr : BitVec 64} {bs : List (BitVec 8)} {n : Nat}
    (hlen : bs.length = n) :
    ptsTo addr .full bs ⊢ |==> ptsToUninit addr n := by
  subst hlen
  exact ptsTo_uninit_of_full addr bs

/-- Forget an exclusive `ptsToU128 addr .full v` cell back into `ptsToUninit addr 16` via `|==>`. -/
theorem ptsToU128_to_uninit (addr : BitVec 64) (v : BitVec 128) :
    ptsToU128 addr .full v ⊢ |==> ptsToUninit addr 16 :=
  ptsTo_to_uninit_len (by simp [leBytes128])

/-- Forget an exclusive `ptsToU64 addr .full v` cell back into `ptsToUninit addr 8` via `|==>`. -/
theorem ptsToU64_to_uninit (addr : BitVec 64) (v : BitVec 64) :
    ptsToU64 addr .full v ⊢ |==> ptsToUninit addr 8 :=
  ptsTo_to_uninit_len (by simp [leBytes64])

/-- Forget an exclusive `ptsToU32 addr .full v` cell back into `ptsToUninit addr 4` via `|==>`. -/
theorem ptsToU32_to_uninit (addr : BitVec 64) (v : BitVec 32) :
    ptsToU32 addr .full v ⊢ |==> ptsToUninit addr 4 :=
  ptsTo_to_uninit_len (by simp [leBytes32])

/-- Forget an exclusive `ptsToU16 addr .full v` cell back into `ptsToUninit addr 2` via `|==>`. -/
theorem ptsToU16_to_uninit (addr : BitVec 64) (v : BitVec 16) :
    ptsToU16 addr .full v ⊢ |==> ptsToUninit addr 2 :=
  ptsTo_to_uninit_len (by simp [leBytes16])

/-- Forget an exclusive `ptsToU8 addr .full b` (`ptsTo addr .full [b]`) cell back into
    `ptsToUninit addr 1` via `|==>`. -/
theorem ptsToU8_to_uninit (addr : BitVec 64) (b : BitVec 8) :
    ptsToU8 addr .full b ⊢ |==> ptsToUninit addr 1 :=
  ptsTo_uninit_of_full addr [b]

/-- Split a `ptsToUninit base total` alloca slot inside `wpOps` into `allocaSlotsUninit base sizes`. -/
theorem wpOps_alloca_split {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P R : SepProp} {base : BitVec 64} {total : Nat}
    {sizes : List Nat} {k : List Val → SepProp → Prop}
    (htotal : total = sizes.sum) (hbound : total ≤ 2 ^ 64)
    (hent : P ⊢ ptsToUninit base total ∗ R)
    (hnext : wpOps callees allocaBase ops env (allocaSlotsUninit base sizes ∗ R) k) :
    wpOps callees allocaBase ops env P k := by
  refine wpOps.conseq (Entails.trans hent ?_) hnext
  rw [ptsToUninit_split_slots base total sizes htotal hbound]
  exact Entails.rfl

/-- Split a `ptsToUninit base total` alloca slot inside `IRReaches` into `allocaSlotsUninit base sizes`. -/
theorem IRReaches.alloca_split {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {P R : SepProp} {base : BitVec 64} {total : Nat}
    {sizes : List Nat}
    (htotal : total = sizes.sum) (hbound : total ≤ 2 ^ 64)
    (hent : P ⊢ ptsToUninit base total ∗ R)
    (hnext : IRReaches fn callees allocaBase post bid args (allocaSlotsUninit base sizes ∗ R) tailPost) :
    IRReaches fn callees allocaBase post bid args P tailPost := by
  refine IRReaches.conseq (Entails.trans hent ?_) hnext
  rw [ptsToUninit_split_slots base total sizes htotal hbound]
  exact Entails.rfl

/-- Reclaim a view-shifted `allocaSlotsUninit base sizes` slot group inside `wpOps` back into
    `ptsToUninit base total`. -/
theorem wpOps_alloca_reclaim {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P R : SepProp} {base : BitVec 64} {total : Nat}
    {sizes : List Nat} {k : List Val → SepProp → Prop}
    (htotal : total = sizes.sum) (hbound : total ≤ 2 ^ 64)
    (hent : P ⊢ |==> (allocaSlotsUninit base sizes ∗ R))
    (hnext : wpOps callees allocaBase ops env (ptsToUninit base total ∗ R) k) :
    wpOps callees allocaBase ops env P k := by
  refine wpOps.conseq (Entails.trans hent (bupd_mono ?_)) (wpOps.bupd hnext)
  exact sepConj_mono_left R (ptsToUninit_reclaim_slots base total sizes htotal hbound)

/-- Reclaim a view-shifted `allocaSlotsUninit base sizes` slot group inside `IRReaches` back into
    `ptsToUninit base total`. -/
theorem IRReaches.alloca_reclaim {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {P R : SepProp} {base : BitVec 64} {total : Nat}
    {sizes : List Nat}
    (htotal : total = sizes.sum) (hbound : total ≤ 2 ^ 64)
    (hent : P ⊢ |==> (allocaSlotsUninit base sizes ∗ R))
    (hnext : IRReaches fn callees allocaBase post bid args (ptsToUninit base total ∗ R) tailPost) :
    IRReaches fn callees allocaBase post bid args P tailPost := by
  refine IRReaches.bupd (Entails.trans hent (bupd_mono ?_)) hnext
  exact sepConj_mono_left R (ptsToUninit_reclaim_slots base total sizes htotal hbound)

end VDec.IR
