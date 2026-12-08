/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA.Memory
public import Arm64.Trusted.ISA.State
public import Arm64.Trusted.ISA.Semantics

/-!
# Ground Byte-Granular Separation Logic (`Specs.Dsl.SepLogic`)

- **Role:** Opt-in library specification vocabulary (`Lib::Specs`, `Role::Spec`, `0` `ProofLib` /
  `Iris` imports, `0` theorems). Isolated via `LIBRARY_SPEC_MODULES` so whole-process campaigns
  never pull these definitions into their trusted closure.
- **Purpose:** Defines byte-granular partial heaps (`Heap`, `HeapCell`, `GhostName`), ground
  separation-logic assertions (`SepProp : Type`, backed by `Heap → Prop`), connectives (`⊨`, `⊢`,
  `|==>`, `⌜φ⌝`, `∗`, `-∗`, `∃∗`), multi-width points-to assertions (`↦₈`, `↦₁₆`, `↦₃₂`, `↦₆₄`,
  `↦₁₂₈`, `↦ₛ`, `↦₆₄*`, read-only `↦₈ᵣ`/`↦ᵣ`, `PROT_NONE` `↦₈ₙ`, lazy-free `↦₈ₗ`), regions
  (`InRegion`, `memRegion`), and downward stack frames (`stackFrameAt`, `stackFrame`).
- **Scoping:** All notations are `scoped` inside `namespace Specs.Dsl` so downstream proof modules
  importing both `Specs.Dsl` and `ProofLib` experience zero notation collisions with `Carbon`.
-/

set_option autoImplicit false

@[expose] public section

namespace Specs.Dsl

open Arm64

/-! ## Memory Regions -/

/-- `a` lies in the `len`-byte region `[base, base + len)` (wrapping modulo `2^64`). -/
def InRegion (base : BitVec 64) (len : Nat) (a : BitVec 64) : Prop :=
  (a - base).toNat < len

instance instDecidableInRegion (base : BitVec 64) (len : Nat) (a : BitVec 64) :
    Decidable (InRegion base len a) :=
  inferInstanceAs (Decidable ((a - base).toNat < len))

/-! ## Partial Byte-Granular Heaps (`Heap`) -/

/-- Identifier for a ghost resource instance. -/
abbrev GhostName : Type := Nat

/-- A cell in a partial byte-granular heap: exclusive read-write (`rw`), duplicable read-only
    (`ro`), exclusive inaccessible `PROT_NONE` (`protNone`), or exclusive lazy-free read-write
    (`lazy`, produced by `MADV_FREE`). -/
inductive HeapCell where
  | rw (b : BitVec 8)
  | ro (b : BitVec 8)
  | protNone
  | lazy
  deriving DecidableEq, Repr, Inhabited

/-- A partial byte-granular heap mapping 64-bit addresses to optional physical heap cells (`phys`),
    together with ghost authoritative map entries (`auth`) and ghost fragment entries (`frag`)
    indexed by `GhostName`. -/
structure Heap where
  phys : BitVec 64 → Option HeapCell := fun _ => none
  auth : GhostName → Option (Nat → Option (List (BitVec 8))) := fun _ => none
  frag : GhostName → Nat → Option (List (BitVec 8)) := fun _ _ => none

namespace Heap

/-- The empty partial heap. -/
def empty : Heap := {}

instance : Inhabited Heap := ⟨empty⟩

/-- Singleton partial heap mapping address `a` to exclusive read-write byte `v`. -/
def singleton (a : BitVec 64) (v : BitVec 8) : Heap where
  phys := fun x => if x == a then some (.rw v) else none

/-- Singleton partial heap mapping address `a` to duplicable read-only byte `v`. -/
def singletonRO (a : BitVec 64) (v : BitVec 8) : Heap where
  phys := fun x => if x == a then some (.ro v) else none

/-- Singleton partial heap mapping address `a` to exclusive `PROT_NONE`. -/
def singletonProtNone (a : BitVec 64) : Heap where
  phys := fun x => if x == a then some .protNone else none

/-- Singleton partial heap mapping address `a` to exclusive lazy-free read-write byte. -/
def singletonLazy (a : BitVec 64) : Heap where
  phys := fun x => if x == a then some .lazy else none

/-- Two partial heaps are disjoint when their physical domains are disjoint except for agreeing
    read-only bytes (`.ro b`), and their ghost `auth`/`frag` domains are disjoint and mutually
    consistent. -/
