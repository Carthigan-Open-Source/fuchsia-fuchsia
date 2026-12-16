# `ProofLib/Specs`: Reusable Existential Subsystem Interfaces

[`Allocator.lean`](Allocator.lean) (`namespace Carbon.Specs`, re-exported by `public import ProofLib`) defines the standard AAPCS64 heap-allocator `AbiSpec` contracts and the existential `AllocIface` bundle so heap-using C and Rust libraries verify once against an abstract allocator without depending on any concrete allocator implementation.

---

## 1. Standalone Allocator `AbiSpec` Contracts (`open Carbon.Specs`)

Every contract below is `@[expose]` and paired with `*_frameX16` and `*_frameX30` theorems:

| Contract | Inputs | Postcondition (`rb'.x0 = ptr`) |
|---|---|---|
| `mallocAbiSpec heapInv allocBlock stackNeed` | `n := rb.x0.toNat`, `heapInv` | `(⌜ptr = 0#64⌝ ∗ heapInv) ∨ₛ (⌜ptr ≠ 0#64 ∧ ptr.toNat % 16 = 0 ∧ ptr.toNat + n ≤ 2^64⌝ ∗ ptsToUninit ptr n ∗ allocBlock ptr n ∗ heapInv)` |
| `freeAbiSpec heapInv allocBlock stackNeed` | `heapInv ∗ (⌜rb.x0 = 0#64⌝ ∨ₛ ∃ₛ cap, ⌜rb.x0 ≠ 0#64⌝ ∗ ptsToUninit rb.x0 cap ∗ allocBlock rb.x0 cap)` | `heapInv` |
| `freeNullAbiSpec heapInv stackNeed` | `⌜rb.x0 = 0#64⌝ ∗ heapInv` | `heapInv` |
| `freeBlockAbiSpec heapInv allocBlock ptr cap stackNeed` | `⌜rb.x0 = ptr ∧ ptr ≠ 0#64⌝ ∗ ptsToUninit ptr cap ∗ allocBlock ptr cap ∗ heapInv` | `heapInv` |
| `callocAbiSpec heapInv allocBlock stackNeed` | `total := rb.x0.toNat * rb.x1.toNat`, `heapInv` | `(⌜ptr = 0#64⌝ ∗ heapInv) ∨ₛ (⌜ptr ≠ 0#64 ∧ total < 2^64 ∧ ptr.toNat % 16 = 0 ∧ ptr.toNat + total ≤ 2^64⌝ ∗ ptsTo ptr .full (List.replicate total 0#8) ∗ allocBlock ptr total ∗ heapInv)` |

---

## 2. Existential `AllocIface` & Caller Helpers

```lean
structure AllocIface where
  Ctx             : SepProp
  isPers          : SepPersistent Ctx := by infer_instance
  HeapInv         : SepProp
  AllocBlock      : BitVec 64 → Nat → SepProp
  mallocAddr      : BitVec 64
  freeAddr        : BitVec 64
  mallocStackNeed : Nat := 0
  freeStackNeed   : Nat := 0
  malloc_ok       : ∀ onExit, AbiCallOk onExit mallocAddr Ctx (mallocAbiSpec HeapInv AllocBlock mallocStackNeed)
  free_ok         : ∀ onExit, AbiCallOk onExit freeAddr   Ctx (freeAbiSpec   HeapInv AllocBlock freeStackNeed)
```

| Helper (`Carbon.Specs.AllocIface.*`) | Purpose |
|---|---|
| `a.mallocSpec` / `a.freeSpec` (`_frameX16`, `_frameX30`) | Shorthands for `mallocAbiSpec` / `freeAbiSpec` instantiated with `a`'s fields |
| `a.malloc_ok_in_ctx hctx` / `a.free_ok_in_ctx hctx` | Lift `a.malloc_ok` / `a.free_ok` into any larger persistent caller context `hctx : ctx ⊢ a.Ctx` |
| `a.free_null_ok hctx` | Specialized `AbiCallOk` for `free(NULL)` requiring no `AllocBlock` |
| `a.free_block_ok ptr cap hctx` | Specialized `AbiCallOk` for a statically known non-null `(ptr, cap)` block |
| `a.reclaim_ptsTo hlen` | `ptsTo ptr .full bs ∗ a.AllocBlock ptr cap ⊢ \|==> ptsToUninit ptr cap ∗ a.AllocBlock ptr cap` (`bs.length = cap`) |
| `a.reclaim_vec_prefix hle hbound` | Reclaims a `Vec`-style initialized prefix `ptsTo ptr .full bs` + uninitialized tail `ptsToUninit (ptr + bs.length) (cap - bs.length)` into `ptsToUninit ptr cap ∗ a.AllocBlock ptr cap` |

---

## 3. Canonical Usage Pattern (`open Carbon.Specs`)

```lean
open Arm64 Arm64.Process Carbon Carbon.ObjLink Carbon.Specs

theorem my_widget_ok (alloc : AllocIface) (hctx : ctx ⊢ alloc.Ctx) ... : ... := by
  -- 1. Call `malloc` and split OOM (`ptr = 0#64`) vs. success (`ptr ≠ 0#64`):
  sym_call (alloc.malloc_ok_in_ctx hctx)
  sym_split_or
  · -- OOM branch (`ptr = 0#64`)
    ...
  · -- Success branch (`ptsToUninit ptr n ∗ alloc.AllocBlock ptr n ∗ alloc.HeapInv`)
    ...
    -- 2. Before `free(ptr)`, reclaim initialized bytes back to `ptsToUninit`:
    sym_bupd (alloc.reclaim_ptsTo hlen)
    sym_call (alloc.free_block_ok ptr n hctx)
```
