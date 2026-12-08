/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic

/-!
# Compositional Heap Allocator Interface (`ProofLib.Specs.Allocator`)

- **Layer / Role**: Untrusted reusable C/Rust specification interface (`ProofLib.Specs`, zero `Iris` imports).
- **Purpose**: Defines the existential AAPCS64 heap-allocator contract `AllocIface` (together with
  `mallocAbiSpec`, `freeAbiSpec`, `freeNullAbiSpec`, `freeBlockAbiSpec`, and `callocAbiSpec`)
  decoupling heap-using C/Rust libraries from any concrete allocator implementation:
  - `Ctx`: persistent code/read-only-data assertion (`[SepPersistent Ctx]`),
  - `HeapInv`: exclusive allocator state threaded across `malloc` / `free` / `calloc`,
  - `AllocBlock ptr cap`: per-allocation metadata token authorizing `free(ptr)` once the caller
    returns `ptsToUninit ptr cap` (or initialized `ptsTo` bytes via `reclaim_ptsTo` /
    `reclaim_vec_prefix`).
-/

public section

namespace Carbon.Specs

/-! ## Standalone AAPCS64 Allocator `AbiSpec` Contracts -/

/-- AAPCS64 `malloc(size_t n)` contract (`n = rb.x0.toNat`, result pointer in `rb'.x0`):
    either returns `0#64` preserving `heapInv`, or returns a 16-byte-aligned non-null pointer
    `ptr` with no 64-bit address wraparound (`ptr.toNat + n ≤ 2 ^ 64`), fresh writable bytes
    `ptsToUninit ptr n`, and deallocation token `allocBlock ptr n`. -/