def Disjoint (h₁ h₂ : Heap) : Prop :=
  (∀ a, h₁.phys a = none ∨ h₂.phys a = none ∨
    ∃ b, h₁.phys a = some (.ro b) ∧ h₂.phys a = some (.ro b)) ∧
  (∀ γ, h₁.auth γ = none ∨ h₂.auth γ = none) ∧
  (∀ γ k, h₁.frag γ k = none ∨ h₂.frag γ k = none) ∧
  (∀ γ m k v,
    ((h₁.auth γ = some m ∧ h₂.frag γ k = some v) ∨
     (h₂.auth γ = some m ∧ h₁.frag γ k = some v)) → m k = some v)

/-- Left-biased union of two partial heaps (commutative when `h₁.Disjoint h₂`). -/
def union (h₁ h₂ : Heap) : Heap where
  phys a :=
    match h₁.phys a with
    | some b => some b
    | none   => h₂.phys a
  auth γ :=
    match h₁.auth γ with
    | some m => some m
    | none   => h₂.auth γ
  frag γ k :=
    match h₁.frag γ k with
    | some v => some v
    | none   => h₂.frag γ k

/-- Ghost-state validity of a partial heap: finitely many ghost names `γ` and fragment keys `k`
    are populated, and every fragment agrees with any co-located authoritative map. -/
def GhostValid (h : Heap) : Prop :=
  (∃ bound : Nat, ∀ γ, bound ≤ γ → h.auth γ = none ∧ ∀ k, h.frag γ k = none) ∧
  (∀ γ, ∃ boundK : Nat, ∀ k, boundK ≤ k → h.frag γ k = none) ∧
  (∀ γ m k v, h.auth γ = some m → h.frag γ k = some v → m k = some v)

/-- A partial heap `h` matches total memory `m` when every physical cell in `h.phys` agrees with
    `m.{read8, perm, metaReadable}` and `h.GhostValid` holds. -/
def Matches {V : Type} [VmMeta V] (h : Heap) (m : Mem V) : Prop :=
  (∀ a c, h.phys a = some c →
    match c with
    | .rw b => m.read8 a = b ∧ m.perm a = some Perm.rw ∧ m.metaReadable a = true
    | .ro b => m.read8 a = b ∧ (m.perm a).r = true ∧ m.metaReadable a = true
    | .protNone => m.perm a = some Perm.protNone ∧ m.metaReadable a = true
    | .lazy => m.perm a = some Perm.rw) ∧
  h.GhostValid

end Heap

/-- Partial heap owning `[base, base + len)` read-write with byte values taken from `m`. -/
def regionHeap {V : Type} (base : BitVec 64) (len : Nat) (m : Mem V) : Heap :=
  { phys := fun a => if InRegion base len a then some (.rw (m.read8 a)) else none }

/-! ## Separation Logic Assertions (`SepProp`) -/

/-- Ground separation-logic assertion over partial byte-granular heaps (`Heap → Prop`). -/
@[ext]
structure SepProp where
  /-- Backing predicate over partial heaps `Heap`. -/
  holds : Heap → Prop

namespace SepProp

/-- Memory `m` satisfies assertion `P` (`m ⊨ P`) when some sub-heap `h` satisfies `P.holds h`
    and matches `m`. -/
def Satisfies {V : Type} [VmMeta V] (P : SepProp) (m : Mem V) : Prop :=
  ∃ h : Heap, P.holds h ∧ h.Matches m

/-- Semantic entailment between separation-logic assertions (`P ⊢ Q`). -/
def Entails (P Q : SepProp) : Prop :=
  ∀ h : Heap, P.holds h → Q.holds h

/-- Frame-preserving update modality (`|==> P`). -/
@[inline] def bupd (P : SepProp) : SepProp :=
  ⟨fun h => ∀ (V : Type) [VmMeta V] (m : Mem V) (hf : Heap),
    h.Disjoint hf → (h.union hf).Matches m →
    ∃ h' : Heap, P.holds h' ∧ h'.Disjoint hf ∧ (h'.union hf).Matches m⟩

/-- The empty heap assertion. -/
@[inline] def emp : SepProp := ⟨fun h => h = Heap.empty⟩

/-- `SepProp` that holds on every heap. -/
@[inline] def anyHeap : SepProp := ⟨fun _ => True⟩

