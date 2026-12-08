/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA.State

/-!
# Flat Architectural Register Bank (`ProofLib.BV.Regs`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, `Init`-only).
- **Purpose**: Provides a single flat `DecidableEq` architectural register bank `MachineRegs`
  (`x0..x30`, `sp`, `pstate`, `fpsr`, and flat 128-bit `SimdRegs` `v0..v31`) together with
  `O(1)` constructor-normalizing register accessors, `Arm64.CpuState` correspondence `@[simp]`
  bridges, and AAPCS64 callee-saved preservation (`CalleeSavedPreserved`).
-/

@[expose] public section

namespace Carbon

open Arm64

@[elab_as_elim]
private theorem fin32_elim {P : BitVec 5 → Prop}
    (h0  : P 0#5)  (h1  : P 1#5)  (h2  : P 2#5)  (h3  : P 3#5)
    (h4  : P 4#5)  (h5  : P 5#5)  (h6  : P 6#5)  (h7  : P 7#5)
    (h8  : P 8#5)  (h9  : P 9#5)  (h10 : P 10#5) (h11 : P 11#5)
    (h12 : P 12#5) (h13 : P 13#5) (h14 : P 14#5) (h15 : P 15#5)
    (h16 : P 16#5) (h17 : P 17#5) (h18 : P 18#5) (h19 : P 19#5)
    (h20 : P 20#5) (h21 : P 21#5) (h22 : P 22#5) (h23 : P 23#5)
    (h24 : P 24#5) (h25 : P 25#5) (h26 : P 26#5) (h27 : P 27#5)
    (h28 : P 28#5) (h29 : P 29#5) (h30 : P 30#5) (h31 : P 31#5)
    (idx : BitVec 5) : P idx := by
  rcases idx with ⟨⟨n, hn⟩⟩
  match n with
  | 0  => exact h0  | 1  => exact h1  | 2  => exact h2  | 3  => exact h3
  | 4  => exact h4  | 5  => exact h5  | 6  => exact h6  | 7  => exact h7
  | 8  => exact h8  | 9  => exact h9  | 10 => exact h10 | 11 => exact h11
  | 12 => exact h12 | 13 => exact h13 | 14 => exact h14 | 15 => exact h15
  | 16 => exact h16 | 17 => exact h17 | 18 => exact h18 | 19 => exact h19
  | 20 => exact h20 | 21 => exact h21 | 22 => exact h22 | 23 => exact h23
  | 24 => exact h24 | 25 => exact h25 | 26 => exact h26 | 27 => exact h27
  | 28 => exact h28 | 29 => exact h29 | 30 => exact h30 | 31 => exact h31
  | _ + 32 => omega

/-- Flat 128-bit SIMD/FP register file (`v0..v31`), deriving `DecidableEq` without function
    closures so symbolic execution stays in explicit constructor form. -/
@[ext]
structure SimdRegs where
  v0  : BitVec 128 := 0#128
  v1  : BitVec 128 := 0#128
  v2  : BitVec 128 := 0#128
  v3  : BitVec 128 := 0#128
  v4  : BitVec 128 := 0#128
  v5  : BitVec 128 := 0#128
  v6  : BitVec 128 := 0#128
  v7  : BitVec 128 := 0#128
  v8  : BitVec 128 := 0#128
  v9  : BitVec 128 := 0#128
  v10 : BitVec 128 := 0#128
  v11 : BitVec 128 := 0#128
  v12 : BitVec 128 := 0#128
  v13 : BitVec 128 := 0#128
  v14 : BitVec 128 := 0#128
  v15 : BitVec 128 := 0#128
  v16 : BitVec 128 := 0#128
  v17 : BitVec 128 := 0#128
  v18 : BitVec 128 := 0#128
  v19 : BitVec 128 := 0#128
  v20 : BitVec 128 := 0#128
  v21 : BitVec 128 := 0#128
  v22 : BitVec 128 := 0#128
  v23 : BitVec 128 := 0#128
  v24 : BitVec 128 := 0#128
  v25 : BitVec 128 := 0#128
  v26 : BitVec 128 := 0#128
  v27 : BitVec 128 := 0#128
  v28 : BitVec 128 := 0#128
  v29 : BitVec 128 := 0#128
  v30 : BitVec 128 := 0#128
  v31 : BitVec 128 := 0#128
  deriving DecidableEq, Repr, Inhabited, BEq

namespace SimdRegs

/-- Extract `SimdRegs` from `Arm64.VRegFile`. -/
def ofVRegFile (vf : VRegFile) : SimdRegs :=
  { v0  := vf.read 0#5,  v1  := vf.read 1#5,  v2  := vf.read 2#5,  v3  := vf.read 3#5
    v4  := vf.read 4#5,  v5  := vf.read 5#5,  v6  := vf.read 6#5,  v7  := vf.read 7#5
    v8  := vf.read 8#5,  v9  := vf.read 9#5,  v10 := vf.read 10#5, v11 := vf.read 11#5
    v12 := vf.read 12#5, v13 := vf.read 13#5, v14 := vf.read 14#5, v15 := vf.read 15#5
    v16 := vf.read 16#5, v17 := vf.read 17#5, v18 := vf.read 18#5, v19 := vf.read 19#5
    v20 := vf.read 20#5, v21 := vf.read 21#5, v22 := vf.read 22#5, v23 := vf.read 23#5
    v24 := vf.read 24#5, v25 := vf.read 25#5, v26 := vf.read 26#5, v27 := vf.read 27#5
    v28 := vf.read 28#5, v29 := vf.read 29#5, v30 := vf.read 30#5, v31 := vf.read 31#5 }

/-- Read 128-bit SIMD/FP register `idx`. -/
def read (sr : SimdRegs) (idx : BitVec 5) : BitVec 128 :=
  match idx.toNat with
  | 0  => sr.v0  | 1  => sr.v1  | 2  => sr.v2  | 3  => sr.v3
  | 4  => sr.v4  | 5  => sr.v5  | 6  => sr.v6  | 7  => sr.v7
  | 8  => sr.v8  | 9  => sr.v9  | 10 => sr.v10 | 11 => sr.v11
  | 12 => sr.v12 | 13 => sr.v13 | 14 => sr.v14 | 15 => sr.v15
  | 16 => sr.v16 | 17 => sr.v17 | 18 => sr.v18 | 19 => sr.v19
  | 20 => sr.v20 | 21 => sr.v21 | 22 => sr.v22 | 23 => sr.v23
  | 24 => sr.v24 | 25 => sr.v25 | 26 => sr.v26 | 27 => sr.v27
  | 28 => sr.v28 | 29 => sr.v29 | 30 => sr.v30 | _  => sr.v31

/-- Write 128-bit SIMD/FP register `idx`. -/
def write (sr : SimdRegs) (idx : BitVec 5) (val : BitVec 128) : SimdRegs :=
  match idx.toNat with
  | 0  => { sr with v0  := val } | 1  => { sr with v1  := val }
  | 2  => { sr with v2  := val } | 3  => { sr with v3  := val }
  | 4  => { sr with v4  := val } | 5  => { sr with v5  := val }
  | 6  => { sr with v6  := val } | 7  => { sr with v7  := val }
  | 8  => { sr with v8  := val } | 9  => { sr with v9  := val }
  | 10 => { sr with v10 := val } | 11 => { sr with v11 := val }
  | 12 => { sr with v12 := val } | 13 => { sr with v13 := val }
  | 14 => { sr with v14 := val } | 15 => { sr with v15 := val }
  | 16 => { sr with v16 := val } | 17 => { sr with v17 := val }
  | 18 => { sr with v18 := val } | 19 => { sr with v19 := val }
  | 20 => { sr with v20 := val } | 21 => { sr with v21 := val }
  | 22 => { sr with v22 := val } | 23 => { sr with v23 := val }
  | 24 => { sr with v24 := val } | 25 => { sr with v25 := val }
  | 26 => { sr with v26 := val } | 27 => { sr with v27 := val }
  | 28 => { sr with v28 := val } | 29 => { sr with v29 := val }
  | 30 => { sr with v30 := val } | _  => { sr with v31 := val }

/-- Convert `SimdRegs` back into `Arm64.VRegFile`. -/
def toVRegFile (sr : SimdRegs) : VRegFile :=
  { regs := sr.read }

@[simp]
theorem ofVRegFile_empty : ofVRegFile VRegFile.empty = {} := rfl

@[simp]
theorem read_ofVRegFile (vf : VRegFile) (idx : BitVec 5) :
    (ofVRegFile vf).read idx = vf.read idx := by
  cases idx using fin32_elim <;> rfl

@[simp]
theorem ofVRegFile_write (vf : VRegFile) (idx : BitVec 5) (val : BitVec 128) :
    ofVRegFile (vf.write idx val) = (ofVRegFile vf).write idx val := by
  cases idx using fin32_elim <;> rfl

@[simp]
theorem toVRegFile_ofVRegFile (vf : VRegFile) :
    (ofVRegFile vf).toVRegFile = vf := by
  apply VRegFile.ext
  funext idx
  exact read_ofVRegFile vf idx

@[simp]
theorem read_write_self (sr : SimdRegs) (idx : BitVec 5) (val : BitVec 128) :
    (sr.write idx val).read idx = val := by
  cases idx using fin32_elim <;> rfl

theorem mk_congr
    (a0 a1 a2 a3 a4 a5 a6 a7 a8 a9 a10 a11 a12 a13 a14 a15
     a16 a17 a18 a19 a20 a21 a22 a23 a24 a25 a26 a27 a28 a29 a30 a31 : BitVec 128)
    (b0 b1 b2 b3 b4 b5 b6 b7 b8 b9 b10 b11 b12 b13 b14 b15
     b16 b17 b18 b19 b20 b21 b22 b23 b24 b25 b26 b27 b28 b29 b30 b31 : BitVec 128)
    (h0 : a0 = b0) (h1 : a1 = b1) (h2 : a2 = b2) (h3 : a3 = b3)
    (h4 : a4 = b4) (h5 : a5 = b5) (h6 : a6 = b6) (h7 : a7 = b7)
    (h8 : a8 = b8) (h9 : a9 = b9) (h10 : a10 = b10) (h11 : a11 = b11)
    (h12 : a12 = b12) (h13 : a13 = b13) (h14 : a14 = b14) (h15 : a15 = b15)
    (h16 : a16 = b16) (h17 : a17 = b17) (h18 : a18 = b18) (h19 : a19 = b19)
    (h20 : a20 = b20) (h21 : a21 = b21) (h22 : a22 = b22) (h23 : a23 = b23)
    (h24 : a24 = b24) (h25 : a25 = b25) (h26 : a26 = b26) (h27 : a27 = b27)
    (h28 : a28 = b28) (h29 : a29 = b29) (h30 : a30 = b30) (h31 : a31 = b31) :
    SimdRegs.mk a0 a1 a2 a3 a4 a5 a6 a7 a8 a9 a10 a11 a12 a13 a14 a15
      a16 a17 a18 a19 a20 a21 a22 a23 a24 a25 a26 a27 a28 a29 a30 a31 =
    SimdRegs.mk b0 b1 b2 b3 b4 b5 b6 b7 b8 b9 b10 b11 b12 b13 b14 b15
      b16 b17 b18 b19 b20 b21 b22 b23 b24 b25 b26 b27 b28 b29 b30 b31 := by
  subst h0 h1 h2 h3 h4 h5 h6 h7 h8 h9 h10 h11 h12 h13 h14 h15
    h16 h17 h18 h19 h20 h21 h22 h23 h24 h25 h26 h27 h28 h29 h30 h31
  rfl

theorem congr_v0 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v0 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v' v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v1 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v1 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v' v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v2 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v2 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v' v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v3 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v3 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v' v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v4 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v4 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v' v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v5 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v5 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v' v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v6 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v6 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v' v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v7 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v7 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v' v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v8 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v8 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v' v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v9 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v9 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v' v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v10 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v10 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v' v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v11 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v11 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v' v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v12 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v12 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v' v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v13 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v13 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v' v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v14 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v14 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v' v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v15 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v15 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v' v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v16 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v16 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v' v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v17 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v17 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v' v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v18 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v18 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v' v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v19 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v19 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v' v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v20 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v20 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v' v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v21 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v21 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v' v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v22 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v22 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v' v23 v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v23 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v23 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v' v24 v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v24 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v24 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v' v25 v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v25 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v25 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v' v26 v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v26 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v26 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v' v27 v28 v29 v30 v31 := h ▸ rfl
theorem congr_v27 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v27 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v' v28 v29 v30 v31 := h ▸ rfl
theorem congr_v28 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v28 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v' v29 v30 v31 := h ▸ rfl
theorem congr_v29 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v29 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v' v30 v31 := h ▸ rfl
theorem congr_v30 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v30 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v' v31 := h ▸ rfl
theorem congr_v31 (v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 v' : BitVec 128) (h : v31 = v') : SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v31 = SimdRegs.mk v0 v1 v2 v3 v4 v5 v6 v7 v8 v9 v10 v11 v12 v13 v14 v15 v16 v17 v18 v19 v20 v21 v22 v23 v24 v25 v26 v27 v28 v29 v30 v' := h ▸ rfl

end SimdRegs

/-- Complete user-mode architectural register file (`X0..X30`, `SP`, `PState`, `FPSR`, and
    128-bit SIMD/FP registers `simd`). -/
@[ext]
structure MachineRegs where
  x0     : BitVec 64 := 0#64
  x1     : BitVec 64 := 0#64
  x2     : BitVec 64 := 0#64
  x3     : BitVec 64 := 0#64
  x4     : BitVec 64 := 0#64
  x5     : BitVec 64 := 0#64
  x6     : BitVec 64 := 0#64
  x7     : BitVec 64 := 0#64
  x8     : BitVec 64 := 0#64
  x9     : BitVec 64 := 0#64
  x10    : BitVec 64 := 0#64
  x11    : BitVec 64 := 0#64
  x12    : BitVec 64 := 0#64
  x13    : BitVec 64 := 0#64
  x14    : BitVec 64 := 0#64
  x15    : BitVec 64 := 0#64
  x16    : BitVec 64 := 0#64
  x17    : BitVec 64 := 0#64
  x18    : BitVec 64 := 0#64
  x19    : BitVec 64 := 0#64
  x20    : BitVec 64 := 0#64
  x21    : BitVec 64 := 0#64
  x22    : BitVec 64 := 0#64
  x23    : BitVec 64 := 0#64
  x24    : BitVec 64 := 0#64
  x25    : BitVec 64 := 0#64
  x26    : BitVec 64 := 0#64
  x27    : BitVec 64 := 0#64
  x28    : BitVec 64 := 0#64
  x29    : BitVec 64 := 0#64
  x30    : BitVec 64 := 0#64
  sp     : BitVec 64 := 0#64
  pstate : PState    := PState.zero
  fpsr   : BitVec 32 := 0#32
  simd   : SimdRegs  := {}
  deriving DecidableEq, Repr, Inhabited, BEq

namespace MachineRegs

/-- Project user-visible architectural registers from `Arm64.CpuState`. -/
def ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) : MachineRegs :=
  { x0  := s.regs.read 0#5,  x1  := s.regs.read 1#5,  x2  := s.regs.read 2#5,  x3  := s.regs.read 3#5
    x4  := s.regs.read 4#5,  x5  := s.regs.read 5#5,  x6  := s.regs.read 6#5,  x7  := s.regs.read 7#5
    x8  := s.regs.read 8#5,  x9  := s.regs.read 9#5,  x10 := s.regs.read 10#5, x11 := s.regs.read 11#5
    x12 := s.regs.read 12#5, x13 := s.regs.read 13#5, x14 := s.regs.read 14#5, x15 := s.regs.read 15#5
    x16 := s.regs.read 16#5, x17 := s.regs.read 17#5, x18 := s.regs.read 18#5, x19 := s.regs.read 19#5
    x20 := s.regs.read 20#5, x21 := s.regs.read 21#5, x22 := s.regs.read 22#5, x23 := s.regs.read 23#5
    x24 := s.regs.read 24#5, x25 := s.regs.read 25#5, x26 := s.regs.read 26#5, x27 := s.regs.read 27#5
    x28 := s.regs.read 28#5, x29 := s.regs.read 29#5, x30 := s.regs.read 30#5
    sp     := s.sp
    pstate := s.pstate
    fpsr   := s.fpsr
    simd   := SimdRegs.ofVRegFile s.vregs }

/-- Read general-purpose register `idx` (`31#5 ↦ 0#64` matching `CpuState.readReg64`). -/
def readGpr (rb : MachineRegs) (idx : BitVec 5) : BitVec 64 :=
  match idx.toNat with
  | 0  => rb.x0  | 1  => rb.x1  | 2  => rb.x2  | 3  => rb.x3
  | 4  => rb.x4  | 5  => rb.x5  | 6  => rb.x6  | 7  => rb.x7
  | 8  => rb.x8  | 9  => rb.x9  | 10 => rb.x10 | 11 => rb.x11
  | 12 => rb.x12 | 13 => rb.x13 | 14 => rb.x14 | 15 => rb.x15
  | 16 => rb.x16 | 17 => rb.x17 | 18 => rb.x18 | 19 => rb.x19
  | 20 => rb.x20 | 21 => rb.x21 | 22 => rb.x22 | 23 => rb.x23
  | 24 => rb.x24 | 25 => rb.x25 | 26 => rb.x26 | 27 => rb.x27
  | 28 => rb.x28 | 29 => rb.x29 | 30 => rb.x30 | _  => 0#64

/-- Write general-purpose register `idx` (`31#5` ignored, matching `CpuState.writeReg64`). -/
def writeGpr (rb : MachineRegs) (idx : BitVec 5) (val : BitVec 64) : MachineRegs :=
  match idx.toNat with
  | 0  => { rb with x0  := val } | 1  => { rb with x1  := val }
  | 2  => { rb with x2  := val } | 3  => { rb with x3  := val }
  | 4  => { rb with x4  := val } | 5  => { rb with x5  := val }
  | 6  => { rb with x6  := val } | 7  => { rb with x7  := val }
  | 8  => { rb with x8  := val } | 9  => { rb with x9  := val }
  | 10 => { rb with x10 := val } | 11 => { rb with x11 := val }
  | 12 => { rb with x12 := val } | 13 => { rb with x13 := val }
  | 14 => { rb with x14 := val } | 15 => { rb with x15 := val }
  | 16 => { rb with x16 := val } | 17 => { rb with x17 := val }
  | 18 => { rb with x18 := val } | 19 => { rb with x19 := val }
  | 20 => { rb with x20 := val } | 21 => { rb with x21 := val }
  | 22 => { rb with x22 := val } | 23 => { rb with x23 := val }
  | 24 => { rb with x24 := val } | 25 => { rb with x25 := val }
  | 26 => { rb with x26 := val } | 27 => { rb with x27 := val }
  | 28 => { rb with x28 := val } | 29 => { rb with x29 := val }
  | 30 => { rb with x30 := val } | _  => rb

/-- Read 64-bit register (`X0..X30`, `SP`, or `XZR`). -/
def readReg64 (rb : MachineRegs) (r : Reg) : BitVec 64 :=
  match r with
  | .gpr idx => rb.readGpr idx
  | .sp      => rb.sp
  | .xzr     => 0#64

/-- Write 64-bit register (`X0..X30`, `SP`, or `XZR`). -/
def writeReg64 (rb : MachineRegs) (r : Reg) (val : BitVec 64) : MachineRegs :=
  match r with
  | .gpr idx => rb.writeGpr idx val
  | .sp      => { rb with sp := val }
  | .xzr     => rb

/-- Read low 32 bits of `r` (`W0..W30`, `WSP`, or `WZR`). -/
def readReg32 (rb : MachineRegs) (r : Reg) : BitVec 32 :=
  (rb.readReg64 r).truncate 32

/-- Write 32-bit value to `r`, zero-extending to 64 bits per AArch64 architecture. -/
def writeReg32 (rb : MachineRegs) (r : Reg) (val : BitVec 32) : MachineRegs :=
  rb.writeReg64 r (val.zeroExtend 64)

/-- Read `r` at width `w` (`W32` zero-extended to 64 bits, or `W64`). -/
def readReg (rb : MachineRegs) (w : Width) (r : Reg) : BitVec 64 :=
  match w with
  | .W32 => (rb.readReg32 r).zeroExtend 64
  | .W64 => rb.readReg64 r

/-- Write `r` at width `w` (`W32` truncates to 32 bits and zero-extends to 64 bits). -/
def writeReg (rb : MachineRegs) (w : Width) (r : Reg) (val : BitVec 64) : MachineRegs :=
  rb.writeReg64 r (match w with | .W32 => (val.truncate 32).zeroExtend 64 | .W64 => val)

/-- Read 128-bit SIMD/FP register `idx`. -/
def readVReg128 (rb : MachineRegs) (idx : BitVec 5) : BitVec 128 :=
  rb.simd.read idx

/-- Write 128-bit SIMD/FP register `idx`. -/
def writeVReg128 (rb : MachineRegs) (idx : BitVec 5) (val : BitVec 128) : MachineRegs :=
  { rb with simd := rb.simd.write idx val }

/-- Read low 64 bits (`D0..D31`) of SIMD/FP register `idx`. -/
def readVReg64 (rb : MachineRegs) (idx : BitVec 5) : BitVec 64 :=
  (rb.readVReg128 idx).truncate 64

/-- Write 64-bit value (`D0..D31` or 64-bit vector), zero-extending to 128 bits. -/
def writeVReg64 (rb : MachineRegs) (idx : BitVec 5) (val : BitVec 64) : MachineRegs :=
  rb.writeVReg128 idx (val.zeroExtend 128)

/-- Read low 32 bits (`S0..S31`) of SIMD/FP register `idx`. -/
def readVReg32 (rb : MachineRegs) (idx : BitVec 5) : BitVec 32 :=
  (rb.readVReg128 idx).truncate 32

/-- Write 32-bit value (`S0..S31`), zero-extending to 128 bits. -/
def writeVReg32 (rb : MachineRegs) (idx : BitVec 5) (val : BitVec 32) : MachineRegs :=
  rb.writeVReg128 idx (val.zeroExtend 128)

/-- Update `PState` condition flags. -/
def setPState (rb : MachineRegs) (ps : PState) : MachineRegs :=
  { rb with pstate := ps }

/-- Replace `FPSR`. -/
def setFpsr (rb : MachineRegs) (f : BitVec 32) : MachineRegs :=
  { rb with fpsr := f }

/-- Accumulate sticky flags into `FPSR`. -/
def orFpsr (rb : MachineRegs) (flags : BitVec 32) : MachineRegs :=
  { rb with fpsr := rb.fpsr ||| flags }

/-- Check 16-byte stack pointer alignment (`CheckSPAlignment()`). -/
@[inline] def spAligned (rb : MachineRegs) : Bool :=
  (rb.sp &&& 0b1111#64) == 0#64

/-- Write `MachineRegs` back onto the architectural register fields of `s` (leaving `pc`, `mem`,
    `tpidrEl0`, and OS/process fields untouched; leaves `s.regs.regs 31#5` unchanged). -/
def applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) :
    CpuState OsExt VmExt :=
  { s with
    regs   := { regs := fun idx => if idx == 31#5 then s.regs.regs 31#5 else rb.readGpr idx }
    vregs  := rb.simd.toVRegFile
    sp     := rb.sp
    pstate := rb.pstate
    fpsr   := rb.fpsr }

@[simp]
theorem readGpr_ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (idx : BitVec 5) :
    (ofState s).readGpr idx = (if idx == 31#5 then 0#64 else s.regs.read idx) := by
  cases idx using fin32_elim <;> rfl

@[simp]
theorem readReg64_ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (r : Reg) :
    (ofState s).readReg64 r = s.readReg64 r := by
  cases r with
  | gpr idx => exact readGpr_ofState s idx
  | sp => rfl
  | xzr => rfl

@[simp]
theorem readReg32_ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (r : Reg) :
    (ofState s).readReg32 r = s.readReg32 r := by
  simp [readReg32, CpuState.readReg32]

@[simp]
theorem readReg_ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (w : Width) (r : Reg) :
    (ofState s).readReg w r = s.readReg w r := by
  cases w <;> simp [readReg, CpuState.readReg]

@[simp]
theorem ofState_writeReg64 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (r : Reg) (val : BitVec 64) :
    ofState (s.writeReg64 r val) = (ofState s).writeReg64 r val := by
  cases r with
  | gpr idx => cases idx using fin32_elim <;> rfl
  | sp => rfl
  | xzr => rfl

@[simp]
theorem ofState_writeReg32 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (r : Reg) (val : BitVec 32) :
    ofState (s.writeReg32 r val) = (ofState s).writeReg32 r val := by
  simp [CpuState.writeReg32, writeReg32]

@[simp]
theorem ofState_writeReg {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (w : Width) (r : Reg) (val : BitVec 64) :
    ofState (s.writeReg w r val) = (ofState s).writeReg w r val := by
  cases w <;> simp [CpuState.writeReg, writeReg]

@[simp]
theorem readVReg128_ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (idx : BitVec 5) :
    (ofState s).readVReg128 idx = s.readVReg128 idx := by
  simp [readVReg128, ofState, CpuState.readVReg128]

@[simp]
theorem readVReg64_ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (idx : BitVec 5) :
    (ofState s).readVReg64 idx = s.readVReg64 idx := by
  simp [readVReg64, CpuState.readVReg64]

@[simp]
theorem readVReg32_ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (idx : BitVec 5) :
    (ofState s).readVReg32 idx = s.readVReg32 idx := by
  simp [readVReg32, CpuState.readVReg32]

@[simp]
theorem ofState_writeVReg128 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (idx : BitVec 5) (val : BitVec 128) :
    ofState (s.writeVReg128 idx val) = (ofState s).writeVReg128 idx val := by
  simp [ofState, CpuState.writeVReg128, writeVReg128]

@[simp]
theorem ofState_writeVReg64 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (idx : BitVec 5) (val : BitVec 64) :
    ofState (s.writeVReg64 idx val) = (ofState s).writeVReg64 idx val := by
  simp [CpuState.writeVReg64, writeVReg64]

@[simp]
theorem ofState_writeVReg32 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (idx : BitVec 5) (val : BitVec 32) :
    ofState (s.writeVReg32 idx val) = (ofState s).writeVReg32 idx val := by
  simp [CpuState.writeVReg32, writeVReg32]

@[simp] theorem ofState_setPState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (ps : PState) :
    ofState (s.setPState ps) = (ofState s).setPState ps := rfl

@[simp] theorem ofState_setFpsr {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (f : BitVec 32) :
    ofState (s.setFpsr f) = (ofState s).setFpsr f := rfl

@[simp] theorem ofState_orFpsr {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (flags : BitVec 32) :
    ofState (s.orFpsr flags) = (ofState s).orFpsr flags := rfl

@[simp] theorem ofState_advancePC {OsExt VmExt : Type} (s : CpuState OsExt VmExt) :
    ofState s.advancePC = ofState s := rfl
@[simp] theorem ofState_setPC {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (pc : BitVec 64) :
    ofState (s.setPC pc) = ofState s := rfl
@[simp] theorem ofState_setMem {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (m : Mem VmExt) :
    ofState (s.setMem m) = ofState s := rfl
@[simp] theorem ofState_setStatus {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (st : ExecStatus) :
    ofState (s.setStatus st) = ofState s := rfl
@[simp] theorem ofState_stepExclOracle {OsExt VmExt : Type} (s : CpuState OsExt VmExt) :
    ofState s.stepExclOracle = ofState s := rfl
@[simp] theorem ofState_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) :
    ofState (s.setDit d) = ofState s := rfl
@[simp] theorem ofState_setOs {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (os : OsExt) :
    ofState (s.setOs os) = ofState s := rfl

@[simp] theorem os_setOs {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (os : OsExt) :
    (s.setOs os).os = os := rfl
@[simp] theorem os_writeReg64 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (r : Reg) (v : BitVec 64) :
    (s.writeReg64 r v).os = s.os := by
  cases r <;> rfl
@[simp] theorem os_setMem {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (m : Mem VmExt) :
    (s.setMem m).os = s.os := rfl
@[simp] theorem os_advancePC {OsExt VmExt : Type} (s : CpuState OsExt VmExt) :
    s.advancePC.os = s.os := rfl
@[simp] theorem os_setPC {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (pc : BitVec 64) :
    (s.setPC pc).os = s.os := rfl
@[simp] theorem os_setStatus {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (st : ExecStatus) :
    (s.setStatus st).os = s.os := rfl
@[simp] theorem os_stepExclOracle {OsExt VmExt : Type} (s : CpuState OsExt VmExt) :
    s.stepExclOracle.os = s.os := rfl
@[simp] theorem os_setDit {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (d : Bool) :
    (s.setDit d).os = s.os := rfl
@[simp] theorem os_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) :
    (rb.applyToState s).os = s.os := rfl

@[simp] theorem spAligned_ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) :
    (ofState s).spAligned = s.spAligned := rfl
@[simp] theorem sp_ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) :
    (ofState s).sp = s.sp := rfl
@[simp] theorem pstate_ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) :
    (ofState s).pstate = s.pstate := rfl
@[simp] theorem fpsr_ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) :
    (ofState s).fpsr = s.fpsr := rfl

@[simp]
theorem applyToState_ofState {OsExt VmExt : Type} (s : CpuState OsExt VmExt) :
    (ofState s).applyToState s = s := by
  cases s with
  | mk regs vregs sp pc pstate mem tpidrEl0 fpsr dit exclFails status symtab os =>
    simp only [applyToState, ofState, SimdRegs.toVRegFile_ofVRegFile]
    congr 1
    apply RegFile.ext
    funext idx
    cases idx using fin32_elim <;> rfl

@[simp]
theorem ofState_applyToState {OsExt VmExt : Type} (rb : MachineRegs) (s : CpuState OsExt VmExt) :
    ofState (rb.applyToState s) = rb := by
  cases rb
  rfl

theorem mk_congr
    (a0 a1 a2 a3 a4 a5 a6 a7 a8 a9 a10 a11 a12 a13 a14 a15
     a16 a17 a18 a19 a20 a21 a22 a23 a24 a25 a26 a27 a28 a29 a30 a31 : BitVec 64)
    (a32 : PState) (a33 : BitVec 32) (a34 : SimdRegs)
    (b0 b1 b2 b3 b4 b5 b6 b7 b8 b9 b10 b11 b12 b13 b14 b15
     b16 b17 b18 b19 b20 b21 b22 b23 b24 b25 b26 b27 b28 b29 b30 b31 : BitVec 64)
    (b32 : PState) (b33 : BitVec 32) (b34 : SimdRegs)
    (h0 : a0 = b0) (h1 : a1 = b1) (h2 : a2 = b2) (h3 : a3 = b3)
    (h4 : a4 = b4) (h5 : a5 = b5) (h6 : a6 = b6) (h7 : a7 = b7)
    (h8 : a8 = b8) (h9 : a9 = b9) (h10 : a10 = b10) (h11 : a11 = b11)
    (h12 : a12 = b12) (h13 : a13 = b13) (h14 : a14 = b14) (h15 : a15 = b15)
    (h16 : a16 = b16) (h17 : a17 = b17) (h18 : a18 = b18) (h19 : a19 = b19)
    (h20 : a20 = b20) (h21 : a21 = b21) (h22 : a22 = b22) (h23 : a23 = b23)
    (h24 : a24 = b24) (h25 : a25 = b25) (h26 : a26 = b26) (h27 : a27 = b27)
    (h28 : a28 = b28) (h29 : a29 = b29) (h30 : a30 = b30) (h31 : a31 = b31)
    (h32 : a32 = b32) (h33 : a33 = b33) (h34 : a34 = b34) :
    MachineRegs.mk a0 a1 a2 a3 a4 a5 a6 a7 a8 a9 a10 a11 a12 a13 a14 a15
      a16 a17 a18 a19 a20 a21 a22 a23 a24 a25 a26 a27 a28 a29 a30 a31 a32 a33 a34 =
    MachineRegs.mk b0 b1 b2 b3 b4 b5 b6 b7 b8 b9 b10 b11 b12 b13 b14 b15
      b16 b17 b18 b19 b20 b21 b22 b23 b24 b25 b26 b27 b28 b29 b30 b31 b32 b33 b34 := by
  subst h0 h1 h2 h3 h4 h5 h6 h7 h8 h9 h10 h11 h12 h13 h14 h15
    h16 h17 h18 h19 h20 h21 h22 h23 h24 h25 h26 h27 h28 h29 h30 h31 h32 h33 h34
  rfl

theorem congr_x0 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x0 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk v' x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x1 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x1 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 v' x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x2 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x2 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 v' x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x3 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x3 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 v' x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x4 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x4 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 v' x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x5 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x5 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 v' x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x6 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x6 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 v' x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x7 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x7 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 v' x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x8 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x8 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 v' x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x9 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x9 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 v' x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x10 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x10 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 v' x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x11 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x11 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 v' x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x12 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x12 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 v' x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x13 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x13 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 v' x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x14 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x14 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 v' x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x15 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x15 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 v' x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x16 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x16 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 v' x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x17 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x17 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 v' x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x18 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x18 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 v' x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x19 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x19 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 v' x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x20 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x20 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 v' x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x21 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x21 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 v' x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x22 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x22 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 v' x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x23 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x23 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 v' x24 x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x24 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x24 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 v' x25 x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x25 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x25 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 v' x26 x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x26 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x26 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 v' x27 x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x27 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x27 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 v' x28 x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x28 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x28 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 v' x29 x30 sp ps fp sr := h ▸ rfl
theorem congr_x29 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x29 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 v' x30 sp ps fp sr := h ▸ rfl
theorem congr_x30 (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : x30 = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 v' sp ps fp sr := h ▸ rfl
theorem congr_sp (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 64) (h : sp = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 v' ps fp sr := h ▸ rfl
theorem congr_pstate (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : PState) (h : ps = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp v' fp sr := h ▸ rfl
theorem congr_fpsr (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : BitVec 32) (h : fp = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps v' sr := h ▸ rfl
theorem congr_simd (x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp : BitVec 64) (ps : PState) (fp : BitVec 32) (sr : SimdRegs) (v' : SimdRegs) (h : sr = v') : MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp sr = MachineRegs.mk x0 x1 x2 x3 x4 x5 x6 x7 x8 x9 x10 x11 x12 x13 x14 x15 x16 x17 x18 x19 x20 x21 x22 x23 x24 x25 x26 x27 x28 x29 x30 sp ps fp v' := h ▸ rfl

end MachineRegs

/-- AAPCS64 callee-saved register preservation (`X19..X29`, `SP`, and the low 64 bits `D8..D15`
    of `V8..V15`; `X30`/`LR` is consumed by `RET` and `X0..X18` / `V0..V7` / `V16..V31` / upper
    halves of `V8..V15` are caller-saved). -/
structure CalleeSavedPreserved (pre post : MachineRegs) : Prop where
  x19_eq : post.x19 = pre.x19 := by rfl
  x20_eq : post.x20 = pre.x20 := by rfl
  x21_eq : post.x21 = pre.x21 := by rfl
  x22_eq : post.x22 = pre.x22 := by rfl
  x23_eq : post.x23 = pre.x23 := by rfl
  x24_eq : post.x24 = pre.x24 := by rfl
  x25_eq : post.x25 = pre.x25 := by rfl
  x26_eq : post.x26 = pre.x26 := by rfl
  x27_eq : post.x27 = pre.x27 := by rfl
  x28_eq : post.x28 = pre.x28 := by rfl
  x29_eq : post.x29 = pre.x29 := by rfl
  sp_eq  : post.sp  = pre.sp  := by rfl
  d8_eq  : post.simd.v8.truncate 64  = pre.simd.v8.truncate 64  := by rfl
  d9_eq  : post.simd.v9.truncate 64  = pre.simd.v9.truncate 64  := by rfl
  d10_eq : post.simd.v10.truncate 64 = pre.simd.v10.truncate 64 := by rfl
  d11_eq : post.simd.v11.truncate 64 = pre.simd.v11.truncate 64 := by rfl
  d12_eq : post.simd.v12.truncate 64 = pre.simd.v12.truncate 64 := by rfl
  d13_eq : post.simd.v13.truncate 64 = pre.simd.v13.truncate 64 := by rfl
  d14_eq : post.simd.v14.truncate 64 = pre.simd.v14.truncate 64 := by rfl
  d15_eq : post.simd.v15.truncate 64 = pre.simd.v15.truncate 64 := by rfl

namespace CalleeSavedPreserved

@[refl]
theorem refl (rb : MachineRegs) : CalleeSavedPreserved rb rb := {}

theorem trans {a b c : MachineRegs}
    (h1 : CalleeSavedPreserved a b) (h2 : CalleeSavedPreserved b c) :
    CalleeSavedPreserved a c where
  x19_eq := h2.x19_eq.trans h1.x19_eq
  x20_eq := h2.x20_eq.trans h1.x20_eq
  x21_eq := h2.x21_eq.trans h1.x21_eq
  x22_eq := h2.x22_eq.trans h1.x22_eq
  x23_eq := h2.x23_eq.trans h1.x23_eq
  x24_eq := h2.x24_eq.trans h1.x24_eq
  x25_eq := h2.x25_eq.trans h1.x25_eq
  x26_eq := h2.x26_eq.trans h1.x26_eq
  x27_eq := h2.x27_eq.trans h1.x27_eq
  x28_eq := h2.x28_eq.trans h1.x28_eq
  x29_eq := h2.x29_eq.trans h1.x29_eq
  sp_eq  := h2.sp_eq.trans h1.sp_eq
  d8_eq  := h2.d8_eq.trans h1.d8_eq
  d9_eq  := h2.d9_eq.trans h1.d9_eq
  d10_eq := h2.d10_eq.trans h1.d10_eq
  d11_eq := h2.d11_eq.trans h1.d11_eq
  d12_eq := h2.d12_eq.trans h1.d12_eq
  d13_eq := h2.d13_eq.trans h1.d13_eq
  d14_eq := h2.d14_eq.trans h1.d14_eq
  d15_eq := h2.d15_eq.trans h1.d15_eq

end CalleeSavedPreserved

/-- Platform AArch64 ABI flavor governing platform register `X18`:
    - `sysv`: Standard Linux/ELF AAPCS64 where `X18` is caller-saved (free scratch register).
    - `fixedX18`: Platform-reserved `X18` (`-Zfixed-x18` / `-ffixed-x18`, used by Darwin,
      Fuchsia, Windows, Android SCS, and bare-metal/kernel targets) where callees must preserve
      `X18` (`post.x18 = pre.x18`) alongside `X19..X29`, `SP`, and `D8..D15`. -/
inductive AbiFlavor where
  | sysv
  | fixedX18
  deriving DecidableEq, Repr, Inhabited, BEq

/-- Flavor-parameterized AAPCS64 callee-saved register preservation:
    - Under `.sysv` (default): definitionally identical to `CalleeSavedPreserved pre post`.
    - Under `.fixedX18`: `CalleeSavedPreserved pre post ∧ post.x18 = pre.x18`. -/
abbrev CalleeSavedPreservedFor (flavor : AbiFlavor) (pre post : MachineRegs) : Prop :=
  match flavor with
  | .sysv => CalleeSavedPreserved pre post
  | .fixedX18 => CalleeSavedPreserved pre post ∧ post.x18 = pre.x18

namespace CalleeSavedPreservedFor

@[refl]
theorem refl (flavor : AbiFlavor) (rb : MachineRegs) : CalleeSavedPreservedFor flavor rb rb := by
  cases flavor with
  | sysv => exact CalleeSavedPreserved.refl rb
  | fixedX18 => exact ⟨CalleeSavedPreserved.refl rb, rfl⟩

theorem trans {flavor : AbiFlavor} {a b c : MachineRegs}
    (h1 : CalleeSavedPreservedFor flavor a b) (h2 : CalleeSavedPreservedFor flavor b c) :
    CalleeSavedPreservedFor flavor a c := by
  cases flavor with
  | sysv => exact CalleeSavedPreserved.trans h1 h2
  | fixedX18 => exact ⟨CalleeSavedPreserved.trans h1.1 h2.1, h2.2.trans h1.2⟩

/-- Forget any platform-specific register preservation (`X18`) to obtain core `CalleeSavedPreserved`. -/
theorem toSysv {flavor : AbiFlavor} {a b : MachineRegs}
    (h : CalleeSavedPreservedFor flavor a b) : CalleeSavedPreserved a b := by
  cases flavor with
  | sysv => exact h
  | fixedX18 => exact h.1

/-- Extract `X18` preservation from a `.fixedX18` callee-saved preservation proof. -/
theorem x18_eq {a b : MachineRegs} (h : CalleeSavedPreservedFor .fixedX18 a b) :
    b.x18 = a.x18 :=
  h.2

/-- Construct a `.fixedX18` callee-saved preservation proof from core preservation plus `x18` equality. -/
theorem of_fixedX18 {a b : MachineRegs}
    (hcs : CalleeSavedPreserved a b) (hx18 : b.x18 = a.x18 := by rfl) :
    CalleeSavedPreservedFor .fixedX18 a b :=
  ⟨hcs, hx18⟩

end CalleeSavedPreservedFor

end Carbon