@[expose] def mallocAbiSpec (heapInv : SepProp)
    (allocBlock : BitVec 64 → Nat → SepProp) (stackNeed : Nat := 0) : AbiSpec where
  stackNeed := stackNeed
  pre := fun _rb => heapInv
  post := fun rb rb' =>
    let n := rb.x0.toNat
    let ptr := rb'.x0
    (⌜ptr = 0#64⌝ ∗ heapInv) ∨ₛ
    (⌜ptr ≠ 0#64 ∧ ptr.toNat % 16 = 0 ∧ ptr.toNat + n ≤ 2 ^ 64⌝ ∗
      ptsToUninit ptr n ∗ allocBlock ptr n ∗ heapInv)

theorem mallocAbiSpec_frameX16 (heapInv : SepProp)
    (allocBlock : BitVec 64 → Nat → SepProp) (stackNeed : Nat := 0) :
    (mallocAbiSpec heapInv allocBlock stackNeed).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem mallocAbiSpec_frameX30 (heapInv : SepProp)
    (allocBlock : BitVec 64 → Nat → SepProp) (stackNeed : Nat := 0) :
    (mallocAbiSpec heapInv allocBlock stackNeed).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-- AAPCS64 `free(void *ptr)` contract (`ptr = rb.x0`):
    `free(0)` is a no-op preserving `heapInv`; `free(ptr)` for `ptr ≠ 0#64` consumes
    `ptsToUninit ptr cap ∗ allocBlock ptr cap` and preserves `heapInv`. -/
@[expose] def freeAbiSpec (heapInv : SepProp)
    (allocBlock : BitVec 64 → Nat → SepProp) (stackNeed : Nat := 0) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb =>
    heapInv ∗
      (⌜rb.x0 = 0#64⌝ ∨ₛ
        ∃ₛ cap, ⌜rb.x0 ≠ 0#64⌝ ∗ ptsToUninit rb.x0 cap ∗ allocBlock rb.x0 cap)
  post := fun _rb _rb' => heapInv

theorem freeAbiSpec_frameX16 (heapInv : SepProp)
    (allocBlock : BitVec 64 → Nat → SepProp) (stackNeed : Nat := 0) :
    (freeAbiSpec heapInv allocBlock stackNeed).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem freeAbiSpec_frameX30 (heapInv : SepProp)
    (allocBlock : BitVec 64 → Nat → SepProp) (stackNeed : Nat := 0) :
    (freeAbiSpec heapInv allocBlock stackNeed).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-- Specialized AAPCS64 `free(NULL)` contract when the caller statically knows `rb.x0 = 0#64`. -/
@[expose] def freeNullAbiSpec (heapInv : SepProp) (stackNeed : Nat := 0) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜rb.x0 = 0#64⌝ ∗ heapInv
  post := fun _rb _rb' => heapInv

theorem freeNullAbiSpec_frameX16 (heapInv : SepProp) (stackNeed : Nat := 0) :
    (freeNullAbiSpec heapInv stackNeed).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem freeNullAbiSpec_frameX30 (heapInv : SepProp) (stackNeed : Nat := 0) :
    (freeNullAbiSpec heapInv stackNeed).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-- Specialized AAPCS64 `free(ptr)` contract for a known non-null allocation `(ptr, cap)`. -/
@[expose] def freeBlockAbiSpec (heapInv : SepProp)
    (allocBlock : BitVec 64 → Nat → SepProp)
    (ptr : BitVec 64) (cap : Nat) (stackNeed : Nat := 0) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb =>
    ⌜rb.x0 = ptr ∧ ptr ≠ 0#64⌝ ∗ ptsToUninit ptr cap ∗ allocBlock ptr cap ∗ heapInv
  post := fun _rb _rb' => heapInv

theorem freeBlockAbiSpec_frameX16 (heapInv : SepProp)
    (allocBlock : BitVec 64 → Nat → SepProp)
    (ptr : BitVec 64) (cap : Nat) (stackNeed : Nat := 0) :
    (freeBlockAbiSpec heapInv allocBlock ptr cap stackNeed).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem freeBlockAbiSpec_frameX30 (heapInv : SepProp)
    (allocBlock : BitVec 64 → Nat → SepProp)
    (ptr : BitVec 64) (cap : Nat) (stackNeed : Nat := 0) :
    (freeBlockAbiSpec heapInv allocBlock ptr cap stackNeed).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-- AAPCS64 `calloc(size_t nmemb, size_t size)` contract (`nmemb = rb.x0.toNat`,
    `size = rb.x1.toNat`, `total = nmemb * size`):
    either returns `0#64` preserving `heapInv` (including on `nmemb * size ≥ 2 ^ 64` overflow),
    or returns a 16-byte-aligned non-null pointer `ptr` with `total < 2 ^ 64`,
    `ptr.toNat + total ≤ 2 ^ 64`, zero-initialized `ptsTo ptr .full (List.replicate total 0#8)`,
    and `allocBlock ptr total`. -/
@[expose] def callocAbiSpec (heapInv : SepProp)
    (allocBlock : BitVec 64 → Nat → SepProp) (stackNeed : Nat := 0) : AbiSpec where
  stackNeed := stackNeed
  pre := fun _rb => heapInv
  post := fun rb rb' =>
    let total := rb.x0.toNat * rb.x1.toNat
    let ptr := rb'.x0
    (⌜ptr = 0#64⌝ ∗ heapInv) ∨ₛ
    (⌜ptr ≠ 0#64 ∧ total < 2 ^ 64 ∧ ptr.toNat % 16 = 0 ∧ ptr.toNat + total ≤ 2 ^ 64⌝ ∗
      ptsTo ptr .full (List.replicate total 0#8) ∗ allocBlock ptr total ∗ heapInv)

theorem callocAbiSpec_frameX16 (heapInv : SepProp)
    (allocBlock : BitVec 64 → Nat → SepProp) (stackNeed : Nat := 0) :
    (callocAbiSpec heapInv allocBlock stackNeed).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem callocAbiSpec_frameX30 (heapInv : SepProp)
    (allocBlock : BitVec 64 → Nat → SepProp) (stackNeed : Nat := 0) :
    (callocAbiSpec heapInv allocBlock stackNeed).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

/-! ## Existential Allocator Interface (`AllocIface`) -/

/-- Compositional existential C/Rust heap-allocator interface bundling persistent code/data context
    `Ctx`, exclusive allocator invariant `HeapInv`, per-block metadata token `AllocBlock`, entry
    addresses `mallocAddr` / `freeAddr`, stack bounds, and `AbiCallOk` proofs. -/
structure AllocIface where
  Ctx : SepProp
  isPers : SepPersistent Ctx := by infer_instance
  HeapInv : SepProp
  AllocBlock : BitVec 64 → Nat → SepProp
  mallocAddr : BitVec 64
  freeAddr : BitVec 64
  mallocStackNeed : Nat := 0
  freeStackNeed : Nat := 0
  malloc_ok : ∀ onExit,
    AbiCallOk onExit mallocAddr Ctx (mallocAbiSpec HeapInv AllocBlock mallocStackNeed)
  free_ok : ∀ onExit,
    AbiCallOk onExit freeAddr Ctx (freeAbiSpec HeapInv AllocBlock freeStackNeed)

attribute [instance] AllocIface.isPers

namespace AllocIface

/-- Shorthand for `a`'s `malloc` `AbiSpec`. -/
@[expose] def mallocSpec (a : AllocIface) : AbiSpec :=
  mallocAbiSpec a.HeapInv a.AllocBlock a.mallocStackNeed

/-- Shorthand for `a`'s `free` `AbiSpec`. -/
@[expose] def freeSpec (a : AllocIface) : AbiSpec :=
  freeAbiSpec a.HeapInv a.AllocBlock a.freeStackNeed

theorem mallocSpec_frameX16 (a : AllocIface) : a.mallocSpec.FrameX16 :=
  mallocAbiSpec_frameX16 a.HeapInv a.AllocBlock a.mallocStackNeed

theorem mallocSpec_frameX30 (a : AllocIface) : a.mallocSpec.FrameX30 :=
  mallocAbiSpec_frameX30 a.HeapInv a.AllocBlock a.mallocStackNeed

theorem freeSpec_frameX16 (a : AllocIface) : a.freeSpec.FrameX16 :=
  freeAbiSpec_frameX16 a.HeapInv a.AllocBlock a.freeStackNeed

theorem freeSpec_frameX30 (a : AllocIface) : a.freeSpec.FrameX30 :=
  freeAbiSpec_frameX30 a.HeapInv a.AllocBlock a.freeStackNeed

/-- Lift `a.malloc_ok` into any larger persistent caller context `ctx ⊢ a.Ctx`. -/
theorem malloc_ok_in_ctx (a : AllocIface) {onExit : Arm64.Process.ProcessOutcome → Prop}
    {ctx : SepProp} (hctx : ctx ⊢ a.Ctx) :
    AbiCallOk onExit a.mallocAddr ctx a.mallocSpec :=
  AbiCallOk.mono_ctx hctx (a.malloc_ok onExit)

/-- Lift `a.free_ok` into any larger persistent caller context `ctx ⊢ a.Ctx`. -/
theorem free_ok_in_ctx (a : AllocIface) {onExit : Arm64.Process.ProcessOutcome → Prop}
    {ctx : SepProp} (hctx : ctx ⊢ a.Ctx) :
    AbiCallOk onExit a.freeAddr ctx a.freeSpec :=
  AbiCallOk.mono_ctx hctx (a.free_ok onExit)

/-- Derived `AbiCallOk` for `free(NULL)` (`rb.x0 = 0#64`) requiring no `AllocBlock`. -/
theorem free_null_ok (a : AllocIface) {onExit : Arm64.Process.ProcessOutcome → Prop}
    {ctx : SepProp} (hctx : ctx ⊢ a.Ctx) :
    AbiCallOk onExit a.freeAddr ctx (freeNullAbiSpec a.HeapInv a.freeStackNeed) := by
  refine AbiCallOk.conseq (spec := a.freeSpec)
    (Nat.le_refl _) ?_ (fun _ _ => Entails.rfl) (a.free_ok_in_ctx hctx)
  intro rb
  apply pure_sepConj_elim_left
  intro hnull
  refine Entails.trans (Entails.of_eq (sepConj_emp a.HeapInv).symm) ?_
  refine sepConj_mono_right a.HeapInv ?_
  exact Entails.trans (pure_intro hnull) (sepOr_intro_left _ _)

/-- Derived `AbiCallOk` for `free(ptr)` on a known non-null block `(ptr, cap)`. -/
theorem free_block_ok (a : AllocIface) {onExit : Arm64.Process.ProcessOutcome → Prop}
    {ctx : SepProp} (ptr : BitVec 64) (cap : Nat) (hctx : ctx ⊢ a.Ctx) :
    AbiCallOk onExit a.freeAddr ctx
      (freeBlockAbiSpec a.HeapInv a.AllocBlock ptr cap a.freeStackNeed) := by
  refine AbiCallOk.conseq (spec := a.freeSpec)
    (Nat.le_refl _) ?_ (fun _ _ => Entails.rfl) (a.free_ok_in_ctx hctx)
  intro rb
  apply pure_sepConj_elim_left
  rintro ⟨rfl, hne⟩
  have hcomm :
      (ptsToUninit rb.x0 cap ∗ a.AllocBlock rb.x0 cap ∗ a.HeapInv) =
        (a.HeapInv ∗ (ptsToUninit rb.x0 cap ∗ a.AllocBlock rb.x0 cap)) := by
    rw [← sepConj_assoc, sepConj_comm]
  refine Entails.trans (Entails.of_eq hcomm) ?_
  refine sepConj_mono_right a.HeapInv ?_
  refine Entails.trans ?_ (sepOr_intro_right _ _)
  refine Entails.trans ?_
    (sepExists_intro
      (fun c => ⌜rb.x0 ≠ 0#64⌝ ∗ ptsToUninit rb.x0 c ∗ a.AllocBlock rb.x0 c) cap)
  exact pure_sepConj_intro_left hne Entails.rfl

/-- Basic update converting an initialized `ptsTo ptr .full bs` block (`bs.length = cap`) back
    into `ptsToUninit ptr cap ∗ a.AllocBlock ptr cap` prior to calling `free`. -/
theorem reclaim_ptsTo (a : AllocIface) {ptr : BitVec 64} {bs : List (BitVec 8)} {cap : Nat}
    (hlen : bs.length = cap) :
    (ptsTo ptr .full bs ∗ a.AllocBlock ptr cap) ⊢
      |==> (ptsToUninit ptr cap ∗ a.AllocBlock ptr cap) := by
  subst hlen
  exact Entails.trans
    (sepConj_mono_left (a.AllocBlock ptr bs.length) (ptsTo_uninit_of_full ptr bs))
    (bupd_frame_r (ptsToUninit ptr bs.length) (a.AllocBlock ptr bs.length))

/-- Basic update converting a partially initialized buffer (`Vec` layout: `bs.length ≤ cap`
    initialized prefix plus `cap - bs.length` uninitialized tail) back into
    `ptsToUninit ptr cap ∗ a.AllocBlock ptr cap` prior to calling `free`. -/
theorem reclaim_vec_prefix (a : AllocIface) {ptr : BitVec 64} {bs : List (BitVec 8)} {cap : Nat}
    (hle : bs.length ≤ cap) (hbound : cap ≤ 2 ^ 64) :
    (ptsTo ptr .full bs ∗
      ptsToUninit (ptr + BitVec.ofNat 64 bs.length) (cap - bs.length) ∗
      a.AllocBlock ptr cap) ⊢
      |==> (ptsToUninit ptr cap ∗ a.AllocBlock ptr cap) := by
  have h1 :
      (ptsTo ptr .full bs ∗
        (ptsToUninit (ptr + BitVec.ofNat 64 bs.length) (cap - bs.length) ∗
          a.AllocBlock ptr cap)) ⊢
      |==> (ptsToUninit ptr bs.length ∗
        (ptsToUninit (ptr + BitVec.ofNat 64 bs.length) (cap - bs.length) ∗
          a.AllocBlock ptr cap)) :=
    Entails.trans
      (sepConj_mono_left _ (ptsTo_uninit_of_full ptr bs))
      (bupd_frame_r (ptsToUninit ptr bs.length) _)
  refine Entails.trans h1 (bupd_mono ?_)
  rw [← sepConj_assoc]
  have hadd_le : bs.length + (cap - bs.length) ≤ 2 ^ 64 := by omega
  rw [← ptsToUninit_add hadd_le]
  have heq : bs.length + (cap - bs.length) = cap := by omega
  rw [heq]
  exact Entails.rfl

end AllocIface

end Carbon.Specs

end