/-- Pure proposition lifted into `SepProp` (`⌜φ⌝`). -/
@[inline] def pure (φ : Prop) : SepProp := ⟨fun h => h = Heap.empty ∧ φ⟩

/-- Separating conjunction (`P ∗ Q`): splits the heap into two disjoint sub-heaps satisfying `P`
    and `Q`. -/
@[inline] def sepConj (P Q : SepProp) : SepProp :=
  ⟨fun h => ∃ h₁ h₂ : Heap, h₁.Disjoint h₂ ∧ h = h₁.union h₂ ∧ P.holds h₁ ∧ Q.holds h₂⟩

/-- Separating implication / magic wand (`P -∗ Q`). -/
@[inline] def sepImp (P Q : SepProp) : SepProp :=
  ⟨fun h₁ => ∀ h₂ : Heap, h₁.Disjoint h₂ → P.holds h₂ → Q.holds (h₁.union h₂)⟩

universe u

/-- Existential quantification in separation logic (`∃∗ x, P x`). -/
@[inline] def sepExists {α : Sort u} (P : α → SepProp) : SepProp :=
  ⟨fun h => ∃ x : α, (P x).holds h⟩

end SepProp

export SepProp (Satisfies Entails bupd emp anyHeap sepConj sepImp sepExists)

scoped notation:50 m:50 " ⊨ " P:51 => Specs.Dsl.SepProp.Satisfies P m
scoped infix:50 " ⊢ " => Specs.Dsl.SepProp.Entails
scoped prefix:58 "|==> " => Specs.Dsl.SepProp.bupd
scoped notation "⌜" φ "⌝" => Specs.Dsl.SepProp.pure φ
scoped infixr:60 " ∗ " => Specs.Dsl.SepProp.sepConj
scoped infixr:55 " -∗ " => Specs.Dsl.SepProp.sepImp
scoped notation:65 "∃∗ " x ", " P => Specs.Dsl.SepProp.sepExists (fun x => P)
scoped notation:65 "∃∗ " x " : " α ", " P => Specs.Dsl.SepProp.sepExists (fun (x : α) => P)

/-! ## Points-To Assertions, Regions, and Stack Frames -/

/-- Single-byte exclusive read-write points-to assertion (`a ↦₈ v`). -/
@[inline] def pointsTo8 (a : BitVec 64) (v : BitVec 8) : SepProp :=
  ⟨fun h => h = Heap.singleton a v⟩

/-- Contiguous byte-list exclusive read-write points-to assertion (`a ↦ₛ bs`). -/
def pointsToBytes (a : BitVec 64) : List (BitVec 8) → SepProp
  | []      => emp
  | b :: bs => pointsTo8 a b ∗ pointsToBytes (a + 1#64) bs

/-- Single-byte read-only points-to assertion (`a ↦₈ᵣ v`): requires `(m.perm a).r = true` and is
    duplicable. -/
@[inline] def pointsTo8RO (a : BitVec 64) (v : BitVec 8) : SepProp :=
  ⟨fun h => h = Heap.singletonRO a v⟩

/-- Contiguous byte-list read-only points-to assertion (`a ↦ᵣ bs`). -/
def pointsToBytesRO (a : BitVec 64) : List (BitVec 8) → SepProp
  | []      => emp
  | b :: bs => pointsTo8RO a b ∗ pointsToBytesRO (a + 1#64) bs

/-- Single-byte `PROT_NONE` points-to assertion (`a ↦₈ₙ`). -/
@[inline] def pointsTo8ProtNone (a : BitVec 64) : SepProp :=
  ⟨fun h => h = Heap.singletonProtNone a⟩

/-- Single-byte lazy-free read-write points-to assertion (`a ↦₈ₗ`). -/
@[inline] def pointsTo8Lazy (a : BitVec 64) : SepProp :=
  ⟨fun h => h = Heap.singletonLazy a⟩

/-- Separation-logic assertion owning `[base, base + len)` read-write matching memory `m`. -/
@[inline] def regionBlock {V : Type} (base : BitVec 64) (len : Nat) (m : Mem V) : SepProp :=
  ⟨fun h => h = regionHeap base len m⟩

/-- Separation-logic assertion owning `[base, base + len)` read-write with existential contents. -/
@[inline] def memRegion (base : BitVec 64) (len : Nat) : SepProp :=
  ∃∗ m : Mem Unit, regionBlock base len m

/-- 16-bit little-endian points-to assertion (`a ↦₁₆ v`). -/
def pointsTo16 (a : BitVec 64) (v : BitVec 16) : SepProp :=
  pointsTo8 (a + 0#64) (v.extractLsb' 0 8) ∗
  pointsTo8 (a + 1#64) (v.extractLsb' 8 8)

/-- 32-bit little-endian points-to assertion (`a ↦₃₂ v`). -/
def pointsTo32 (a : BitVec 64) (v : BitVec 32) : SepProp :=
  pointsTo8 (a + 0#64) (v.extractLsb' 0 8) ∗
  pointsTo8 (a + 1#64) (v.extractLsb' 8 8) ∗
  pointsTo8 (a + 2#64) (v.extractLsb' 16 8) ∗
  pointsTo8 (a + 3#64) (v.extractLsb' 24 8)

/-- 64-bit little-endian points-to assertion (`a ↦₆₄ v`). -/
def pointsTo64 (a : BitVec 64) (v : BitVec 64) : SepProp :=
  pointsTo8 (a + 0#64) (v.extractLsb' 0 8) ∗
  pointsTo8 (a + 1#64) (v.extractLsb' 8 8) ∗
  pointsTo8 (a + 2#64) (v.extractLsb' 16 8) ∗
  pointsTo8 (a + 3#64) (v.extractLsb' 24 8) ∗
  pointsTo8 (a + 4#64) (v.extractLsb' 32 8) ∗
  pointsTo8 (a + 5#64) (v.extractLsb' 40 8) ∗
  pointsTo8 (a + 6#64) (v.extractLsb' 48 8) ∗
  pointsTo8 (a + 7#64) (v.extractLsb' 56 8)

/-- 128-bit little-endian points-to assertion (`a ↦₁₂₈ v`). -/
def pointsTo128 (a : BitVec 64) (v : BitVec 128) : SepProp :=
  pointsTo64 a (v.extractLsb' 0 64) ∗
  pointsTo64 (a + 8#64) (v.extractLsb' 64 64)

/-- 16-bit little-endian read-only points-to assertion (`a ↦₁₆ᵣ v`). -/
def pointsTo16RO (a : BitVec 64) (v : BitVec 16) : SepProp :=
  pointsTo8RO (a + 0#64) (v.extractLsb' 0 8) ∗
  pointsTo8RO (a + 1#64) (v.extractLsb' 8 8)

/-- 32-bit little-endian read-only points-to assertion (`a ↦₃₂ᵣ v`). -/
def pointsTo32RO (a : BitVec 64) (v : BitVec 32) : SepProp :=
  pointsTo8RO (a + 0#64) (v.extractLsb' 0 8) ∗
  pointsTo8RO (a + 1#64) (v.extractLsb' 8 8) ∗
  pointsTo8RO (a + 2#64) (v.extractLsb' 16 8) ∗
  pointsTo8RO (a + 3#64) (v.extractLsb' 24 8)

/-- 64-bit little-endian read-only points-to assertion (`a ↦₆₄ᵣ v`). -/
def pointsTo64RO (a : BitVec 64) (v : BitVec 64) : SepProp :=
  pointsTo8RO (a + 0#64) (v.extractLsb' 0 8) ∗
  pointsTo8RO (a + 1#64) (v.extractLsb' 8 8) ∗
  pointsTo8RO (a + 2#64) (v.extractLsb' 16 8) ∗
  pointsTo8RO (a + 3#64) (v.extractLsb' 24 8) ∗
  pointsTo8RO (a + 4#64) (v.extractLsb' 32 8) ∗
  pointsTo8RO (a + 5#64) (v.extractLsb' 40 8) ∗
  pointsTo8RO (a + 6#64) (v.extractLsb' 48 8) ∗
  pointsTo8RO (a + 7#64) (v.extractLsb' 56 8)

/-- Contiguous 64-bit little-endian word-array points-to assertion (`a ↦₆₄* ws`). -/
def pointsToWords64 (a : BitVec 64) : List (BitVec 64) → SepProp
  | []      => emp
  | w :: ws => pointsTo64 a w ∗ pointsToWords64 (a + 8#64) ws

scoped infix:65 " ↦₈ " => Specs.Dsl.pointsTo8
scoped infix:65 " ↦₁₆ " => Specs.Dsl.pointsTo16
scoped infix:65 " ↦₃₂ " => Specs.Dsl.pointsTo32
scoped infix:65 " ↦₆₄ " => Specs.Dsl.pointsTo64
scoped infix:65 " ↦₁₂₈ " => Specs.Dsl.pointsTo128
scoped infix:65 " ↦ₛ " => Specs.Dsl.pointsToBytes
scoped infix:65 " ↦₆₄* " => Specs.Dsl.pointsToWords64
scoped infix:65 " ↦₈ᵣ " => Specs.Dsl.pointsTo8RO
scoped infix:65 " ↦₁₆ᵣ " => Specs.Dsl.pointsTo16RO
scoped infix:65 " ↦₃₂ᵣ " => Specs.Dsl.pointsTo32RO
scoped infix:65 " ↦₆₄ᵣ " => Specs.Dsl.pointsTo64RO
scoped infix:65 " ↦ᵣ " => Specs.Dsl.pointsToBytesRO
scoped postfix:65 " ↦₈ₙ" => Specs.Dsl.pointsTo8ProtNone
scoped postfix:65 " ↦₈ₗ" => Specs.Dsl.pointsTo8Lazy

/-- Downward stack frame `[s.sp - len, s.sp)` below `s.sp` with existential contents. -/
abbrev stackFrame {OsExt VmExt : Type} (s : CpuState OsExt VmExt) (len : Nat) : SepProp :=
  memRegion (s.sp - BitVec.ofNat 64 len) len

/-- 16-byte downward stack frame `[sp - 16, sp)` as two existential 64-bit slots. -/
def stackFrame16At (sp : BitVec 64) : SepProp :=
  ∃∗ v0 : BitVec 64, ∃∗ v1 : BitVec 64,
    ((sp - 16#64) ↦₆₄ v0) ∗ ((sp - 8#64) ↦₆₄ v1)

/-- 16-byte downward stack frame `[s.sp - 16, s.sp)`. -/
abbrev stackFrame16 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) : SepProp :=
  stackFrame16At s.sp

/-- 32-byte downward stack frame `[sp - 32, sp)` as four existential 64-bit slots. -/
def stackFrame32At (sp : BitVec 64) : SepProp :=
  ∃∗ v0 : BitVec 64, ∃∗ v1 : BitVec 64, ∃∗ v2 : BitVec 64, ∃∗ v3 : BitVec 64,
    ((sp - 32#64) ↦₆₄ v0) ∗ ((sp - 24#64) ↦₆₄ v1) ∗
    ((sp - 16#64) ↦₆₄ v2) ∗ ((sp - 8#64) ↦₆₄ v3)

/-- 32-byte downward stack frame `[s.sp - 32, s.sp)`. -/
abbrev stackFrame32 {OsExt VmExt : Type} (s : CpuState OsExt VmExt) : SepProp :=
  stackFrame32At s.sp

/-- Prepend `n` downward 8-byte stack slots ending at `sp - k * 8` with existential quantifiers
    in prenex position. -/
def stackFrameSlotsCont (sp : BitVec 64) (k : Nat) : Nat → (SepProp → SepProp) → SepProp
  | 0, cont => cont emp
  | 1, cont =>
    ∃∗ v : BitVec 64, cont ((sp - BitVec.ofNat 64 ((k + 1) * 8)) ↦₆₄ v)
  | n + 2, cont =>
    ∃∗ v : BitVec 64,
      stackFrameSlotsCont sp k (n + 1)
        (fun rest => cont (((sp - BitVec.ofNat 64 ((k + n + 2) * 8)) ↦₆₄ v) ∗ rest))

/-- Existentially quantified 8-byte stack slots for `n` downward slots ending at `sp - k * 8`. -/
def stackFrameSlotsFrom (sp : BitVec 64) (k n : Nat) : SepProp :=
  stackFrameSlotsCont sp k n (fun P => P)

/-- Separation-logic assertion for an `n`-byte downward stack frame (`[sp - n, sp)`):
    `emp` when `n = 0`, `n / 8` existential 64-bit slots when `n % 8 = 0`, and
    `memRegion (sp - BitVec.ofNat 64 n) n` otherwise. -/
def stackFrameAt (sp : BitVec 64) (n : Nat) : SepProp :=
  if n == 0 then emp
  else if n % 8 == 0 then stackFrameSlotsFrom sp 0 (n / 8)
  else memRegion (sp - BitVec.ofNat 64 n) n

end Specs.Dsl
