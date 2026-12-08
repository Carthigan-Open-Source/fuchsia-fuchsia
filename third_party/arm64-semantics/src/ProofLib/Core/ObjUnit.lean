/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Object.Types
public import ProofLib.Object.ElfSlice
public import ProofLib.BV.Decode
public import ProofLib.Logic
import ProofLib.Pure.Align
import ProofLib.Pure.Bytes

/-!
# Per-Atom Separation-Logic Predicates & Relocation-Native Steppers (`ProofLib.Core.ObjUnit`)

- **Layer / Role**: Untrusted object-atom separation-logic bridge (`ProofLib.Core`, zero `Iris` imports).
- **Purpose & Key Exports**:
  1. Re-exports `ProofLib.Object.Types`, `ProofLib.Object.ElfSlice`, `ProofLib.BV.Decode`, and
     `ProofLib.Logic` for generated `*Atoms.lean` and `*Placement.lean` modules.
  2. Per-atom and linker-table separation-logic predicates (`CodeAtomLoaded`, `RODataAtomLoaded`,
     `GotSlotFrozen`, `VeneerLoaded`, `RWDataAtomInit`, `BssDataAtomInit`) and `SepPersistent`
     instances.
  3. ELF64 `memPool` realization bridges from `ElfImage.parse` + `ElfImage.loadState` + computable
     `PT_LOAD` slice/relocation checkers.
  4. Relocation- and relaxation-native Hoare step rules (`step_atom_pure_noReloc`,
     `step_atom_adrpAdd`, `step_atom_gotPair`, `step_atom_single_adrp`, `step_atom_single_adrpNc`,
     `step_atom_single_adrpGot`, `step_atom_single_addLo12`, `step_atom_single_gotLdr`,
     `codeAtomLoaded_word_singleReloc`, `veneerLoaded_abiCallOk`, `step_atom_call26`,
     `step_atom_tail_jump26`).
-/

public section

namespace Carbon.ObjLink

open Arm64
open Arm64.Process

/-! ## 1. Placement Target Helpers & Per-Atom Separation-Logic Assertions -/

/-- Effective direct-branch destination at `(atomId, off)` for zero-addend target `tgt`:
    uses the range-extension veneer `pl.veneerAt atomId off` when present, or `pl.targetBase tgt`
    otherwise. -/
@[expose] def LinkPlacement.callTarget (pl : LinkPlacement) (atomId : AtomId) (off : Nat)
    (tgt : TargetRef) : BitVec 64 :=
  (pl.veneerAt atomId off).getD (pl.targetBase tgt)

@[simp] theorem LinkPlacement.callTarget_of_veneerAt_none (pl : LinkPlacement) (atomId : AtomId)
    (off : Nat) (tgt : TargetRef) (h : pl.veneerAt atomId off = none) :
    pl.callTarget atomId off tgt = pl.targetBase tgt := by
  simp [LinkPlacement.callTarget, h]

@[simp] theorem LinkPlacement.callTarget_of_veneerAt_some (pl : LinkPlacement) (atomId : AtomId)
    (off : Nat) (tgt : TargetRef) (v : BitVec 64) (h : pl.veneerAt atomId off = some v) :
    pl.callTarget atomId off tgt = v := by
  simp [LinkPlacement.callTarget, h]

@[simp] theorem LinkPlacement.resolveTarget_zero (pl : LinkPlacement) (tgt : TargetRef) :
    pl.resolveTarget tgt 0 = pl.targetBase tgt := by
  unfold LinkPlacement.resolveTarget
  have hz : BitVec.ofInt 64 0 = 0#64 := rfl
  rw [hz, BitVec.add_zero]

/-- Effective direct-branch destination at `(atomId, off)` for target `tgt` with signed
    `addend`: uses the range-extension veneer `pl.veneerAt atomId off` when present, or
    `pl.resolveTarget tgt addend` otherwise. -/
@[expose] def LinkPlacement.callTargetAddend (pl : LinkPlacement) (atomId : AtomId) (off : Nat)
    (tgt : TargetRef) (addend : Int) : BitVec 64 :=
  (pl.veneerAt atomId off).getD (pl.resolveTarget tgt addend)

@[simp] theorem LinkPlacement.callTargetAddend_zero (pl : LinkPlacement) (atomId : AtomId)
    (off : Nat) (tgt : TargetRef) :
    pl.callTargetAddend atomId off tgt 0 = pl.callTarget atomId off tgt := by
  simp [LinkPlacement.callTargetAddend, LinkPlacement.callTarget]

@[simp] theorem LinkPlacement.callTargetAddend_noVeneer (pl : LinkPlacement) (atomId : AtomId)
    (off : Nat) (tgt : TargetRef) (addend : Int) (h : pl.veneerAt atomId off = none) :
    pl.callTargetAddend atomId off tgt addend = pl.resolveTarget tgt addend := by
  simp [LinkPlacement.callTargetAddend, h]

@[simp] theorem LinkPlacement.callTargetAddend_veneer (pl : LinkPlacement) (atomId : AtomId)
    (off : Nat) (tgt : TargetRef) (addend : Int) (v : BitVec 64)
    (h : pl.veneerAt atomId off = some v) :
    pl.callTargetAddend atomId off tgt addend = v := by
  simp [LinkPlacement.callTargetAddend, h]

@[simp] theorem LinkPlacement.targetBase_atom_zero (pl : LinkPlacement) (id : AtomId) :
    pl.targetBase (.atom id 0) = pl.atomAddr id := by
  simp [LinkPlacement.targetBase]

/-- Persistent executable code-atom ownership at `pl.atomAddr atom.id` realizing all relocations
    (and any `ld.lld` `ADRP+ADD` or GOT relaxations) of `atom` under `pl`. -/
@[expose] def CodeAtomLoaded (atom : CodeAtom) (pl : LinkPlacement) : SepProp :=
  ∃ₛ slice, ⌜codeAtomRealizesSlice atom pl slice = true⌝ ∗ codeAt (pl.atomAddr atom.id) slice

instance instSepPersistentCodeAtomLoaded (atom : CodeAtom) (pl : LinkPlacement) :
    SepPersistent (CodeAtomLoaded atom pl) := by
  unfold CodeAtomLoaded
  infer_instance

/-- Persistent read-only data-atom ownership (`.rodata` / `.data.rel.ro`) at `pl.atomAddr atom.id`
    realizing `atom` under `pl`. -/
@[expose] def RODataAtomLoaded (atom : ObjDataAtom) (pl : LinkPlacement) : SepProp :=
  ∃ₛ slice, ⌜dataAtomRealizesSlice atom pl slice = true⌝ ∗
    ptsTo (pl.atomAddr atom.id) .discarded slice

instance instSepPersistentRODataAtomLoaded (atom : ObjDataAtom) (pl : LinkPlacement) :
    SepPersistent (RODataAtomLoaded atom pl) := by
  unfold RODataAtomLoaded
  infer_instance

/-- Persistent frozen 8-byte GOT slot at `pl.gotSlot tgt` holding little-endian `pl.targetBase tgt`. -/
@[expose] def GotSlotFrozen (pl : LinkPlacement) (tgt : TargetRef) : SepProp :=
  ptsTo (pl.gotSlot tgt) .discarded (Arm64.Obj.bytesLE 8 (pl.targetBase tgt))

instance instSepPersistentGotSlotFrozen (pl : LinkPlacement) (tgt : TargetRef) :
    SepPersistent (GotSlotFrozen pl tgt) := by
  unfold GotSlotFrozen
  infer_instance

/-- Persistent linker range-extension veneer at `veneerAddr` targeting `targetAddr` (either a
    4-byte `B targetAddr` trampoline or a 16-byte `__AArch64AbsLongThunk`). -/
@[expose] def VeneerLoaded (veneerAddr targetAddr : BitVec 64) : SepProp :=
  ∃ₛ slice, ⌜veneerRealizesSlice veneerAddr targetAddr slice = true⌝ ∗ codeAt veneerAddr slice

instance instSepPersistentVeneerLoaded (veneerAddr targetAddr : BitVec 64) :
    SepPersistent (VeneerLoaded veneerAddr targetAddr) := by
  unfold VeneerLoaded
  infer_instance

/-- Exclusive initial writable data-atom ownership (`.data`) at `pl.atomAddr atom.id` realizing
    `atom` under `pl`. -/
@[expose] def RWDataAtomInit (atom : ObjDataAtom) (pl : LinkPlacement) : SepProp :=
  ∃ₛ slice, ⌜dataAtomRealizesSlice atom pl slice = true⌝ ∗
    ptsTo (pl.atomAddr atom.id) .full slice

/-- Exclusive initial zero-initialized `.bss` data-atom ownership at `pl.atomAddr atom.id`. -/
@[expose] def BssDataAtomInit (atom : ObjDataAtom) (pl : LinkPlacement) : SepProp :=
  ptsTo (pl.atomAddr atom.id) .full (List.replicate atom.size 0#8)

/-- `SepNoStop` instance for `CodeAtomLoaded`. -/
instance instSepNoStopCodeAtomLoaded (atom : CodeAtom) (pl : LinkPlacement) :
    SepNoStop (CodeAtomLoaded atom pl) := by
  unfold CodeAtomLoaded; infer_instance

/-- `SepNoStop` instance for `RODataAtomLoaded`. -/
instance instSepNoStopRODataAtomLoaded (atom : ObjDataAtom) (pl : LinkPlacement) :
    SepNoStop (RODataAtomLoaded atom pl) := by
  unfold RODataAtomLoaded; infer_instance

/-- `SepNoStop` instance for `GotSlotFrozen`. -/
instance instSepNoStopGotSlotFrozen (pl : LinkPlacement) (tgt : TargetRef) :
    SepNoStop (GotSlotFrozen pl tgt) := by
  unfold GotSlotFrozen; infer_instance

/-- `SepNoStop` instance for `VeneerLoaded`. -/
instance instSepNoStopVeneerLoaded (veneerAddr targetAddr : BitVec 64) :
    SepNoStop (VeneerLoaded veneerAddr targetAddr) := by
  unfold VeneerLoaded; infer_instance

/-- `SepNoStop` instance for `RWDataAtomInit`. -/
instance instSepNoStopRWDataAtomInit (atom : ObjDataAtom) (pl : LinkPlacement) :
    SepNoStop (RWDataAtomInit atom pl) := by
  unfold RWDataAtomInit; infer_instance

/-- `SepNoStop` instance for `BssDataAtomInit`. -/
instance instSepNoStopBssDataAtomInit (atom : ObjDataAtom) (pl : LinkPlacement) :
    SepNoStop (BssDataAtomInit atom pl) := by
  unfold BssDataAtomInit; infer_instance

/-! ## 2. Subslice Extraction & `memPool` Realization Bridges -/

private theorem addr_add_nat_assoc (base : BitVec 64) (a b : Nat) :
    (base + BitVec.ofNat 64 a) + BitVec.ofNat 64 b = base + BitVec.ofNat 64 (a + b) := by
  rw [BitVec.add_assoc, BitVec.ofNat_add]

/-- Extract a contiguous subslice `codeAt (base + off) ((bs.drop off).take len)` from
    `codeAt base bs` whenever `off + len ≤ bs.length ≤ 2 ^ 64`. -/
theorem codeAt_subslice {base : BitVec 64} {bs : List (BitVec 8)} {off len : Nat}
    (hsub : off + len ≤ bs.length) (hbound : bs.length ≤ 2 ^ 64) :
    codeAt base bs ⊢ codeAt (base + BitVec.ofNat 64 off) ((bs.drop off).take len) := by
  have hsplit := Carbon.Pure.split_slice_three (bs := bs) (off := off) (len := len) hsub
  unfold Carbon.Pure.readSlice at hsplit
  have hlen_take : (bs.take off).length = off := List.length_take_of_le (by omega)
  have hlen_mid : ((bs.drop off).take len).length = len := by
    rw [List.length_take, List.length_drop]; omega
  have hlen_drop : (bs.drop (off + len)).length = bs.length - (off + len) := List.length_drop
  have h12 : (bs.take off ++ (bs.drop off).take len).length +
      (bs.drop (off + len)).length ≤ 2 ^ 64 := by
    rw [List.length_append, hlen_take, hlen_mid, hlen_drop]; omega
  have h1 : (bs.take off).length + ((bs.drop off).take len).length ≤ 2 ^ 64 := by
    rw [hlen_take, hlen_mid]; omega
  have heq : codeAt base bs =
      ((codeAt base (bs.take off) ∗
          codeAt (base + BitVec.ofNat 64 off) ((bs.drop off).take len)) ∗
        codeAt (base + BitVec.ofNat 64 (off + len)) (bs.drop (off + len))) := by
    conv => lhs; rw [hsplit]
    rw [codeAt_append h12, codeAt_append h1, hlen_take]
    simp [List.length_append, hlen_take, hlen_mid]
  exact Entails.trans (Entails.of_eq heq)
    (Entails.trans (sepConj_elim_left _ _) (sepConj_elim_right _ _))

/-- Extract a persistent subslice `ptsTo (base + off) .discarded ((bs.drop off).take len)` from
    `ptsTo base .discarded bs` whenever `off + len ≤ bs.length ≤ 2 ^ 64`. -/
theorem ptsTo_discarded_subslice {base : BitVec 64} {bs : List (BitVec 8)} {off len : Nat}
    (hsub : off + len ≤ bs.length) (hbound : bs.length ≤ 2 ^ 64) :
    ptsTo base .discarded bs ⊢
      ptsTo (base + BitVec.ofNat 64 off) .discarded ((bs.drop off).take len) := by
  have hsplit := Carbon.Pure.split_slice_three (bs := bs) (off := off) (len := len) hsub
  unfold Carbon.Pure.readSlice at hsplit
  have hlen_take : (bs.take off).length = off := List.length_take_of_le (by omega)
  have hlen_mid : ((bs.drop off).take len).length = len := by
    rw [List.length_take, List.length_drop]; omega
  have hlen_drop : (bs.drop (off + len)).length = bs.length - (off + len) := List.length_drop
  have h12 : (bs.take off ++ (bs.drop off).take len).length +
      (bs.drop (off + len)).length ≤ 2 ^ 64 := by
    rw [List.length_append, hlen_take, hlen_mid, hlen_drop]; omega
  have h1 : (bs.take off).length + ((bs.drop off).take len).length ≤ 2 ^ 64 := by
    rw [hlen_take, hlen_mid]; omega
  have heq : ptsTo base .discarded bs =
      ((ptsTo base .discarded (bs.take off) ∗
          ptsTo (base + BitVec.ofNat 64 off) .discarded ((bs.drop off).take len)) ∗
        ptsTo (base + BitVec.ofNat 64 (off + len)) .discarded (bs.drop (off + len))) := by
    conv => lhs; rw [hsplit]
    rw [ptsTo_append h12, ptsTo_append h1, hlen_take]
    simp [List.length_append, hlen_take, hlen_mid]
  exact Entails.trans (Entails.of_eq heq)
    (Entails.trans (sepConj_elim_left _ _) (sepConj_elim_right _ _))

private theorem bv_sub_add_one (a addr : BitVec 64) :
    a - (addr + 1#64) = (a - addr) - 1#64 := by
  have h1 : ((a - addr) - 1#64) + (addr + 1#64) = a := by
    rw [BitVec.add_comm addr 1#64, ← BitVec.add_assoc,
        BitVec.sub_add_cancel, BitVec.sub_add_cancel]
  have h2 := congrArg (· - (addr + 1#64)) h1
  simpa only [BitVec.add_sub_cancel] using h2.symm

private theorem addrRangeDom_zero (addr : BitVec 64) :
    addrRangeDom addr 0 = fun _ => false := by
  funext a
  simp [addrRangeDom]

private theorem addrRangeDom_succ_disjoint (addr : BitVec 64) {n : Nat} (hn : 1 + n ≤ 2 ^ 64)
    (a : BitVec 64) :
    !(addrRangeDom addr 1 a && addrRangeDom (addr + 1#64) n a) = true := by
  unfold addrRangeDom
  rw [bv_sub_add_one]
  generalize a - addr = d
  have hd_lt : d.toNat < 2 ^ 64 := d.isLt
  by_cases hd0 : d.toNat = 0
  · have hd_eq : d = 0#64 := BitVec.eq_of_toNat_eq hd0
    subst hd_eq
    have hsub : (0#64 - 1#64 : BitVec 64).toNat = 2 ^ 64 - 1 := by decide
    rw [hsub]
    simp; omega
  · simp; omega

private theorem addrRangeDom_succ_or (addr : BitVec 64) {n : Nat} (hn : 1 + n ≤ 2 ^ 64) :
    addrRangeDom addr (1 + n) =
      fun a => addrRangeDom addr 1 a || addrRangeDom (addr + 1#64) n a := by
  funext a
  unfold addrRangeDom
  rw [bv_sub_add_one]
  generalize a - addr = d
  have hd_lt : d.toNat < 2 ^ 64 := d.isLt
  by_cases hd0 : d.toNat = 0
  · have hd_eq : d = 0#64 := BitVec.eq_of_toNat_eq hd0
    subst hd_eq
    have hsub : (0#64 - 1#64 : BitVec 64).toNat = 2 ^ 64 - 1 := by decide
    rw [hsub]
    have hnot : ¬ (2 ^ 64 - 1 < n) := by omega
    simp [hnot]; omega
  · have hsub : (d - 1#64).toNat = d.toNat - 1 := by
      rw [BitVec.toNat_sub]
      change (2 ^ 64 - 1 + d.toNat) % 2 ^ 64 = d.toNat - 1
      omega
    rw [hsub]
    have hnot1 : ¬ (d.toNat < 1) := by omega
    by_cases hlt : d.toNat < 1 + n
    · have hlt' : d.toNat - 1 < n := by omega
      simp [hlt, hnot1, hlt']
    · have hlt' : ¬ (d.toNat - 1 < n) := by omega
      simp [hlt, hnot1, hlt']

/-- Convert a read-only (`Perm.ro` or `Perm.rx`) `memPool` range into persistent
    `ptsTo addr .discarded bs` without requiring homogeneous segment permissions across bytes. -/
theorem memPool_range_ro_or_rx (m : Memory) (addr : BitVec 64) (bs : List (BitVec 8))
    (hlen : bs.length ≤ 2 ^ 64)
    (hro : ∀ i (hi : i < bs.length),
      (m.perm (addr + BitVec.ofNat 64 i) = some Perm.ro ∨
        m.perm (addr + BitVec.ofNat 64 i) = some Perm.rx) ∧
      m.isLazyFree (addr + BitVec.ofNat 64 i) = false ∧
      m.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi) :
    memPool m (addrRangeDom addr bs.length) ⊢ ptsTo addr .discarded bs := by
  induction bs generalizing addr with
  | nil =>
    rw [List.length_nil, addrRangeDom_zero, memPool_false, ptsTo_nil]
    exact Entails.rfl
  | cons b rest ih =>
    have hlen' : 1 + rest.length ≤ 2 ^ 64 := by simpa [Nat.add_comm] using hlen
    have hlen_eq : (b :: rest).length = 1 + rest.length := by simp [Nat.add_comm]
    rw [hlen_eq, addrRangeDom_succ_or addr hlen',
        memPool_disjoint m (addrRangeDom_succ_disjoint addr hlen')]
    have hcons_eq : (b :: rest) = [b] ++ rest := rfl
    rw [hcons_eq, ptsTo_append (by simpa using hlen')]
    have h1_bit : BitVec.ofNat 64 ([b] : List (BitVec 8)).length = 1#64 := rfl
    rw [h1_bit]
    refine sepConj_mono ?_ ?_
    · have h0 := hro 0 (by simp)
      rcases h0 with ⟨hperm0 | hperm0, hlazy0, hread0⟩
      · have heq := memPool_range_ro m addr [b] (by simp) (fun i hi => by
          have hi0 : i = 0 := by simp at hi; omega
          subst hi0
          exact ⟨hperm0, hlazy0, hread0⟩)
        exact Entails.of_eq heq
      · have heq := memPool_range_rx m addr [b] (by simp) (fun i hi => by
          have hi0 : i = 0 := by simp at hi; omega
          subst hi0
          exact ⟨hperm0, hlazy0, hread0⟩)
        exact Entails.trans (Entails.of_eq heq) (sepConj_elim_right _ _)
    · refine ih (addr + 1#64) (by omega) (fun i hi => ?_)
      have hi' : i + 1 < (b :: rest).length := by simp; omega
      have hstep := hro (i + 1) hi'
      have haddr : (addr + 1#64) + BitVec.ofNat 64 i = addr + BitVec.ofNat 64 (i + 1) := by
        rw [Nat.add_comm i 1]
        exact addr_add_nat_assoc addr 1 i
      rw [haddr]
      exact ⟨hstep.1, hstep.2.1, by simpa using hstep.2.2⟩

/-- Realize `CodeAtomLoaded atom pl` from `memPool` via the combined `checkPhdrSliceCodeAtom`
    witness checker. -/
theorem CodeAtomLoaded.of_checkPhdrSlice {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat}
    {atom : CodeAtom} {pl : LinkPlacement}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take atom.bytes.length)
    (hcheck : checkPhdrSliceCodeAtom hdrBytes fileOff atom pl slice = true) :
    memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.bytes.length) ⊢
      CodeAtomLoaded atom pl := by
  have hsnd := checkPhdrSliceCodeAtom_sound hparse hload hhdr hslice hcheck
  rcases hsnd with ⟨_, _, _, hlen_eq, hreal, _, _, hpt⟩
  have hbounds := codeAtomRealizesSlice_bounds hreal
  have hlen64 : slice.length ≤ 2 ^ 64 := by omega
  have hpool : memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.bytes.length) =
      (codeAt (pl.atomAddr atom.id) slice ∗ ptsTo (pl.atomAddr atom.id) .discarded slice) := by
    rw [← hlen_eq]
    exact memPool_range_rx s0.mem (pl.atomAddr atom.id) slice hlen64 (fun i hi => by
      have hi' : i < atom.bytes.length := by omega
      exact hpt i hi')
  refine Entails.trans (Entails.of_eq hpool) ?_
  refine Entails.trans (sepConj_elim_left _ _) ?_
  unfold CodeAtomLoaded
  exact Entails.trans (pure_sepConj_intro_left hreal Entails.rfl)
    (sepExists_intro
      (fun sl => ⌜codeAtomRealizesSlice atom pl sl = true⌝ ∗ codeAt (pl.atomAddr atom.id) sl)
      slice)

/-- Realize `CodeAtomLoaded atom pl` from separate `phdrMapsFileSlice ... 5 2 = true` and
    `codeAtomRealizesSlice atom pl slice = true` checks (including atoms using veneers). -/
theorem CodeAtomLoaded.of_phdrAndRealizes {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat}
    {atom : CodeAtom} {pl : LinkPlacement}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take atom.bytes.length)
    (hphdr : phdrMapsFileSlice hdrBytes ePhnum fileOff (pl.atomAddr atom.id)
      atom.bytes.length 5 2 = true)
    (hreal : codeAtomRealizesSlice atom pl slice = true) :
    memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.bytes.length) ⊢
      CodeAtomLoaded atom pl := by
  have hsnd := phdrMapsFileSlice_rx_sound hparse hload hhdr hslice hphdr
  rcases hsnd with ⟨_, hlen_eq, _, hpt⟩
  have hbounds := codeAtomRealizesSlice_bounds hreal
  have hlen64 : slice.length ≤ 2 ^ 64 := by omega
  have hpool : memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.bytes.length) =
      (codeAt (pl.atomAddr atom.id) slice ∗ ptsTo (pl.atomAddr atom.id) .discarded slice) := by
    rw [← hlen_eq]
    exact memPool_range_rx s0.mem (pl.atomAddr atom.id) slice hlen64 (fun i hi => by
      have hi' : i < atom.bytes.length := by omega
      exact hpt i hi')
  refine Entails.trans (Entails.of_eq hpool) ?_
  refine Entails.trans (sepConj_elim_left _ _) ?_
  unfold CodeAtomLoaded
  exact Entails.trans (pure_sepConj_intro_left hreal Entails.rfl)
    (sepExists_intro
      (fun sl => ⌜codeAtomRealizesSlice atom pl sl = true⌝ ∗ codeAt (pl.atomAddr atom.id) sl)
      slice)

/-- Pure entailment realizing `RODataAtomLoaded atom pl` from `memPool` via `checkPhdrSliceRODataAtom`
    (handles both `Perm.ro` and `--no-rosegment` `Perm.rx` segments). -/
theorem RODataAtomLoaded.of_checkPhdrSlice_pure {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat}
    {atom : ObjDataAtom} {pl : LinkPlacement}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take atom.size)
    (hcheck : checkPhdrSliceRODataAtom hdrBytes fileOff atom pl slice = true) :
    memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.size) ⊢
      RODataAtomLoaded atom pl := by
  have hsnd := checkPhdrSliceRODataAtom_sound hparse hload hhdr hslice hcheck
  rcases hsnd with ⟨_, _, _, hlen_eq, hreal, _, hpt⟩
  have hbounds := dataAtomRealizesSlice_bounds hreal
  have hlen64 : slice.length ≤ 2 ^ 64 := by omega
  have hpool : memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.size) ⊢
      ptsTo (pl.atomAddr atom.id) .discarded slice := by
    rw [← hlen_eq]
    exact memPool_range_ro_or_rx s0.mem (pl.atomAddr atom.id) slice hlen64 (fun i hi => by
      have hi' : i < atom.size := by omega
      have h := hpt i hi'
      exact ⟨h.1, h.2.2.1, h.2.2.2⟩)
  refine Entails.trans hpool ?_
  unfold RODataAtomLoaded
  exact Entails.trans (pure_sepConj_intro_left hreal Entails.rfl)
    (sepExists_intro
      (fun sl => ⌜dataAtomRealizesSlice atom pl sl = true⌝ ∗
        ptsTo (pl.atomAddr atom.id) .discarded sl)
      slice)

/-- Basic-update form realizing `|==> RODataAtomLoaded atom pl` from `memPool` via
    `checkPhdrSliceRODataAtom` (uniform with `.data.rel.ro` / RW GOT freezing updates). -/
theorem RODataAtomLoaded.of_checkPhdrSlice {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat}
    {atom : ObjDataAtom} {pl : LinkPlacement}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take atom.size)
    (hcheck : checkPhdrSliceRODataAtom hdrBytes fileOff atom pl slice = true) :
    memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.size) ⊢
      |==> RODataAtomLoaded atom pl :=
  Entails.trans
    (RODataAtomLoaded.of_checkPhdrSlice_pure hparse hload hhdr hslice hcheck)
    (bupd_intro _)

/-- Realize `|==> RODataAtomLoaded atom pl` when `.data.rel.ro` sits in a `PF_R | PF_W` segment
    (`wantFlags = 6, forbidFlags = 1`), freezing `ptsTo .full` via `ptsTo_persist`. -/
theorem RODataAtomLoaded.of_phdrRw_freeze {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat}
    {atom : ObjDataAtom} {pl : LinkPlacement}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take atom.size)
    (hphdr : phdrMapsFileSlice hdrBytes ePhnum fileOff (pl.atomAddr atom.id)
      atom.size 6 1 = true)
    (hreal : dataAtomRealizesSlice atom pl slice = true) :
    memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.size) ⊢
      |==> RODataAtomLoaded atom pl := by
  have hsnd := phdrMapsFileSlice_rw_sound hparse hload hhdr hslice hphdr
  rcases hsnd with ⟨_, hlen_eq, _, hpt⟩
  have hbounds := dataAtomRealizesSlice_bounds hreal
  have hlen64 : slice.length ≤ 2 ^ 64 := by omega
  have hpool : memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.size) =
      ptsTo (pl.atomAddr atom.id) .full slice := by
    rw [← hlen_eq]
    exact memPool_range_rw s0.mem (pl.atomAddr atom.id) slice hlen64 (fun i hi => by
      have hi' : i < atom.size := by omega
      exact hpt i hi')
  refine Entails.trans (Entails.of_eq hpool) ?_
  refine Entails.trans (ptsTo_persist (pl.atomAddr atom.id) .full slice) (bupd_mono ?_)
  unfold RODataAtomLoaded
  exact Entails.trans (pure_sepConj_intro_left hreal Entails.rfl)
    (sepExists_intro
      (fun sl => ⌜dataAtomRealizesSlice atom pl sl = true⌝ ∗
        ptsTo (pl.atomAddr atom.id) .discarded sl)
      slice)

/-- Realize `RWDataAtomInit atom pl` from `memPool` via `phdrMapsFileSlice ... 6 1 = true` and
    `dataAtomRealizesSlice atom pl slice = true`. -/
theorem RWDataAtomInit.of_phdrAndRealizes {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat}
    {atom : ObjDataAtom} {pl : LinkPlacement}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take atom.size)
    (hphdr : phdrMapsFileSlice hdrBytes ePhnum fileOff (pl.atomAddr atom.id)
      atom.size 6 1 = true)
    (hreal : dataAtomRealizesSlice atom pl slice = true) :
    memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.size) ⊢
      RWDataAtomInit atom pl := by
  have hsnd := phdrMapsFileSlice_rw_sound hparse hload hhdr hslice hphdr
  rcases hsnd with ⟨_, hlen_eq, _, hpt⟩
  have hbounds := dataAtomRealizesSlice_bounds hreal
  have hlen64 : slice.length ≤ 2 ^ 64 := by omega
  have hpool : memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.size) =
      ptsTo (pl.atomAddr atom.id) .full slice := by
    rw [← hlen_eq]
    exact memPool_range_rw s0.mem (pl.atomAddr atom.id) slice hlen64 (fun i hi => by
      have hi' : i < atom.size := by omega
      exact hpt i hi')
  refine Entails.trans (Entails.of_eq hpool) ?_
  unfold RWDataAtomInit
  exact Entails.trans (pure_sepConj_intro_left hreal Entails.rfl)
    (sepExists_intro
      (fun sl => ⌜dataAtomRealizesSlice atom pl sl = true⌝ ∗
        ptsTo (pl.atomAddr atom.id) .full sl)
      slice)

/-- Realize `BssDataAtomInit atom pl` from `memPool` via `checkPhdrBssDataAtom`. -/
theorem BssDataAtomInit.of_checkPhdrBss {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes : List (BitVec 8)} {ePhnum : Nat}
    {atom : ObjDataAtom} {pl : LinkPlacement}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hcheck : checkPhdrBssDataAtom hdrBytes atom pl = true) :
    memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.size) ⊢
      BssDataAtomInit atom pl := by
  have hsnd := checkPhdrBssDataAtom_sound hparse hload hhdr hcheck
  rcases hsnd with ⟨_, _, _, hpt⟩
  have hsz_bound : atom.size ≤ 2 ^ 48 := by
    unfold checkPhdrBssDataAtom at hcheck
    simp only [Bool.and_eq_true, decide_eq_true_eq] at hcheck
    omega
  have hlen_rep : (List.replicate atom.size (0#8)).length = atom.size := List.length_replicate
  have hpool : memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.size) =
      ptsTo (pl.atomAddr atom.id) .full (List.replicate atom.size 0#8) := by
    conv => lhs; rw [← hlen_rep]
    exact memPool_range_rw s0.mem (pl.atomAddr atom.id) (List.replicate atom.size 0#8)
      (by rw [hlen_rep]; omega)
      (fun i hi => by
        have hi' : i < atom.size := by simpa [hlen_rep] using hi
        have h := hpt i hi'
        refine ⟨h.1, h.2.1, ?_⟩
        rw [List.getElem_replicate]
        exact h.2.2)
  exact Entails.of_eq hpool

/-- Realize `GotSlotFrozen pl tgt` from `memPool` when the GOT slot lies in a read-only segment
    (`wantFlags = 4, forbidFlags = 2`, e.g. `-z relro -z now` mapped `PF_R`). -/
theorem GotSlotFrozen.of_phdr_ro {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat}
    {pl : LinkPlacement} {tgt : TargetRef}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take 8)
    (hphdr : phdrMapsFileSlice hdrBytes ePhnum fileOff (pl.gotSlot tgt) 8 4 2 = true)
    (hval : slice = Arm64.Obj.bytesLE 8 (pl.targetBase tgt)) :
    memPool s0.mem (addrRangeDom (pl.gotSlot tgt) 8) ⊢ GotSlotFrozen pl tgt := by
  have hsnd := phdrMapsFileSlice_ro_sound hparse hload hhdr hslice hphdr
  rcases hsnd with ⟨_, hlen_eq, _, hpt⟩
  have hpool : memPool s0.mem (addrRangeDom (pl.gotSlot tgt) 8) ⊢
      ptsTo (pl.gotSlot tgt) .discarded slice := by
    rw [← hlen_eq]
    exact memPool_range_ro_or_rx s0.mem (pl.gotSlot tgt) slice (by omega) (fun i hi => by
      have hi' : i < 8 := by omega
      have h := hpt i hi'
      exact ⟨h.1, h.2.2.1, h.2.2.2⟩)
  unfold GotSlotFrozen
  rw [← hval]
  exact hpool

/-- Realize `|==> GotSlotFrozen pl tgt` from `memPool` when the GOT slot lies in a `PF_R | PF_W`
    segment (`wantFlags = 6, forbidFlags = 1`), freezing `ptsTo .full` via `ptsTo_persist`. -/
theorem GotSlotFrozen.of_phdr_rw {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat}
    {pl : LinkPlacement} {tgt : TargetRef}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take 8)
    (hphdr : phdrMapsFileSlice hdrBytes ePhnum fileOff (pl.gotSlot tgt) 8 6 1 = true)
    (hval : slice = Arm64.Obj.bytesLE 8 (pl.targetBase tgt)) :
    memPool s0.mem (addrRangeDom (pl.gotSlot tgt) 8) ⊢ |==> GotSlotFrozen pl tgt := by
  have hsnd := phdrMapsFileSlice_rw_sound hparse hload hhdr hslice hphdr
  rcases hsnd with ⟨_, hlen_eq, _, hpt⟩
  have hpool : memPool s0.mem (addrRangeDom (pl.gotSlot tgt) 8) =
      ptsTo (pl.gotSlot tgt) .full slice := by
    rw [← hlen_eq]
    exact memPool_range_rw s0.mem (pl.gotSlot tgt) slice (by omega) (fun i hi => by
      have hi' : i < 8 := by omega
      exact hpt i hi')
  unfold GotSlotFrozen
  rw [← hval]
  exact Entails.trans (Entails.of_eq hpool) (ptsTo_persist (pl.gotSlot tgt) .full slice)

/-- Realize `VeneerLoaded veneerAddr targetAddr` from `memPool` via `phdrMapsFileSlice ... 5 2 = true`
    and `veneerRealizesSlice veneerAddr targetAddr slice = true`. -/
theorem VeneerLoaded.of_phdr_rx {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff len : Nat}
    {veneerAddr targetAddr : BitVec 64}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take len)
    (hphdr : phdrMapsFileSlice hdrBytes ePhnum fileOff veneerAddr len 5 2 = true)
    (hven : veneerRealizesSlice veneerAddr targetAddr slice = true) :
    memPool s0.mem (addrRangeDom veneerAddr len) ⊢ VeneerLoaded veneerAddr targetAddr := by
  have hsnd := phdrMapsFileSlice_rx_sound hparse hload hhdr hslice hphdr
  rcases hsnd with ⟨_, hlen_eq, _, hpt⟩
  have hlen_bound : slice.length ≤ 16 := by
    rcases veneerRealizesSlice_sound hven with ⟨_, rfl⟩ | ⟨_, rfl⟩
    · simp [absLongThunkBytes]
    · simp
  have hpool : memPool s0.mem (addrRangeDom veneerAddr len) =
      (codeAt veneerAddr slice ∗ ptsTo veneerAddr .discarded slice) := by
    rw [← hlen_eq]
    exact memPool_range_rx s0.mem veneerAddr slice (by omega) (fun i hi => by
      have hi' : i < len := by omega
      exact hpt i hi')
  refine Entails.trans (Entails.of_eq hpool) ?_
  refine Entails.trans (sepConj_elim_left _ _) ?_
  unfold VeneerLoaded
  exact Entails.trans (pure_sepConj_intro_left hven Entails.rfl)
    (sepExists_intro
      (fun sl => ⌜veneerRealizesSlice veneerAddr targetAddr sl = true⌝ ∗ codeAt veneerAddr sl)
      slice)

/-! ### Read-Only Data Extraction Lemmas -/

/-- Alignment and user-space upper-bound facts entailed by `RODataAtomLoaded atom pl`. -/
theorem roDataAtomLoaded_bounds (atom : ObjDataAtom) (pl : LinkPlacement) :
    RODataAtomLoaded atom pl ⊢
      ⌜(pl.atomAddr atom.id).toNat % Nat.max atom.align 1 = 0 ∧
        (pl.atomAddr atom.id).toNat + atom.size ≤ 2 ^ 48⌝ := by
  unfold RODataAtomLoaded
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal
  have hb := dataAtomRealizesSlice_bounds hreal
  exact pure_intro ⟨hb.2.1, hb.2.2⟩

/-- When `atom.relocs = []` and `atom.bytes.length = atom.size`, `RODataAtomLoaded atom pl`
    entails `ptsTo (pl.atomAddr atom.id) .discarded atom.bytes` directly. -/
theorem roDataAtomLoaded_noRelocs {atom : ObjDataAtom} {pl : LinkPlacement}
    (hnorel : atom.relocs = [] := by rfl)
    (hlen : atom.bytes.length = atom.size := by decide) :
    RODataAtomLoaded atom pl ⊢ ptsTo (pl.atomAddr atom.id) .discarded atom.bytes := by
  unfold RODataAtomLoaded
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal
  rw [dataAtomRealizesSlice_noRelocs_eq hreal hnorel hlen]
  exact Entails.rfl

/-- Extract a subslice of a relocation-free `RODataAtomLoaded` atom (`atom.relocs = []`,
    `atom.bytes.length = atom.size`) at byte offset `off` and length `len`. -/
theorem roDataAtomLoaded_extract_slice {atom : ObjDataAtom} {pl : LinkPlacement}
    {off len : Nat}
    (hsub : off + len ≤ atom.size)
    (hnorel : atom.relocs = [] := by rfl)
    (hlen : atom.bytes.length = atom.size := by decide) :
    RODataAtomLoaded atom pl ⊢
      ptsTo (pl.atomAddr atom.id + BitVec.ofNat 64 off) .discarded
        ((atom.bytes.drop off).take len) := by
  refine Entails.trans
    (assert_pure_left (roDataAtomLoaded_bounds atom pl)) ?_
  apply pure_sepConj_elim_left
  intro ⟨_, hbound48⟩
  refine Entails.trans (roDataAtomLoaded_noRelocs hnorel hlen) ?_
  exact ptsTo_discarded_subslice (by omega) (by omega)

/-- Extract a single non-relocated byte `ptsToU8 (base + off) .discarded (atom.bytes.getD off 0#8)`
    from `RODataAtomLoaded atom pl` (even when `atom` contains relocations at other offsets). -/
theorem roDataAtomLoaded_read_byte {atom : ObjDataAtom} {pl : LinkPlacement} {off : Nat}
    (hoff : off < atom.size)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (hnot_in : isInsideDataReloc atom off = false := by decide) :
    RODataAtomLoaded atom pl ⊢
      ptsToU8 (pl.atomAddr atom.id + BitVec.ofNat 64 off) .discarded
        (atom.bytes.getD off 0#8) := by
  unfold RODataAtomLoaded ptsToU8
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal
  have hb := dataAtomRealizesSlice_bounds hreal
  have hbyte := dataAtomRealizesSlice_byte hreal hoff hnone hnot_in
  have hsub1 : (slice.drop off).take 1 = [atom.bytes.getD off 0#8] := by
    have hlt : off < slice.length := by rw [hb.1]; exact hoff
    have hdrop : slice.drop off = (slice[off]'hlt) :: slice.drop (off + 1) :=
      List.drop_eq_getElem_cons hlt
    rw [hdrop, List.take_succ_cons, List.take_zero, hbyte]
  rw [← hsub1]
  exact ptsTo_discarded_subslice (by omega) (by omega)

/-! ## 3. Per-Offset `codeAt` Extraction & Relocation-Native Hoare Steppers -/

/-- Pure length, alignment, and 48-bit address-space bounds entailed by `CodeAtomLoaded atom pl`. -/
theorem codeAtomLoaded_bounds (atom : CodeAtom) (pl : LinkPlacement) :
    CodeAtomLoaded atom pl ⊢
      ⌜atom.bytes.length % 4 = 0 ∧
        (pl.atomAddr atom.id).toNat % Nat.max atom.align 4 = 0 ∧
        (pl.atomAddr atom.id).toNat + atom.bytes.length ≤ 2 ^ 48⌝ := by
  unfold CodeAtomLoaded
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal
  have hb := codeAtomRealizesSlice_bounds hreal
  exact pure_intro ⟨hb.1, hb.2.2.1, hb.2.2.2.1⟩

/-- Automatic 4-byte PC alignment `(pl.atomAddr atom.id + off).toNat % 4 = 0` derived from
    `codeAtomRealizesSlice_bounds` without requiring any external alignment hypothesis on `pl`. -/
theorem atomOffset_align4 {atom : CodeAtom} {pl : LinkPlacement} {off : Nat}
    (hbase_align : (pl.atomAddr atom.id).toNat % Nat.max atom.align 4 = 0)
    (hoff_align : off % 4 = 0)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide) :
    (pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0 := by
  have hb4 : (pl.atomAddr atom.id).toNat % 4 = 0 := by
    have hdvd1 : 4 ∣ Nat.max atom.align 4 := Nat.dvd_of_mod_eq_zero halign_atom
    have hdvd2 : Nat.max atom.align 4 ∣ (pl.atomAddr atom.id).toNat :=
      Nat.dvd_of_mod_eq_zero hbase_align
    exact Nat.mod_eq_zero_of_dvd (Nat.dvd_trans hdvd1 hdvd2)
  have heq : off = 4 * (off / 4) := by omega
  rw [heq]
  exact align4_add_mul4 hb4 (off / 4)

private theorem codeAt_word_of_slice {base : BitVec 64} {slice : List (BitVec 8)} {off : Nat}
    (hsub : off + 4 ≤ slice.length) (hbound : slice.length ≤ 2 ^ 64) :
    codeAt base slice ⊢
      codeAt (base + BitVec.ofNat 64 off) (leBytes32 (word32OfBytesLE slice off)) := by
  rw [Carbon.Pure.leBytes32_word32OfBytesLE hsub]
  exact codeAt_subslice hsub hbound

/-- Extract `⌜pc.toNat % 4 = 0⌝ ∗ codeAt pc (leBytes32 (word32OfBytesLE atom.bytes off))` at a
    non-relocated instruction offset `off` inside `CodeAtomLoaded atom pl`. -/
theorem codeAtomLoaded_word_noReloc {atom : CodeAtom} {pl : LinkPlacement} {off : Nat}
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide) :
    let pc := pl.atomAddr atom.id + BitVec.ofNat 64 off
    CodeAtomLoaded atom pl ⊢
      ⌜pc.toNat % 4 = 0⌝ ∗ codeAt pc (leBytes32 (word32OfBytesLE atom.bytes off)) := by
  dsimp only
  unfold CodeAtomLoaded
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal
  have hb := codeAtomRealizesSlice_bounds hreal
  have halign_pc : (pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0 :=
    atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  have hw_eq := codeAtomRealizesSlice_noReloc hreal hoff_align hoff_bound hnone
  refine pure_sepConj_intro_left halign_pc ?_
  rw [← hw_eq]
  exact codeAt_word_of_slice (by omega) (by omega)

/-- Transparent decidable check that `off` is disjoint from every relaxable 2-instruction pair in
    `atom` (reducible by `decide` on concrete `CodeAtom`s across module boundaries). -/
@[expose] def isStandaloneRelocOffset (atom : CodeAtom) (off : Nat) : Bool :=
  (relaxableAdrpAddAt atom off).isNone &&
  (relaxableGotPairAt atom off).isNone &&
  (relaxableTlsIePairAt atom off).isNone &&
  (!decide (4 ≤ off) ||
    ((relaxableAdrpAddAt atom (off - 4)).isNone &&
      (relaxableGotPairAt atom (off - 4)).isNone &&
      (relaxableTlsIePairAt atom (off - 4)).isNone))

private theorem codeAtomRealizesWords_standaloneReloc {atom : CodeAtom} {pl : LinkPlacement}
    {base : BitVec 64} :
    ∀ (n cur : Nat) {off : Nat} {slice : List (BitVec 8)} {r : RelocSite},
      codeAtomRealizesWords atom pl base n cur (atom.bytes.drop cur) (slice.drop cur) = true →
      cur % 4 = 0 →
      off % 4 = 0 →
      cur ≤ off →
      off + 4 ≤ cur + 4 * n →
      relocSiteAt atom.relocs off = some r →
      isStandaloneRelocOffset atom off = true →
      singleRelocRealizesWord atom.id pl (base + BitVec.ofNat 64 off) off
        (word32OfBytesLE atom.bytes off) (word32OfBytesLE slice off) r = true
  | 0, _, _, _, _, _, _, _, hge, hle, _, _ => by omega
  | 1, cur, off, slice, r, hwords, _, _, hge, hle, hrel, _ => by
    have hoff_eq : off = cur := by omega
    subst hoff_eq
    unfold codeAtomRealizesWords at hwords
    dsimp only at hwords
    rw [hrel, word32OfBytesLE_drop, word32OfBytesLE_drop] at hwords
    simpa using hwords
  | k' + 2, cur, off, slice, r, hwords, hcur4, hoff4, hge, hle, hrel, hstand => by
    unfold codeAtomRealizesWords at hwords
    dsimp only at hwords
    by_cases hoff_eq : off = cur
    · subst hoff_eq
      have hs := hstand
      unfold isStandaloneRelocOffset at hs
      simp only [Bool.and_eq_true, Option.isNone_iff_eq_none] at hs
      rcases hs with ⟨⟨⟨ha, hg⟩, ht⟩, _⟩
      rw [ha, hg, ht] at hwords
      dsimp only at hwords
      rw [hrel, Bool.and_eq_true] at hwords
      have hw := hwords.1
      rw [word32OfBytesLE_drop, word32OfBytesLE_drop] at hw
      simpa using hw
    · have hcur_lt : cur + 4 ≤ off := by omega
      cases ha : relaxableAdrpAddAt atom cur with
      | some p =>
        rw [ha] at hwords
        dsimp only at hwords
        rw [Bool.and_eq_true, List.drop_drop, List.drop_drop] at hwords
        have hne4 : off ≠ cur + 4 := by
          intro heq4
          have hs := hstand
          unfold isStandaloneRelocOffset at hs
          have h4 : 4 ≤ off := by omega
          have hsub : off - 4 = cur := by omega
          simp [h4, hsub, ha] at hs
        exact codeAtomRealizesWords_standaloneReloc k' (cur + 8) hwords.2
          (by omega) hoff4 (by omega) (by omega) hrel hstand
      | none =>
        rw [ha] at hwords
        dsimp only at hwords
        cases hg : relaxableGotPairAt atom cur with
        | some p =>
          rw [hg] at hwords
          dsimp only at hwords
          rw [Bool.and_eq_true, List.drop_drop, List.drop_drop] at hwords
          have hne4 : off ≠ cur + 4 := by
            intro heq4
            have hs := hstand
            unfold isStandaloneRelocOffset at hs
            have h4 : 4 ≤ off := by omega
            have hsub : off - 4 = cur := by omega
            simp [h4, hsub, hg] at hs
          exact codeAtomRealizesWords_standaloneReloc k' (cur + 8) hwords.2
            (by omega) hoff4 (by omega) (by omega) hrel hstand
        | none =>
          rw [hg] at hwords
          dsimp only at hwords
          cases ht : relaxableTlsIePairAt atom cur with
          | some p =>
            rw [ht] at hwords
            dsimp only at hwords
            rw [Bool.and_eq_true, List.drop_drop, List.drop_drop] at hwords
            have hne4 : off ≠ cur + 4 := by
              intro heq4
              have hs := hstand
              unfold isStandaloneRelocOffset at hs
              have h4 : 4 ≤ off := by omega
              have hsub : off - 4 = cur := by omega
              simp [h4, hsub, ht] at hs
            exact codeAtomRealizesWords_standaloneReloc k' (cur + 8) hwords.2
              (by omega) hoff4 (by omega) (by omega) hrel hstand
          | none =>
            rw [ht] at hwords
            dsimp only at hwords
            rw [Bool.and_eq_true, List.drop_drop, List.drop_drop] at hwords
            exact codeAtomRealizesWords_standaloneReloc (k' + 1) (cur + 4) hwords.2
              (by omega) hoff4 hcur_lt (by omega) hrel hstand
termination_by n => n

private theorem codeAtomRealizesSlice_standaloneReloc {atom : CodeAtom} {pl : LinkPlacement}
    {slice : List (BitVec 8)} {off : Nat} {r : RelocSite}
    (hreal : codeAtomRealizesSlice atom pl slice = true)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hstand : isStandaloneRelocOffset atom off = true) :
    let pc := pl.atomAddr atom.id + BitVec.ofNat 64 off
    let w0 := word32OfBytesLE atom.bytes off
    let wElf := word32OfBytesLE slice off
    off % 4 = 0 ∧
    off + 4 ≤ atom.bytes.length ∧
    singleRelocRealizesWord atom.id pl pc off w0 wElf r = true ∧
    SingleRelocProp atom.id pl pc off w0 wElf r := by
  dsimp only
  have hb := codeAtomRealizesSlice_bounds hreal
  rcases relocSiteAt_some hrel with ⟨hmem, hr_off⟩
  have hr_bounds := hb.2.2.2.2 r hmem
  rw [hr_off] at hr_bounds
  rcases hr_bounds with ⟨hoff4, hoff_le⟩
  have hwords : codeAtomRealizesWords atom pl (pl.atomAddr atom.id)
      (atom.bytes.length / 4) 0 (atom.bytes.drop 0) (slice.drop 0) = true := by
    unfold codeAtomRealizesSlice at hreal
    simp only [Bool.and_eq_true] at hreal
    simpa using hreal.2
  have h4n : 4 * (atom.bytes.length / 4) = atom.bytes.length := by
    have := hb.1; omega
  have hsr := codeAtomRealizesWords_standaloneReloc (atom.bytes.length / 4) 0
    hwords (by omega) hoff4 (by omega) (by omega) hrel hstand
  exact ⟨hoff4, hoff_le, hsr, (singleRelocRealizesWord_iff _ _ _ _ _ _ _).mp hsr⟩

/-- Any relocation whose kind is none of `.adrpHi21`, `.adrGotPage`, `.addLo12`, `.ld64GotLo12Nc`,
    `.tlsieAdrGottprelPage21`, or `.tlsieLd64GottprelLo12Nc` (e.g. `.call26`, `.jump26`,
    `.adrpHi21Nc`, `.condbr19`, `.tstbr14`, `.adrPrelLo21`, scaled `:lo12:` loads/stores) is
    automatically standalone. -/
theorem isStandaloneRelocOffset_of_kind {atom : CodeAtom} {off : Nat} {r : RelocSite}
    (hrel : relocSiteAt atom.relocs off = some r)
    (hne1 : r.kind ≠ .adrpHi21 := by decide)
    (hne2 : r.kind ≠ .adrGotPage := by decide)
    (hne3 : r.kind ≠ .addLo12 := by decide)
    (hne4 : r.kind ≠ .ld64GotLo12Nc := by decide)
    (hne5 : r.kind ≠ .tlsieAdrGottprelPage21 := by decide)
    (hne6 : r.kind ≠ .tlsieLd64GottprelLo12Nc := by decide) :
    isStandaloneRelocOffset atom off = true := by
  unfold isStandaloneRelocOffset
  simp only [Bool.and_eq_true, Bool.or_eq_true, Bool.not_eq_true',
    decide_eq_false_iff_not, Option.isNone_iff_eq_none]
  refine ⟨⟨⟨?_, ?_⟩, ?_⟩, ?_⟩
  · cases hp : relaxableAdrpAddAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableAdrpAddAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      exact absurd hk1 hne1
  · cases hp : relaxableGotPairAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableGotPairAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      exact absurd hk1 hne2
  · cases hp : relaxableTlsIePairAt atom off with
    | none => rfl
    | some p =>
      rcases relaxableTlsIePairAt_some hp with ⟨hr1, hk1, _⟩
      rw [hrel] at hr1; injection hr1 with heq; subst heq
      exact absurd hk1 hne5
  · by_cases h4 : 4 ≤ off
    · refine Or.inr ⟨⟨?_, ?_⟩, ?_⟩
      · cases hp : relaxableAdrpAddAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableAdrpAddAt_some hp with ⟨_, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          exact absurd hk2 hne3
      · cases hp : relaxableGotPairAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableGotPairAt_some hp with ⟨_, _, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          exact absurd hk2 hne4
      · cases hp : relaxableTlsIePairAt atom (off - 4) with
        | none => rfl
        | some p =>
          rcases relaxableTlsIePairAt_some hp with ⟨_, _, _, r2, hr2, hk2, _⟩
          have hoff_eq : off - 4 + 4 = off := by omega
          rw [hoff_eq, hrel] at hr2; injection hr2 with heq; subst heq
          exact absurd hk2 hne6
    · exact Or.inl h4

/-- General escape hatch for any standalone single-word relocation (`relocSiteAt atom.relocs off = some r`,
    `isStandaloneRelocOffset atom off = true`, discharged by `decide` on concrete `CodeAtom`s):
    extracts the realized 32-bit word `wElf`, computable `singleRelocRealizesWord`, propositional
    `SingleRelocProp`, 4-byte PC alignment, and `codeAt pc (leBytes32 wElf)`. -/
theorem codeAtomLoaded_word_singleReloc {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {r : RelocSite}
    (hrel : relocSiteAt atom.relocs off = some r)
    (hnot_pair : isStandaloneRelocOffset atom off = true := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide) :
    let pc := pl.atomAddr atom.id + BitVec.ofNat 64 off
    let w0 := word32OfBytesLE atom.bytes off
    CodeAtomLoaded atom pl ⊢
      ∃ₛ wElf,
        ⌜SingleRelocProp atom.id pl pc off w0 wElf r ∧ pc.toNat % 4 = 0⌝ ∗
          codeAt pc (leBytes32 wElf) := by
  dsimp only
  unfold CodeAtomLoaded
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal
  have hb := codeAtomRealizesSlice_bounds hreal
  have hs := codeAtomRealizesSlice_standaloneReloc hreal hrel hnot_pair
  rcases hs with ⟨hoff_align, hoff_bound, _, hprop⟩
  have halign_pc : (pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0 :=
    atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  let wElf := word32OfBytesLE slice off
  refine Entails.trans ?_
    (sepExists_intro
      (fun w =>
        ⌜SingleRelocProp atom.id pl (pl.atomAddr atom.id + BitVec.ofNat 64 off) off
            (word32OfBytesLE atom.bytes off) w r ∧
          (pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0⌝ ∗
          codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (leBytes32 w))
      wElf)
  exact pure_sepConj_intro_left ⟨hprop, halign_pc⟩
    (codeAt_word_of_slice (by omega) (by omega))

/-- Variant of `codeAtomLoaded_word_singleReloc` taking `isInRelaxablePair atom off = false`. -/
theorem codeAtomLoaded_word_singleReloc_of_notInPair {atom : CodeAtom} {pl : LinkPlacement}
    {off : Nat} {r : RelocSite}
    (hrel : relocSiteAt atom.relocs off = some r)
    (hnot_pair : isInRelaxablePair atom off = false)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide) :
    let pc := pl.atomAddr atom.id + BitVec.ofNat 64 off
    let w0 := word32OfBytesLE atom.bytes off
    CodeAtomLoaded atom pl ⊢
      ∃ₛ wElf,
        ⌜SingleRelocProp atom.id pl pc off w0 wElf r ∧ pc.toNat % 4 = 0⌝ ∗
          codeAt pc (leBytes32 wElf) := by
  dsimp only
  unfold CodeAtomLoaded
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal
  have hb := codeAtomRealizesSlice_bounds hreal
  have hs := codeAtomRealizesSlice_singleReloc hreal hrel hnot_pair
  rcases hs with ⟨hoff_align, hoff_bound, _, hprop⟩
  have halign_pc : (pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0 :=
    atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  let wElf := word32OfBytesLE slice off
  refine Entails.trans ?_
    (sepExists_intro
      (fun w =>
        ⌜SingleRelocProp atom.id pl (pl.atomAddr atom.id + BitVec.ofNat 64 off) off
            (word32OfBytesLE atom.bytes off) w r ∧
          (pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0⌝ ∗
          codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (leBytes32 w))
      wElf)
  exact pure_sepConj_intro_left ⟨hprop, halign_pc⟩
    (codeAt_word_of_slice (by omega) (by omega))

/-! ### Internal Witness Unpacking & Register/Load Helpers -/

private theorem reaches_with_codeAtomLoaded {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P : SepProp} [SepPersistent ctx] {post : BitVec 64 → SepProp}
    {atom : CodeAtom} {pl : LinkPlacement}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (h : ∀ slice : List (BitVec 8),
      codeAtomRealizesSlice atom pl slice = true →
      Reaches onExit pc ((codeAt (pl.atomAddr atom.id) slice ∗ ctx) ∗ P) post) :
    Reaches onExit pc (ctx ∗ P) post := by
  have hdup : (ctx ∗ P) ⊢ (CodeAtomLoaded atom pl ∗ (ctx ∗ P)) :=
    extract_pers (Entails.trans (sepConj_elim_left ctx P) hctx)
  have hunpack : (CodeAtomLoaded atom pl ∗ (ctx ∗ P)) ⊢
      ∃ₛ slice, ⌜codeAtomRealizesSlice atom pl slice = true⌝ ∗
        ((codeAt (pl.atomAddr atom.id) slice ∗ ctx) ∗ P) := by
    unfold CodeAtomLoaded
    rw [sepExists_sepConj_left]
    refine sepExists_mono fun slice => ?_
    rw [sepConj_assoc, ← sepConj_assoc (codeAt (pl.atomAddr atom.id) slice) ctx P]
    exact Entails.rfl
  refine Reaches.mono_pre (Entails.trans hdup hunpack) ?_
  exact Reaches.exists_left fun slice => Reaches.pure_left fun hreal => h slice hreal

private theorem drop_slice_ctx {base : BitVec 64} {slice : List (BitVec 8)} {ctx P : SepProp} :
    ((codeAt base slice ∗ ctx) ∗ P) ⊢ (ctx ∗ P) :=
  sepConj_mono_left P (sepConj_elim_right (codeAt base slice) ctx)

private theorem gpr_fromZRBits_eq {idx : BitVec 5} (hne : idx ≠ 31#5) :
    Reg.fromZRBits idx = .gpr idx := by
  unfold Reg.fromZRBits
  have hbeq : (idx == 31#5) = false := beq_false_of_ne hne
  rw [hbeq]; rfl

private theorem gpr_fromSPBits_eq {idx : BitVec 5} (hne : idx ≠ 31#5) :
    Reg.fromSPBits idx = .gpr idx := by
  unfold Reg.fromSPBits
  have hbeq : (idx == 31#5) = false := beq_false_of_ne hne
  rw [hbeq]; rfl

private theorem readReg64_writeReg64_gpr_self (rb : MachineRegs) {idx : BitVec 5}
    (hne : idx ≠ 31#5) (val : BitVec 64) :
    (rb.writeReg64 (.gpr idx) val).readReg64 (.gpr idx) = val := by
  dsimp only [MachineRegs.readReg64, MachineRegs.writeReg64]
  rw [MachineRegs.readGpr_writeGpr]
  have hbeq : (idx == 31#5) = false := beq_false_of_ne hne
  simp [hbeq]

private theorem writeReg64_gpr_idem (rb : MachineRegs) {idx : BitVec 5}
    (v1 v2 : BitVec 64) :
    (rb.writeReg64 (.gpr idx) v1).writeReg64 (.gpr idx) v2 =
      rb.writeReg64 (.gpr idx) v2 := by
  rcases idx with ⟨n, hn⟩
  dsimp only [MachineRegs.writeReg64, MachineRegs.writeGpr]
  match n, hn with
  | 0, _  | 1, _  | 2, _  | 3, _  | 4, _  | 5, _  | 6, _  | 7, _
  | 8, _  | 9, _  | 10, _ | 11, _ | 12, _ | 13, _ | 14, _ | 15, _
  | 16, _ | 17, _ | 18, _ | 19, _ | 20, _ | 21, _ | 22, _ | 23, _
  | 24, _ | 25, _ | 26, _ | 27, _ | 28, _ | 29, _ | 30, _ | 31, _ => rfl
  | _ + 32, hn => omega

private theorem setWidth5_and_0x1f (w : BitVec 32) :
    (w &&& 0x1f#32).setWidth 5 = w.extractLsb' 0 5 := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  have hm : (0x1f#32).getLsbD i = true := by
    match i, hi with
    | 0, _ | 1, _ | 2, _ | 3, _ | 4, _ => decide
  simp only [BitVec.getLsbD_setWidth, BitVec.getLsbD_and, BitVec.getLsbD_extractLsb',
    hi, hm, Nat.zero_add, decide_true, Bool.true_and, Bool.and_true]

private theorem setWidth5_ushift5_and_0x1f (w : BitVec 32) :
    ((w >>> 5) &&& 0x1f#32).setWidth 5 = w.extractLsb' 5 5 := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  have hm : (0x1f#32).getLsbD i = true := by
    match i, hi with
    | 0, _ | 1, _ | 2, _ | 3, _ | 4, _ => decide
  simp only [BitVec.getLsbD_setWidth, BitVec.getLsbD_and, BitVec.getLsbD_ushiftRight,
    BitVec.getLsbD_extractLsb', hi, hm, decide_true, Bool.true_and, Bool.and_true]

private theorem adrTemplate_hdr (rd : BitVec 32) :
    adrTemplate rd &&& 0x9f000000#32 = 0x10000000#32 := by
  unfold adrTemplate
  apply BitVec.eq_of_getLsbD_eq
  intro i _
  have hmask : ((0x1f#32 &&& 0x9f000000#32) : BitVec 32).getLsbD i = false := by
    have hz : (0x1f#32 &&& 0x9f000000#32 : BitVec 32) = 0#32 := by decide
    rw [hz]; exact BitVec.getLsbD_zero
  have hc : ((0x10000000#32 &&& 0x9f000000#32) : BitVec 32).getLsbD i =
      (0x10000000#32).getLsbD i := by
    have he : (0x10000000#32 &&& 0x9f000000#32 : BitVec 32) = 0x10000000#32 := by decide
    rw [he]
  rw [BitVec.getLsbD_and] at hmask hc
  simp only [BitVec.getLsbD_and, BitVec.getLsbD_or, Bool.and_or_distrib_right,
    Bool.and_assoc, hmask, hc, Bool.and_false, Bool.or_false]

private theorem adrTemplate_extract0_5 (rd : BitVec 32) :
    (adrTemplate rd).extractLsb' 0 5 = rd.setWidth 5 := by
  unfold adrTemplate
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  have h0 : (0x10000000#32).getLsbD i = false := by
    match i, hi with
    | 0, _ | 1, _ | 2, _ | 3, _ | 4, _ => decide
  have hm : (0x1f#32).getLsbD i = true := by
    match i, hi with
    | 0, _ | 1, _ | 2, _ | 3, _ | 4, _ => decide
  simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_or, BitVec.getLsbD_and,
    BitVec.getLsbD_setWidth, Nat.zero_add, hi, h0, hm,
    decide_true, Bool.true_and, Bool.and_true, Bool.false_or]

private theorem and_0x1f_setWidth5_ne31 {w rdBits : BitVec 32}
    (heq : w &&& 0x1f#32 = rdBits) (hne : rdBits ≠ 0x1f#32) :
    rdBits.setWidth 5 ≠ 31#5 := by
  intro h31
  apply hne
  rw [← heq]
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  by_cases h5 : i < 5
  · have hb := congrArg (fun x => x.getLsbD i) h31
    rw [← heq] at hb
    have h31_5 : (31#5).getLsbD i = true := by
      match i, h5 with
      | 0, _ | 1, _ | 2, _ | 3, _ | 4, _ => decide
    have h31_32 : (0x1f#32).getLsbD i = true := by
      match i, h5 with
      | 0, _ | 1, _ | 2, _ | 3, _ | 4, _ => decide
    simp only [BitVec.getLsbD_setWidth, BitVec.getLsbD_and, h5, h31_5, h31_32,
      decide_true, Bool.true_and, Bool.and_true] at hb ⊢
    exact hb
  · have hlow : (0x1f#32).getLsbD i = false := by
      change (31 : Nat).testBit i = false
      exact Nat.testBit_lt_two_pow (Nat.lt_of_lt_of_le (by decide : 31 < 2 ^ 5)
        (Nat.pow_le_pow_right (by omega) (by omega)))
    simp only [BitVec.getLsbD_and, hlow, Bool.and_false]

private theorem decode_nopWord : Arm64.decode nopWord = some .nop := by decide

private theorem evalPureInstr?_nop (pc : BitVec 64) (rb : MachineRegs) :
    evalPureInstr? pc .nop rb = some (pc + 4#64, rb) := rfl

private theorem decode_absLongThunkLdrX16 :
    Arm64.decode absLongThunkLdrX16 = some (.ldrLit .W64 false (.gpr 16#5) 8#64) := by decide

private theorem decode_absLongThunkBrX16 :
    Arm64.decode absLongThunkBrX16 = some (.br (.gpr 16#5)) := by decide

private theorem relaxableAdrpAddWords_props {relocs : List RelocSite} {off : Nat}
    {w0 w1 rdBits : BitVec 32} {r1 : RelocSite}
    (h : relaxableAdrpAddWords relocs off w0 w1 = some (rdBits, r1)) :
    w0 &&& 0x9f000000#32 = 0x90000000#32 ∧
    w1 &&& 0xffc00000#32 = 0x91000000#32 ∧
    w0.extractLsb' 0 5 = rdBits.setWidth 5 ∧
    w1.extractLsb' 0 5 = rdBits.setWidth 5 ∧
    w1.extractLsb' 5 5 = rdBits.setWidth 5 ∧
    rdBits.setWidth 5 ≠ 31#5 := by
  unfold relaxableAdrpAddWords at h
  cases hrel0 : relocSiteAt relocs off with
  | none => rw [hrel0] at h; simp at h
  | some r1' =>
    rw [hrel0] at h
    dsimp only at h
    cases hk : (r1'.kind != .adrpHi21) with
    | true => rw [hk] at h; simp at h
    | false =>
      rw [hk] at h
      simp only [Bool.false_eq_true, ↓reduceIte] at h
      cases hrel1 : relocSiteAt relocs (off + 4) with
      | none => rw [hrel1] at h; simp at h
      | some r2 =>
        rw [hrel1] at h
        dsimp only at h
        split at h
        · next hcond =>
          injection h with hpair_eq
          have hrd_eq : (w0 &&& 0x1f#32) = rdBits := congrArg Prod.fst hpair_eq
          simp only [Bool.and_eq_true, bne_iff_ne, ne_eq, beq_iff_eq,
            isAdrpWord, isAddImm64Word] at hcond
          rcases hcond with
            ⟨⟨⟨⟨⟨⟨⟨⟨_, _⟩, _⟩, hw0⟩, _⟩, hw1⟩, hrd_w1_0⟩, hrd_w1_5⟩, hrd_ne⟩
          rw [hrd_eq] at hrd_w1_0 hrd_w1_5 hrd_ne
          refine ⟨hw0, hw1, ?_, ?_, ?_, and_0x1f_setWidth5_ne31 hrd_eq hrd_ne⟩
          · rw [← setWidth5_and_0x1f, hrd_eq]
          · rw [← setWidth5_and_0x1f, ← hrd_w1_0]
          · rw [← setWidth5_ushift5_and_0x1f, ← hrd_w1_5]
        · simp at h

private theorem relaxableAdrpAddAt_props {atom : CodeAtom} {off : Nat}
    {rdBits : BitVec 32} {r1 : RelocSite}
    (h : relaxableAdrpAddAt atom off = some (rdBits, r1)) :
    let w0 := word32OfBytesLE atom.bytes off
    let w1 := word32OfBytesLE atom.bytes (off + 4)
    w0 &&& 0x9f000000#32 = 0x90000000#32 ∧
    w1 &&& 0xffc00000#32 = 0x91000000#32 ∧
    w0.extractLsb' 0 5 = rdBits.setWidth 5 ∧
    w1.extractLsb' 0 5 = rdBits.setWidth 5 ∧
    w1.extractLsb' 5 5 = rdBits.setWidth 5 ∧
    rdBits.setWidth 5 ≠ 31#5 :=
  relaxableAdrpAddWords_props h

private theorem relaxableGotPairWords_props {relocs : List RelocSite} {off : Nat}
    {w0 w1 rdBits : BitVec 32} {r1 : RelocSite}
    (h : relaxableGotPairWords relocs off w0 w1 = some (rdBits, r1)) :
    w0 &&& 0x9f000000#32 = 0x90000000#32 ∧
    w1 &&& 0xffc00000#32 = 0xf9400000#32 ∧
    w0.extractLsb' 0 5 = rdBits.setWidth 5 ∧
    w1.extractLsb' 0 5 = rdBits.setWidth 5 ∧
    w1.extractLsb' 5 5 = rdBits.setWidth 5 ∧
    rdBits.setWidth 5 ≠ 31#5 := by
  unfold relaxableGotPairWords at h
  cases hrel0 : relocSiteAt relocs off with
  | none => rw [hrel0] at h; simp at h
  | some r1' =>
    rw [hrel0] at h
    dsimp only at h
    cases hk : (r1'.kind != .adrGotPage || r1'.addend != 0) with
    | true => rw [hk] at h; simp at h
    | false =>
      rw [hk] at h
      simp only [Bool.false_eq_true, ↓reduceIte] at h
      cases hrel1 : relocSiteAt relocs (off + 4) with
      | none => rw [hrel1] at h; simp at h
      | some r2 =>
        rw [hrel1] at h
        dsimp only at h
        split at h
        · next hcond =>
          injection h with hpair_eq
          have hrd_eq : (w0 &&& 0x1f#32) = rdBits := congrArg Prod.fst hpair_eq
          simp only [Bool.and_eq_true, bne_iff_ne, ne_eq, beq_iff_eq,
            isAdrpWord, Arm64.Obj.isLdr64UnsignedWord] at hcond
          rcases hcond with
            ⟨⟨⟨⟨⟨⟨⟨_, _⟩, _⟩, hw0⟩, hw1⟩, hrd_w1_0⟩, hrd_w1_5⟩, hrd_ne⟩
          rw [hrd_eq] at hrd_w1_0 hrd_w1_5 hrd_ne
          refine ⟨hw0, hw1, ?_, ?_, ?_, and_0x1f_setWidth5_ne31 hrd_eq hrd_ne⟩
          · rw [← setWidth5_and_0x1f, hrd_eq]
          · rw [← setWidth5_and_0x1f, ← hrd_w1_0]
          · rw [← setWidth5_ushift5_and_0x1f, ← hrd_w1_5]
        · simp at h

private theorem relaxableGotPairAt_props {atom : CodeAtom} {off : Nat}
    {rdBits : BitVec 32} {r1 : RelocSite}
    (h : relaxableGotPairAt atom off = some (rdBits, r1)) :
    let w0 := word32OfBytesLE atom.bytes off
    let w1 := word32OfBytesLE atom.bytes (off + 4)
    w0 &&& 0x9f000000#32 = 0x90000000#32 ∧
    w1 &&& 0xffc00000#32 = 0xf9400000#32 ∧
    w0.extractLsb' 0 5 = rdBits.setWidth 5 ∧
    w1.extractLsb' 0 5 = rdBits.setWidth 5 ∧
    w1.extractLsb' 5 5 = rdBits.setWidth 5 ∧
    rdBits.setWidth 5 ≠ 31#5 :=
  relaxableGotPairWords_props h

private theorem relaxableTlsIePairWords_props {relocs : List RelocSite} {off : Nat}
    {w0 w1 rdBits : BitVec 32} {r1 : RelocSite}
    (h : relaxableTlsIePairWords relocs off w0 w1 = some (rdBits, r1)) :
    w0 &&& 0x9f000000#32 = 0x90000000#32 ∧
    w1 &&& 0xffc00000#32 = 0xf9400000#32 ∧
    w0.extractLsb' 0 5 = rdBits.setWidth 5 ∧
    w1.extractLsb' 0 5 = rdBits.setWidth 5 ∧
    w1.extractLsb' 5 5 = rdBits.setWidth 5 ∧
    rdBits.setWidth 5 ≠ 31#5 := by
  unfold relaxableTlsIePairWords at h
  cases hrel0 : relocSiteAt relocs off with
  | none => rw [hrel0] at h; simp at h
  | some r1' =>
    rw [hrel0] at h
    dsimp only at h
    cases hk : (r1'.kind != .tlsieAdrGottprelPage21 || r1'.addend != 0) with
    | true => rw [hk] at h; simp at h
    | false =>
      rw [hk] at h
      simp only [Bool.false_eq_true, ↓reduceIte] at h
      cases hrel1 : relocSiteAt relocs (off + 4) with
      | none => rw [hrel1] at h; simp at h
      | some r2 =>
        rw [hrel1] at h
        dsimp only at h
        split at h
        · next hcond =>
          injection h with hpair_eq
          have hrd_eq : (w0 &&& 0x1f#32) = rdBits := congrArg Prod.fst hpair_eq
          simp only [Bool.and_eq_true, bne_iff_ne, ne_eq, beq_iff_eq,
            isAdrpWord, Arm64.Obj.isLdr64UnsignedWord] at hcond
          rcases hcond with
            ⟨⟨⟨⟨⟨⟨⟨_, _⟩, _⟩, hw0⟩, hw1⟩, hrd_w1_0⟩, hrd_w1_5⟩, hrd_ne⟩
          rw [hrd_eq] at hrd_w1_0 hrd_w1_5 hrd_ne
          refine ⟨hw0, hw1, ?_, ?_, ?_, and_0x1f_setWidth5_ne31 hrd_eq hrd_ne⟩
          · rw [← setWidth5_and_0x1f, hrd_eq]
          · rw [← setWidth5_and_0x1f, ← hrd_w1_0]
          · rw [← setWidth5_ushift5_and_0x1f, ← hrd_w1_5]
        · simp at h

private theorem relaxableTlsIePairAt_props {atom : CodeAtom} {off : Nat}
    {rdBits : BitVec 32} {r1 : RelocSite}
    (h : relaxableTlsIePairAt atom off = some (rdBits, r1)) :
    let w0 := word32OfBytesLE atom.bytes off
    let w1 := word32OfBytesLE atom.bytes (off + 4)
    w0 &&& 0x9f000000#32 = 0x90000000#32 ∧
    w1 &&& 0xffc00000#32 = 0xf9400000#32 ∧
    w0.extractLsb' 0 5 = rdBits.setWidth 5 ∧
    w1.extractLsb' 0 5 = rdBits.setWidth 5 ∧
    w1.extractLsb' 5 5 = rdBits.setWidth 5 ∧
    rdBits.setWidth 5 ≠ 31#5 :=
  relaxableTlsIePairWords_props h

/-- Step a 64-bit unsigned-offset `LDR Xt, [Xn, #offImm]` (`rn ≠ .sp`) from persistent
    `ctx ⊢ ptsTo addr .discarded (leBytes64 val)` without modifying the spatial frame `R`. -/
private theorem step_ldr64_offset_pers_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {rt rn : Reg} {offImm addr val : BitVec 64} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (hpts : ctx ⊢ ptsTo addr .discarded (leBytes64 val))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.ldr .W64 .X64 false rt (.Offset rn offImm)))
    (hrn : rn ≠ .sp)
    (hea : rb.readReg64 rn + offImm = addr)
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn (rb.writeReg64 rt val) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post := by
  have hpre : (ctx ∗ regsOwn rb ∗ R) ⊢
      (ctx ∗ regsOwn rb ∗ ptsTo addr .discarded (leBytes64 val) ∗ R) := by
    have hdup : ctx ⊢ (ptsTo addr .discarded (leBytes64 val) ∗ ctx) := extract_pers hpts
    refine Entails.trans (sepConj_mono_left _ hdup) ?_
    rw [sepConj_comm (ptsTo addr .discarded (leBytes64 val)) ctx,
        sepConj_assoc ctx, ← sepConj_assoc (ptsTo addr .discarded (leBytes64 val)),
        sepConj_comm (ptsTo addr .discarded (leBytes64 val)) (regsOwn rb),
        sepConj_assoc (regsOwn rb)]
    exact Entails.rfl
  refine Reaches.mono_pre hpre ?_
  refine Reaches.step_mem_read_in_ctx (nextPc := pc + 4#64) (rb' := rb.writeReg64 rt val)
      hcode halign hdec ?_ ?_
  · intro s hrun hpc hrb hcan _ hread8
    have hsp_ok : checkAddrSPAligned s (.Offset rn offImm) = true := by
      unfold checkAddrSPAligned AddrMode.baseReg checkRegSPAligned
      cases rn with
      | sp => exact absurd rfl hrn
      | gpr _ | xzr => rfl
    have hea_s : s.readReg64 rn + offImm = addr := by
      have hr : s.readReg64 rn = rb.readReg64 rn := by
        rw [← hrb]; simp
      rw [hr, hea]
    have hcan8 : s.mem.canRead addr 8 = true := by simpa using hcan
    have hval64 : s.mem.read64 addr = val := by
      simpa [BitVec.add_zero] using
        (read64_eq_word64OfBytesLE s.mem addr (leBytes64 val) 0 hread8 (by simp)).trans
          (Carbon.word64OfBytesLE_leBytes64 val)
    have hs' : Program.pureMem.evalInst (.ldr .W64 .X64 false rt (.Offset rn offImm)) s =
        (s.writeReg .W64 rt val).advancePC := by
      change execLdr .W64 .X64 false rt (.Offset rn offImm) s = _
      dsimp only [execLdr, evalAddrMode]
      rw [hsp_ok, hea_s]
      change (if !s.mem.canRead addr 8 then _
        else (s.writeReg .W64 rt (s.mem.read64 addr)).advancePC) = _
      rw [hcan8, hval64]; rfl
    dsimp only
    rw [hs']
    exact ⟨hrun, by change s.pc + 4#64 = pc + 4#64; rw [hpc],
      by rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg, hrb]; rfl,
      rfl, rfl, rfl, rfl, rfl, rfl, rfl,
      by cases rt <;> rfl, by cases rt <;> rfl, by cases rt <;> rfl,
      by cases rt <;> rfl, by cases rt <;> rfl⟩
  · refine Reaches.mono_pre ?_ hcont
    exact sepConj_mono_right ctx (sepConj_mono_right _ (sepConj_elim_right _ R))

/-! ### Public Relocation-Native Hoare Steppers -/

/-- Step 1 non-relocated pure/branch instruction at `pc = pl.atomAddr atom.id + off` inside
    `CodeAtomLoaded atom pl` using `evalPureInstr?` (automatically discharging `pc.toNat % 4 = 0`). -/
theorem step_atom_pure_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc : BitVec 64}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (word32OfBytesLE atom.bytes off) = some inst)
    (heval : evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  have hw_eq := codeAtomRealizesSlice_noReloc hreal hoff_align hoff_bound hnone
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (word32OfBytesLE atom.bytes off)) := by
    rw [← hw_eq]
    exact Entails.trans (sepConj_elim_left _ ctx)
      (codeAt_word_of_slice (by omega) (by omega))
  exact Reaches.step_pure_in_ctx hcode halign_pc hdec heval
    (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a 2-word `ADRP Xd, sym+A; ADD Xd, Xd, :lo12:(sym+A)` pair (`pc → pc + 8#64`) inside
    `CodeAtomLoaded atom pl`, handling BOTH the unrelaxed `ADRP + ADD` encoding and the
    `ld.lld`-relaxed `NOP + ADR` encoding transparently. -/
theorem step_atom_adrpAdd {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat}
    {rdBits : BitVec 32} {r1 : RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hpair : relaxableAdrpAddAt atom off = some (rdBits, r1))
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 8#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromZRBits (rdBits.setWidth 5))
          (pl.resolveTarget r1.target r1.addend)) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have hprops := relaxableAdrpAddAt_props hpair
  rcases hprops with ⟨hw0_hdr, hw1_hdr, hw0_rd, hw1_rd, hw1_rn, hrd_ne31⟩
  have hextr := codeAtomRealizesSlice_adrpAdd hreal hpair
  dsimp only at hextr
  rcases hextr with ⟨hoff_align, hoff_bound8, hcases⟩
  let base := pl.atomAddr atom.id
  let pc := base + BitVec.ofNat 64 off
  let t := pl.resolveTarget r1.target r1.addend
  let idx := rdBits.setWidth 5
  have halign0 : pc.toNat % 4 = 0 := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  have halign4 : (pc + 4#64).toNat % 4 = 0 := align4_add4 halign0
  have hpc4_eq : pc + 4#64 = base + BitVec.ofNat 64 (off + 4) := addr_add_nat_assoc base off 4
  have hpc8_eq : ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64) + 4#64 =
      (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 8#64 := by
    rw [BitVec.add_assoc]; rfl
  have hcode0 : (codeAt base slice ∗ ctx) ⊢
      codeAt pc (leBytes32 (word32OfBytesLE slice off)) :=
    Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hcode1 : (codeAt base slice ∗ ctx) ⊢
      codeAt (pc + 4#64) (leBytes32 (word32OfBytesLE slice (off + 4))) := by
    rw [hpc4_eq]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hzr_gpr : Reg.fromZRBits idx = .gpr idx := gpr_fromZRBits_eq hrd_ne31
  have hsp_gpr : Reg.fromSPBits idx = .gpr idx := gpr_fromSPBits_eq hrd_ne31
  rcases hcases with ⟨hrange, hwElf0, hwElf1⟩ | ⟨hrange, hwElf0, hwElf1⟩
  · -- Case 1: unrelaxed `ADRP + ADD`
    rw [hwElf0] at hcode0
    rw [hwElf1] at hcode1
    rcases decode_adrpWord_eval rb hw0_hdr hrange with ⟨inst0, hdec0, hev0⟩
    rw [hw0_rd, hzr_gpr] at hev0
    refine Reaches.step_pure_in_ctx hcode0 halign0 hdec0 hev0 ?_
    let rb1 := rb.writeReg64 (.gpr idx) (Arm64.Obj.pageOf t)
    rcases decode_addLo12Word_eval (pc := pc + 4#64) (target := t) rb1 hw1_hdr with
      ⟨inst1, hdec1, hev1⟩
    rw [hw1_rd, hw1_rn, hsp_gpr] at hev1
    have hread1 : rb1.readReg64 (.gpr idx) = Arm64.Obj.pageOf t :=
      readReg64_writeReg64_gpr_self rb hrd_ne31 (Arm64.Obj.pageOf t)
    have hsum : Arm64.Obj.pageOf t + (t &&& 0xfff#64) = t :=
      Carbon.Pure.pageOf_add_lo12Of t
    have hidem : rb1.writeReg64 (.gpr idx) t = rb.writeReg64 (Reg.fromZRBits idx) t := by
      rw [hzr_gpr]; exact writeReg64_gpr_idem rb (Arm64.Obj.pageOf t) t
    dsimp only [pc, base] at hev1
    rw [hread1, hsum, hidem, hpc8_eq] at hev1
    exact Reaches.step_pure_in_ctx hcode1 halign4 hdec1 hev1
      (Reaches.mono_pre drop_slice_ctx hcont)
  · -- Case 2: `ld.lld`-relaxed `NOP + ADR`
    rw [hwElf0] at hcode0
    rw [hwElf1] at hcode1
    refine Reaches.step_pure_in_ctx hcode0 halign0 decode_nopWord (evalPureInstr?_nop pc rb) ?_
    rcases decode_adrWord_eval rb (adrTemplate_hdr rdBits) hrange with ⟨inst1, hdec1, hev1⟩
    rw [adrTemplate_extract0_5, hpc8_eq] at hev1
    exact Reaches.step_pure_in_ctx hcode1 halign4 hdec1 hev1
      (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a 2-word `ADRP Xd, :got:sym; LDR Xd, [Xd, :got_lo12:sym]` pair (`pc → pc + 8#64`) inside
    `CodeAtomLoaded atom pl` + `GotSlotFrozen pl r1.target`, handling ALL THREE linker outcomes:
    unrelaxed `ADRP + LDR [got]`, GOT-relaxed `ADRP + ADD`, and GOT-relaxed `NOP + ADR`. -/
theorem step_atom_gotPair {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat}
    {rdBits : BitVec 32} {r1 : RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : ctx ⊢ GotSlotFrozen pl r1.target)
    (hpair : relaxableGotPairAt atom off = some (rdBits, r1))
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 8#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromZRBits (rdBits.setWidth 5))
          (pl.targetBase r1.target)) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have hprops := relaxableGotPairAt_props hpair
  rcases hprops with ⟨hw0_hdr, hw1_hdr, hw0_rd, hw1_rd, hw1_rn, hrd_ne31⟩
  have hextr := codeAtomRealizesSlice_gotPair hreal hpair
  dsimp only at hextr
  rcases hextr with ⟨hoff_align, hoff_bound8, hcases⟩
  let base := pl.atomAddr atom.id
  let pc := base + BitVec.ofNat 64 off
  let s := pl.targetBase r1.target
  let g := pl.gotSlot r1.target
  let idx := rdBits.setWidth 5
  have halign0 : pc.toNat % 4 = 0 := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  have halign4 : (pc + 4#64).toNat % 4 = 0 := align4_add4 halign0
  have hpc4_eq : pc + 4#64 = base + BitVec.ofNat 64 (off + 4) := addr_add_nat_assoc base off 4
  have hpc8_eq : ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64) + 4#64 =
      (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 8#64 := by
    rw [BitVec.add_assoc]; rfl
  have hcode0 : (codeAt base slice ∗ ctx) ⊢
      codeAt pc (leBytes32 (word32OfBytesLE slice off)) :=
    Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hcode1 : (codeAt base slice ∗ ctx) ⊢
      codeAt (pc + 4#64) (leBytes32 (word32OfBytesLE slice (off + 4))) := by
    rw [hpc4_eq]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hzr_gpr : Reg.fromZRBits idx = .gpr idx := gpr_fromZRBits_eq hrd_ne31
  have hsp_gpr : Reg.fromSPBits idx = .gpr idx := gpr_fromSPBits_eq hrd_ne31
  rcases hcases with
    ⟨hrange_g, hal_g, hwElf0, hwElf1⟩ | ⟨hrange_s, hwElf0, hwElf1⟩ | ⟨hrange_s, hwElf0, hwElf1⟩
  · -- Case 1: unrelaxed `ADRP Xd, :got:sym; LDR Xd, [Xd, :got_lo12:sym]`
    rw [hwElf0] at hcode0
    rw [hwElf1] at hcode1
    rcases decode_adrpWord_eval rb hw0_hdr hrange_g with ⟨inst0, hdec0, hev0⟩
    rw [hw0_rd, hzr_gpr] at hev0
    refine Reaches.step_pure_in_ctx hcode0 halign0 hdec0 hev0 ?_
    let rb1 := rb.writeReg64 (.gpr idx) (Arm64.Obj.pageOf g)
    have hdec1 := decode_ldstLo12Word_ldr64 (target := g) hw1_hdr hal_g
    rw [hw1_rd, hw1_rn, hzr_gpr, hsp_gpr] at hdec1
    have hpts_got : (codeAt base slice ∗ ctx) ⊢ ptsTo g .discarded (leBytes64 s) := by
      refine Entails.trans (sepConj_elim_right _ ctx) ?_
      have h := hgot
      unfold GotSlotFrozen at h
      rw [← Carbon.Pure.leBytes64_eq_bytesLE] at h
      exact h
    have hea : rb1.readReg64 (.gpr idx) + (g &&& 0xfff#64) = g := by
      rw [readReg64_writeReg64_gpr_self rb hrd_ne31 (Arm64.Obj.pageOf g)]
      exact Carbon.Pure.pageOf_add_lo12Of g
    refine step_ldr64_offset_pers_in_ctx hcode1 hpts_got halign4 hdec1 (fun h => nomatch h) hea ?_
    have hidem : rb1.writeReg64 (.gpr idx) s = rb.writeReg64 (Reg.fromZRBits idx) s := by
      rw [hzr_gpr]; exact writeReg64_gpr_idem rb (Arm64.Obj.pageOf g) s
    rw [hidem, hpc8_eq]
    exact Reaches.mono_pre drop_slice_ctx hcont
  · -- Case 2: GOT-relaxed `ADRP Xd, sym; ADD Xd, Xd, :lo12:sym`
    rw [hwElf0] at hcode0
    rw [hwElf1] at hcode1
    rcases decode_adrpWord_eval rb hw0_hdr hrange_s with ⟨inst0, hdec0, hev0⟩
    rw [hw0_rd, hzr_gpr] at hev0
    refine Reaches.step_pure_in_ctx hcode0 halign0 hdec0 hev0 ?_
    let rb1 := rb.writeReg64 (.gpr idx) (Arm64.Obj.pageOf s)
    have hdec1 := decode_ldrToAddLo12Word (word32OfBytesLE atom.bytes (off + 4)) s
    rw [hw1_rd, hw1_rn, hsp_gpr] at hdec1
    have hev1 := evalPureInstr?_addLo12 (pc + 4#64) s (.gpr idx) (.gpr idx) rb1
    have hread1 : rb1.readReg64 (.gpr idx) = Arm64.Obj.pageOf s :=
      readReg64_writeReg64_gpr_self rb hrd_ne31 (Arm64.Obj.pageOf s)
    have hsum : Arm64.Obj.pageOf s + (s &&& 0xfff#64) = s :=
      Carbon.Pure.pageOf_add_lo12Of s
    have hidem : rb1.writeReg64 (.gpr idx) s = rb.writeReg64 (Reg.fromZRBits idx) s := by
      rw [hzr_gpr]; exact writeReg64_gpr_idem rb (Arm64.Obj.pageOf s) s
    dsimp only [pc, base] at hev1
    rw [hread1, hsum, hidem, hpc8_eq] at hev1
    exact Reaches.step_pure_in_ctx hcode1 halign4 hdec1 hev1
      (Reaches.mono_pre drop_slice_ctx hcont)
  · -- Case 3: GOT-relaxed `NOP; ADR Xd, sym`
    rw [hwElf0] at hcode0
    rw [hwElf1] at hcode1
    refine Reaches.step_pure_in_ctx hcode0 halign0 decode_nopWord (evalPureInstr?_nop pc rb) ?_
    rcases decode_adrWord_eval rb (adrTemplate_hdr rdBits) hrange_s with ⟨inst1, hdec1, hev1⟩
    rw [adrTemplate_extract0_5, hpc8_eq] at hev1
    exact Reaches.step_pure_in_ctx hcode1 halign4 hdec1 hev1
      (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step an adjacent `ADRP Xd, :gottprel:sym; LDR Xd, [Xd, :gottprel_lo12:sym]` pair (either
    unrelaxed GOTTPREL load via `GotSlotFrozen` or `ld.lld`-relaxed IE->LE `MOVZ + MOVK` when
    `pl.gotSlot r1.target = 0#64`), writing `pl.targetBase r1.target` into `Xd` (`Xd ≠ XZR`). -/
theorem step_atom_tlsIePair {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {rdBits : BitVec 32} {r1 : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : pl.gotSlot r1.target = 0#64 ∨ (ctx ⊢ GotSlotFrozen pl r1.target))
    (hpair : relaxableTlsIePairAt atom off = some (rdBits, r1))
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 8#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromZRBits (rdBits.setWidth 5))
          (pl.targetBase r1.target)) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have hprops := relaxableTlsIePairAt_props hpair
  rcases hprops with ⟨hw0_hdr, hw1_hdr, hw0_rd, hw1_rd, hw1_rn, hrd_ne31⟩
  have hextr := codeAtomRealizesSlice_tlsIePair hreal hpair
  dsimp only at hextr
  rcases hextr with ⟨hoff_align, hoff_bound8, hcases⟩
  let base := pl.atomAddr atom.id
  let pc := base + BitVec.ofNat 64 off
  let s := pl.targetBase r1.target
  let g := pl.gotSlot r1.target
  let idx := rdBits.setWidth 5
  have halign0 : pc.toNat % 4 = 0 := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  have halign4 : (pc + 4#64).toNat % 4 = 0 := align4_add4 halign0
  have hpc4_eq : pc + 4#64 = base + BitVec.ofNat 64 (off + 4) := addr_add_nat_assoc base off 4
  have hpc8_eq : ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64) + 4#64 =
      (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 8#64 := by
    rw [BitVec.add_assoc]; rfl
  have hcode0 : (codeAt base slice ∗ ctx) ⊢
      codeAt pc (leBytes32 (word32OfBytesLE slice off)) :=
    Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hcode1 : (codeAt base slice ∗ ctx) ⊢
      codeAt (pc + 4#64) (leBytes32 (word32OfBytesLE slice (off + 4))) := by
    rw [hpc4_eq]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hzr_gpr : Reg.fromZRBits idx = .gpr idx := gpr_fromZRBits_eq hrd_ne31
  have hsp_gpr : Reg.fromSPBits idx = .gpr idx := gpr_fromSPBits_eq hrd_ne31
  rcases hcases with ⟨hg_ne0, hrange_g, hal_g, hwElf0, hwElf1⟩ | ⟨hrange_s, hwElf0, hwElf1⟩
  · rcases hgot with hg0 | hgot_ctx
    · exact absurd hg0 hg_ne0
    · rw [hwElf0] at hcode0
      rw [hwElf1] at hcode1
      rcases decode_adrpWord_eval rb hw0_hdr hrange_g with ⟨inst0, hdec0, hev0⟩
      rw [hw0_rd, hzr_gpr] at hev0
      refine Reaches.step_pure_in_ctx hcode0 halign0 hdec0 hev0 ?_
      let rb1 := rb.writeReg64 (.gpr idx) (Arm64.Obj.pageOf g)
      have hdec1 := decode_ldstLo12Word_ldr64 (target := g) hw1_hdr hal_g
      rw [hw1_rd, hw1_rn, hzr_gpr, hsp_gpr] at hdec1
      have hpts_got : (codeAt base slice ∗ ctx) ⊢ ptsTo g .discarded (leBytes64 s) := by
        refine Entails.trans (sepConj_elim_right _ ctx) ?_
        have h := hgot_ctx
        unfold GotSlotFrozen at h
        rw [← Carbon.Pure.leBytes64_eq_bytesLE] at h
        exact h
      have hea : rb1.readReg64 (.gpr idx) + (g &&& 0xfff#64) = g := by
        rw [readReg64_writeReg64_gpr_self rb hrd_ne31 (Arm64.Obj.pageOf g)]
        exact Carbon.Pure.pageOf_add_lo12Of g
      refine step_ldr64_offset_pers_in_ctx hcode1 hpts_got halign4 hdec1 (fun h => nomatch h) hea ?_
      have hidem : rb1.writeReg64 (.gpr idx) s = rb.writeReg64 (Reg.fromZRBits idx) s := by
        rw [hzr_gpr]; exact writeReg64_gpr_idem rb (Arm64.Obj.pageOf g) s
      rw [hidem, hpc8_eq]
      exact Reaches.mono_pre drop_slice_ctx hcont
  · rw [hwElf0] at hcode0
    rw [hwElf1] at hcode1
    rcases decode_tlsieMovzWord_eval (word32OfBytesLE atom.bytes off) pc s rb with
      ⟨inst0, hdec0, hev0⟩
    rw [hw0_rd, hzr_gpr] at hev0
    refine Reaches.step_pure_in_ctx hcode0 halign0 hdec0 hev0 ?_
    let rb1 := rb.writeReg64 (.gpr idx) (s &&& 0xffff0000#64)
    rcases decode_tlsieMovkWord_eval (word32OfBytesLE atom.bytes (off + 4)) (pc + 4#64) s rb1 with
      ⟨inst1, hdec1, hev1⟩
    rw [hw1_rd, hzr_gpr] at hev1
    have hread1 : rb1.readReg64 (.gpr idx) = s &&& 0xffff0000#64 :=
      readReg64_writeReg64_gpr_self rb hrd_ne31 (s &&& 0xffff0000#64)
    have hcomb : ((s &&& 0xffff0000#64) &&& 0xffffffffffff0000#64) ||| (s &&& 0xffff#64) = s :=
      tlsdesc_le_combine_of_lt s hrange_s
    have hidem : rb1.writeReg64 (.gpr idx) s = rb.writeReg64 (Reg.fromZRBits idx) s := by
      rw [hzr_gpr]; exact writeReg64_gpr_idem rb (s &&& 0xffff0000#64) s
    dsimp only [pc, base] at hev1
    rw [hread1, hcomb, hidem, hpc8_eq] at hev1
    exact Reaches.step_pure_in_ctx hcode1 halign4 hdec1 hev1
      (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a standalone `.adrpHi21` instruction (`isStandaloneRelocOffset atom off = true`), writing
    `pageOf (pl.resolveTarget r.target r.addend)` to `Reg.fromZRBits (w0.extractLsb' 0 5)`. -/
theorem step_atom_single_adrp {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .adrpHi21 := by decide)
    (hnot_pair : isStandaloneRelocOffset atom off = true := by decide)
    (hw0 : (word32OfBytesLE atom.bytes off) &&& 0x9f000000#32 = 0x90000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64
          (Reg.fromZRBits ((word32OfBytesLE atom.bytes off).extractLsb' 0 5))
          (Arm64.Obj.pageOf (pl.resolveTarget r.target r.addend))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have hs := codeAtomRealizesSlice_standaloneReloc hreal hrel hnot_pair
  rcases hs with ⟨hoff_align, hoff_bound, hsr, _⟩
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  simp only [singleRelocRealizesWord, hkind, Bool.and_eq_true, adrpInRangeBV_iff,
    beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, hwElf⟩
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.adrpWord (word32OfBytesLE atom.bytes off)
          (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (pl.resolveTarget r.target r.addend))) := by
    rw [← hwElf]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  rcases decode_adrpWord_eval rb hw0 hrange with ⟨inst, hdec, heval⟩
  exact Reaches.step_pure_in_ctx hcode halign_pc hdec heval
    (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a standalone non-checking `.adrpHi21Nc` instruction when `AdrpInRange` holds. -/
theorem step_atom_single_adrpNc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .adrpHi21Nc := by decide)
    (hw0 : (word32OfBytesLE atom.bytes off) &&& 0x9f000000#32 = 0x90000000#32 := by decide)
    (hrange : Arm64.Obj.AdrpInRange (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (pl.resolveTarget r.target r.addend))
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64
          (Reg.fromZRBits ((word32OfBytesLE atom.bytes off).extractLsb' 0 5))
          (Arm64.Obj.pageOf (pl.resolveTarget r.target r.addend))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have hstand : isStandaloneRelocOffset atom off = true :=
    isStandaloneRelocOffset_of_kind hrel
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
  have hs := codeAtomRealizesSlice_standaloneReloc hreal hrel hstand
  rcases hs with ⟨hoff_align, hoff_bound, hsr, _⟩
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  simp only [singleRelocRealizesWord, hkind, beq_iff_eq] at hsr
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.adrpWord (word32OfBytesLE atom.bytes off)
          (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (pl.resolveTarget r.target r.addend))) := by
    rw [← hsr]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  rcases decode_adrpWord_eval rb hw0 hrange with ⟨inst, hdec, heval⟩
  exact Reaches.step_pure_in_ctx hcode halign_pc hdec heval
    (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a standalone `.adrGotPage` instruction (`isStandaloneRelocOffset atom off = true`, e.g. split
    GOT address computation), writing `pageOf (pl.gotSlot r.target)`. -/
theorem step_atom_single_adrpGot {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .adrGotPage := by decide)
    (hnot_pair : isStandaloneRelocOffset atom off = true := by decide)
    (hw0 : (word32OfBytesLE atom.bytes off) &&& 0x9f000000#32 = 0x90000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64
          (Reg.fromZRBits ((word32OfBytesLE atom.bytes off).extractLsb' 0 5))
          (Arm64.Obj.pageOf (pl.gotSlot r.target))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have hs := codeAtomRealizesSlice_standaloneReloc hreal hrel hnot_pair
  rcases hs with ⟨hoff_align, hoff_bound, hsr, _⟩
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  simp only [singleRelocRealizesWord, hkind, Bool.and_eq_true, adrpInRangeBV_iff,
    beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, hwElf⟩
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.adrpWord (word32OfBytesLE atom.bytes off)
          (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (pl.gotSlot r.target))) := by
    rw [← hwElf]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  rcases decode_adrpWord_eval rb hw0 hrange with ⟨inst, hdec, heval⟩
  exact Reaches.step_pure_in_ctx hcode halign_pc hdec heval
    (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a standalone `.addLo12` instruction (`isStandaloneRelocOffset atom off = true`, e.g. hoisted
    `ADRP` outside a loop), writing `rb.readReg64 rn + lo12Of (pl.resolveTarget r.target r.addend)`. -/
theorem step_atom_single_addLo12 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .addLo12 := by decide)
    (hnot_pair : isStandaloneRelocOffset atom off = true := by decide)
    (hw0 : (word32OfBytesLE atom.bytes off) &&& 0xffc00000#32 = 0x91000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64
          (Reg.fromSPBits ((word32OfBytesLE atom.bytes off).extractLsb' 0 5))
          (rb.readReg64 (Reg.fromSPBits ((word32OfBytesLE atom.bytes off).extractLsb' 5 5)) +
            Arm64.Obj.lo12Of (pl.resolveTarget r.target r.addend))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have hs := codeAtomRealizesSlice_standaloneReloc hreal hrel hnot_pair
  rcases hs with ⟨hoff_align, hoff_bound, hsr, _⟩
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  simp only [singleRelocRealizesWord, hkind, beq_iff_eq] at hsr
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.lo12Word 0 (word32OfBytesLE atom.bytes off)
          (pl.resolveTarget r.target r.addend))) := by
    rw [← hsr]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  rcases decode_addLo12Word_eval
      (pc := pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (target := pl.resolveTarget r.target r.addend) rb hw0 with ⟨inst, hdec, heval⟩
  exact Reaches.step_pure_in_ctx hcode halign_pc hdec heval
    (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a standalone `.ld64GotLo12Nc` GOT load (`isStandaloneRelocOffset atom off = true`) when
    `ctx ⊢ GotSlotFrozen pl r.target` and `rb.readReg64 rn = pageOf (pl.gotSlot r.target)`,
    writing `pl.targetBase r.target` into `rt`. -/
theorem step_atom_single_gotLdr {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hgot : ctx ⊢ GotSlotFrozen pl r.target)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .ld64GotLo12Nc := by decide)
    (hnot_pair : isStandaloneRelocOffset atom off = true := by decide)
    (hw0 : (word32OfBytesLE atom.bytes off) &&& 0xffc00000#32 = 0xf9400000#32 := by decide)
    (hrn_ne_sp : Reg.fromSPBits ((word32OfBytesLE atom.bytes off).extractLsb' 5 5) ≠ .sp :=
      by decide)
    (hbase_reg :
      rb.readReg64 (Reg.fromSPBits ((word32OfBytesLE atom.bytes off).extractLsb' 5 5)) =
        Arm64.Obj.pageOf (pl.gotSlot r.target))
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64
          (Reg.fromZRBits ((word32OfBytesLE atom.bytes off).extractLsb' 0 5))
          (pl.targetBase r.target)) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have hs := codeAtomRealizesSlice_standaloneReloc hreal hrel hnot_pair
  rcases hs with ⟨hoff_align, hoff_bound, hsr, _⟩
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  simp only [singleRelocRealizesWord, hkind, Bool.and_eq_true, lo12AlignedBV_iff,
    beq_iff_eq] at hsr
  rcases hsr with ⟨hal_g, hwElf⟩
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.lo12Word 3 (word32OfBytesLE atom.bytes off)
          (pl.gotSlot r.target))) := by
    rw [← hwElf]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hdec := decode_ldstLo12Word_ldr64 (target := pl.gotSlot r.target) hw0 hal_g
  have hpts_got : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      ptsTo (pl.gotSlot r.target) .discarded (leBytes64 (pl.targetBase r.target)) := by
    refine Entails.trans (sepConj_elim_right _ ctx) ?_
    have h := hgot
    unfold GotSlotFrozen at h
    rw [← Carbon.Pure.leBytes64_eq_bytesLE] at h
    exact h
  have hea :
      rb.readReg64 (Reg.fromSPBits ((word32OfBytesLE atom.bytes off).extractLsb' 5 5)) +
        (pl.gotSlot r.target &&& 0xfff#64) = pl.gotSlot r.target := by
    rw [hbase_reg]
    exact Carbon.Pure.pageOf_add_lo12Of (pl.gotSlot r.target)
  exact step_ldr64_offset_pers_in_ctx hcode hpts_got halign_pc hdec hrn_ne_sp hea
    (Reaches.mono_pre drop_slice_ctx hcont)

/-! ### Linker Veneer & Direct Call / Tail-Call Steppers -/

private theorem align4_of_branchInRange_and_target {v t : BitVec 64}
    (hrange : Arm64.Obj.BranchInRange v t) (ht : t.toNat % 4 = 0) :
    v.toNat % 4 = 0 := by
  have hd : (t - v).toNat % 4 = 0 := hrange.1
  have hv_lt : v.toNat < 2 ^ 64 := v.isLt
  have ht_lt : t.toNat < 2 ^ 64 := t.isLt
  rw [BitVec.toNat_sub] at hd
  change ((2 ^ 64 - v.toNat + t.toNat) % 2 ^ 64) % 4 = 0 at hd
  omega

private theorem absLongThunk_abiCallOk {onExit : ProcessOutcome → Prop}
    {veneerAddr targetAddr : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {spec : AbiSpec} {flavor : AbiFlavor}
    (hx16 : spec.FrameX16)
    (halign8 : veneerAddr.toNat % 8 = 0)
    (hthunk : ctx ⊢ codeAt veneerAddr (absLongThunkBytes targetAddr))
    (hok : AbiCallOk onExit targetAddr ctx spec flavor) :
    AbiCallOk onExit veneerAddr ctx spec flavor := by
  have halign4 : veneerAddr.toNat % 4 = 0 := by omega
  have hsplit1 : absLongThunkBytes targetAddr =
      leBytes32 absLongThunkLdrX16 ++
        (leBytes32 absLongThunkBrX16 ++ leBytes64 targetAddr) := by
    simp [absLongThunkBytes, List.append_assoc]
  have hcode_split : codeAt veneerAddr (absLongThunkBytes targetAddr) =
      (codeAt veneerAddr (leBytes32 absLongThunkLdrX16) ∗
        (codeAt (veneerAddr + 4#64) (leBytes32 absLongThunkBrX16) ∗
          codeAt (veneerAddr + 8#64) (leBytes64 targetAddr))) := by
    rw [hsplit1, codeAt_append (by simp), codeAt_append (by simp)]
    simp [BitVec.add_assoc]
  have hcode0 : ctx ⊢ codeAt veneerAddr (leBytes32 absLongThunkLdrX16) :=
    Entails.trans hthunk (Entails.trans (Entails.of_eq hcode_split) (sepConj_elim_left _ _))
  have hcode1 : ctx ⊢ codeAt (veneerAddr + 4#64) (leBytes32 absLongThunkBrX16) :=
    Entails.trans hthunk (Entails.trans (Entails.of_eq hcode_split)
      (Entails.trans (sepConj_elim_right _ _) (sepConj_elim_left _ _)))
  have hcode2 : ctx ⊢ codeAt (veneerAddr + 8#64) (leBytes64 targetAddr) :=
    Entails.trans hthunk (Entails.trans (Entails.of_eq hcode_split)
      (Entails.trans (sepConj_elim_right _ _) (sepConj_elim_right _ _)))
  refine AbiCallOk.def_iff.mpr fun rb cap hsp hcap => ?_
  -- Convert a persistent copy of `codeAt (veneerAddr + 8#64)` into `ptsTo .discarded` via `bupd`
  have hdup : (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ⊢
      |==> (ctx ∗ regsOwn rb ∗ ptsTo (veneerAddr + 8#64) .discarded (leBytes64 targetAddr) ∗
        (StackBelow rb.sp cap ∗ spec.pre rb)) := by
    have hc : ctx ⊢ (codeAt (veneerAddr + 8#64) (leBytes64 targetAddr) ∗ ctx) :=
      extract_pers hcode2
    have hb : (codeAt (veneerAddr + 8#64) (leBytes64 targetAddr) ∗ ctx) ⊢
        |==> (ptsTo (veneerAddr + 8#64) .discarded (leBytes64 targetAddr) ∗ ctx) :=
      Entails.trans
        (sepConj_mono_left ctx
          (codeAt_to_ptsTo_discarded (veneerAddr + 8#64) (leBytes64 targetAddr)))
        (bupd_frame_r _ ctx)
    have hb_all : (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ⊢
        |==> ((ptsTo (veneerAddr + 8#64) .discarded (leBytes64 targetAddr) ∗ ctx) ∗
          (regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)) :=
      Entails.trans (sepConj_mono_left _ (Entails.trans hc hb)) (bupd_frame_r _ _)
    refine Entails.trans hb_all (bupd_mono ?_)
    rw [sepConj_comm (ptsTo (veneerAddr + 8#64) .discarded (leBytes64 targetAddr)) ctx,
        sepConj_assoc ctx, ← sepConj_assoc (ptsTo (veneerAddr + 8#64) .discarded (leBytes64 targetAddr)),
        sepConj_comm (ptsTo (veneerAddr + 8#64) .discarded (leBytes64 targetAddr)) (regsOwn rb),
        sepConj_assoc (regsOwn rb)]
    exact Entails.rfl
  refine Reaches.bupd_left hdup ?_
  -- Step 1: `ldr x16, #8` (`0x58000050`)
  let rbT : MachineRegs := { rb with x16 := targetAddr }
  refine Reaches.step_mem_read_in_ctx (nextPc := veneerAddr + 4#64) (rb' := rbT)
      hcode0 halign4 decode_absLongThunkLdrX16 ?_ ?_
  · intro s hrun hpc hrb hcan _ hread8
    have hcan8 : s.mem.canRead (veneerAddr + 8#64) 8 = true := by simpa using hcan
    have hval64 : s.mem.read64 (veneerAddr + 8#64) = targetAddr := by
      simpa [BitVec.add_zero] using
        (read64_eq_word64OfBytesLE s.mem (veneerAddr + 8#64) (leBytes64 targetAddr) 0
          hread8 (by simp)).trans (Carbon.word64OfBytesLE_leBytes64 targetAddr)
    have hs' : Program.pureMem.evalInst (.ldrLit .W64 false (.gpr 16#5) 8#64) s =
        (s.writeReg .W64 (.gpr 16#5) targetAddr).advancePC := by
      change execLdrLit .W64 .X64 false (.gpr 16#5) 8#64 s = _
      unfold execLdrLit
      rw [hpc]
      change (if !s.mem.canRead (veneerAddr + 8#64) 8 then _
        else (s.writeReg .W64 (.gpr 16#5) (s.mem.read64 (veneerAddr + 8#64))).advancePC) = _
      rw [hcan8, hval64]; rfl
    dsimp only
    rw [hs']
    exact ⟨hrun, by change s.pc + 4#64 = veneerAddr + 4#64; rw [hpc],
      by rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg, hrb]; rfl,
      rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩
  · -- Drop the temporary `ptsTo` copy and step `br x16` (`0xd61f0200`)
    have hdrop : (ctx ∗ regsOwn rbT ∗
        ptsTo (veneerAddr + 8#64) .discarded (leBytes64 targetAddr) ∗
        (StackBelow rb.sp cap ∗ spec.pre rb)) ⊢
        (ctx ∗ regsOwn rbT ∗ (StackBelow rb.sp cap ∗ spec.pre rb)) :=
      sepConj_mono_right ctx (sepConj_mono_right (regsOwn rbT) (sepConj_elim_right _ _))
    refine Reaches.mono_pre hdrop ?_
    have hev_br :
        evalPureInstr? (veneerAddr + 4#64) (.br (.gpr 16#5)) rbT = some (targetAddr, rbT) := rfl
    refine Reaches.step_pure_in_ctx hcode1 (align4_add4 halign4) decode_absLongThunkBrX16 hev_br ?_
    have hsp_eq : rbT.sp = rb.sp := rfl
    rw [← hx16.1 rb targetAddr, ← hsp_eq]
    refine Reaches.mono_post ?_ (AbiCallOk.def_iff.mp hok rbT cap hsp hcap)
    intro pc'
    have hx30_eq : rbT.x30 = rb.x30 := rfl
    rw [hx30_eq, hsp_eq]
    refine sepConj_mono_right _ (sepExists_mono fun rb' => ?_)
    rw [hx16.2 rb rb' targetAddr]
    have hcs_eq : CalleeSavedPreservedFor flavor rbT rb' = CalleeSavedPreservedFor flavor rb rb' :=
      propext (calleeSavedPreservedFor_with_x16_left flavor rb rb' targetAddr)
    rw [hcs_eq]
    exact Entails.rfl

/-- Lift `AbiCallOk onExit targetAddr ctx spec` across `ctx ⊢ VeneerLoaded veneerAddr targetAddr`
    (handling both the 4-byte `B targetAddr` trampoline and the 16-byte `__AArch64AbsLongThunk`),
    assuming `spec.FrameX16` and `targetAddr.toNat % 4 = 0` (no alignment assumption on
    `veneerAddr` required!). -/
theorem veneerLoaded_abiCallOk_of_targetAlign {onExit : ProcessOutcome → Prop}
    {veneerAddr targetAddr : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {spec : AbiSpec} {flavor : AbiFlavor}
    (hven : ctx ⊢ VeneerLoaded veneerAddr targetAddr)
    (hx16 : spec.FrameX16)
    (htarget_align : targetAddr.toNat % 4 = 0)
    (hok : AbiCallOk onExit targetAddr ctx spec flavor) :
    AbiCallOk onExit veneerAddr ctx spec flavor := by
  refine AbiCallOk.def_iff.mpr fun rb cap hsp hcap => ?_
  have hdup : (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ⊢
      ∃ₛ slice, ⌜veneerRealizesSlice veneerAddr targetAddr slice = true⌝ ∗
        ((codeAt veneerAddr slice ∗ ctx) ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
    have hc : (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ⊢
        (VeneerLoaded veneerAddr targetAddr ∗
          (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)) :=
      extract_pers (Entails.trans (sepConj_elim_left ctx _) hven)
    refine Entails.trans hc ?_
    unfold VeneerLoaded
    rw [sepExists_sepConj_left]
    refine sepExists_mono fun slice => ?_
    rw [sepConj_assoc, ← sepConj_assoc (codeAt veneerAddr slice) ctx]
    exact Entails.rfl
  refine Reaches.mono_pre hdup (Reaches.exists_left fun slice => Reaches.pure_left fun hreal => ?_)
  let ctx' := codeAt veneerAddr slice ∗ ctx
  have hok' : AbiCallOk onExit targetAddr ctx' spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  rcases veneerRealizesSlice_sound hreal with ⟨halign8, rfl⟩ | ⟨hrange, rfl⟩
  · exact AbiCallOk.def_iff.mp (absLongThunk_abiCallOk hx16 halign8 (sepConj_elim_left _ ctx) hok') rb cap hsp hcap
  · have halign4 := align4_of_branchInRange_and_target hrange htarget_align
    exact AbiCallOk.def_iff.mp (AbiCallOk.of_branchWord_trampoline (ctx := ctx')
      (sepConj_elim_left _ ctx) halign4 (by decide) hrange hok') rb cap hsp hcap

/-- Lift `AbiCallOk onExit targetAddr ctx spec` across `ctx ⊢ VeneerLoaded veneerAddr targetAddr`
    (handling both the 4-byte `B` trampoline and the 16-byte `__AArch64AbsLongThunk`),
    with `veneerAddr.toNat % 4 = 0` discharged by `decide` on concrete veneer addresses. -/
theorem veneerLoaded_abiCallOk {onExit : ProcessOutcome → Prop}
    {veneerAddr targetAddr : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {spec : AbiSpec} {flavor : AbiFlavor}
    (hven : ctx ⊢ VeneerLoaded veneerAddr targetAddr)
    (hx16 : spec.FrameX16)
    (hok : AbiCallOk onExit targetAddr ctx spec flavor)
    (halign : veneerAddr.toNat % 4 = 0 := by decide) :
    AbiCallOk onExit veneerAddr ctx spec flavor := by
  refine AbiCallOk.def_iff.mpr fun rb cap hsp hcap => ?_
  have hdup : (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ⊢
      ∃ₛ slice, ⌜veneerRealizesSlice veneerAddr targetAddr slice = true⌝ ∗
        ((codeAt veneerAddr slice ∗ ctx) ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
    have hc : (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ⊢
        (VeneerLoaded veneerAddr targetAddr ∗
          (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)) :=
      extract_pers (Entails.trans (sepConj_elim_left ctx _) hven)
    refine Entails.trans hc ?_
    unfold VeneerLoaded
    rw [sepExists_sepConj_left]
    refine sepExists_mono fun slice => ?_
    rw [sepConj_assoc, ← sepConj_assoc (codeAt veneerAddr slice) ctx]
    exact Entails.rfl
  refine Reaches.mono_pre hdup (Reaches.exists_left fun slice => Reaches.pure_left fun hreal => ?_)
  let ctx' := codeAt veneerAddr slice ∗ ctx
  have hok' : AbiCallOk onExit targetAddr ctx' spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  rcases veneerRealizesSlice_sound hreal with ⟨halign8, rfl⟩ | ⟨hrange, rfl⟩
  · exact AbiCallOk.def_iff.mp (absLongThunk_abiCallOk hx16 halign8 (sepConj_elim_left _ ctx) hok') rb cap hsp hcap
  · exact AbiCallOk.def_iff.mp (AbiCallOk.of_branchWord_trampoline (ctx := ctx')
      (sepConj_elim_left _ ctx) halign (by decide) hrange hok') rb cap hsp hcap

/-- Step a relocated `BL` instruction (`r.kind = .call26`, `r.addend = 0`) at `(atom, off)` via
    `AbiCallOk onExit (pl.callTarget atom.id off r.target) ctx spec`, advancing to `pc + 4#64`. -/
theorem step_atom_call26 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .call26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (word32OfBytesLE atom.bytes off) &&& 0xfc000000#32 = 0x94000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTarget atom.id off r.target) ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
          spec.post { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
        spec.pre { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } ∗ R)
      post := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have hstand : isStandaloneRelocOffset atom off = true :=
    isStandaloneRelocOffset_of_kind hrel
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
  have hs := codeAtomRealizesSlice_standaloneReloc hreal hrel hstand
  rcases hs with ⟨hoff_align, hoff_bound, hsr, _⟩
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  simp only [singleRelocRealizesWord, hkind, hndef, hadd, LinkPlacement.resolveTarget_zero,
    Bool.false_eq_true, ↓reduceIte, Bool.and_eq_true, branchInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, hwElf⟩
  have hdest_eq : (pl.veneerAt atom.id off).getD (pl.targetBase r.target) =
      pl.callTarget atom.id off r.target := rfl
  rw [hdest_eq] at hrange hwElf
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.branchWord (word32OfBytesLE atom.bytes off)
          (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (pl.callTarget atom.id off r.target))) := by
    rw [← hwElf]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hok' : AbiCallOk onExit (pl.callTarget atom.id off r.target)
      (codeAt (pl.atomAddr atom.id) slice ∗ ctx) spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  exact AbiCallOk.step_branchWord_bl hcode halign_pc hw0 hrange hsp hcap hok'
    (fun rb' hcs => Reaches.mono_pre drop_slice_ctx (hcont rb' hcs))

/-- `FrameX30` convenience wrapper around `step_atom_call26` avoiding `{ rb with x30 := pc + 4 }`
    in `spec.pre` and `spec.post`. -/
theorem step_atom_call26_frameX30 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .call26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (word32OfBytesLE atom.bytes off) &&& 0xfc000000#32 = 0x94000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTarget atom.id off r.target) ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post := by
  rw [← hx30.1 rb ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)]
  refine step_atom_call26 hctx hrel hkind hadd hndef hw0 halign_atom hsp hcap hok
    (fun rb' hcs => ?_)
  rw [hx30.2 rb rb' ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)]
  exact hcont rb' hcs

/-- Close a relocated tail-call `B` instruction (`r.kind = .jump26`, `r.addend = 0`) at
    `(atom, off)` via `AbiCallOk onExit (pl.callTarget atom.id off r.target) ctx spec`. -/
theorem step_atom_tail_jump26 {onExit : ProcessOutcome → Prop}
    {ctx : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .jump26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (word32OfBytesLE atom.bytes off) &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTarget atom.id off r.target) ctx spec flavor) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
      (fun pc' => ⌜pc' = rb.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have hstand : isStandaloneRelocOffset atom off = true :=
    isStandaloneRelocOffset_of_kind hrel
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
  have hs := codeAtomRealizesSlice_standaloneReloc hreal hrel hstand
  rcases hs with ⟨hoff_align, hoff_bound, hsr, _⟩
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  simp only [singleRelocRealizesWord, hkind, hndef, hadd, LinkPlacement.resolveTarget_zero,
    Bool.false_eq_true, ↓reduceIte, Bool.and_eq_true, branchInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, hwElf⟩
  have hdest_eq : (pl.veneerAt atom.id off).getD (pl.targetBase r.target) =
      pl.callTarget atom.id off r.target := rfl
  rw [hdest_eq] at hrange hwElf
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.branchWord (word32OfBytesLE atom.bytes off)
          (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (pl.callTarget atom.id off r.target))) := by
    rw [← hwElf]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hdec := decode_branchWord_b hw0 hrange
  have hok' : AbiCallOk onExit (pl.callTarget atom.id off r.target)
      (codeAt (pl.atomAddr atom.id) slice ∗ ctx) spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  exact AbiCallOk.tail_call_b hcode halign_pc hdec hsp hcap hok'

/-- Step a relocated `BL` instruction (`r.kind = .call26`, arbitrary `r.addend`) at `(atom, off)`
    via `AbiCallOk onExit (pl.callTargetAddend atom.id off r.target r.addend) ctx spec`. -/
theorem step_atom_call26_addend {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .call26 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (word32OfBytesLE atom.bytes off) &&& 0xfc000000#32 = 0x94000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTargetAddend atom.id off r.target r.addend) ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
          spec.post { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
        spec.pre { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } ∗ R)
      post := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have hstand : isStandaloneRelocOffset atom off = true :=
    isStandaloneRelocOffset_of_kind hrel
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
  have hs := codeAtomRealizesSlice_standaloneReloc hreal hrel hstand
  rcases hs with ⟨hoff_align, hoff_bound, hsr, _⟩
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  simp only [singleRelocRealizesWord, hkind, hndef,
    Bool.false_eq_true, ↓reduceIte, Bool.and_eq_true, branchInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, hwElf⟩
  have hdest_eq : (pl.veneerAt atom.id off).getD (pl.resolveTarget r.target r.addend) =
      pl.callTargetAddend atom.id off r.target r.addend := rfl
  rw [hdest_eq] at hrange hwElf
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.branchWord (word32OfBytesLE atom.bytes off)
          (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (pl.callTargetAddend atom.id off r.target r.addend))) := by
    rw [← hwElf]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hok' : AbiCallOk onExit (pl.callTargetAddend atom.id off r.target r.addend)
      (codeAt (pl.atomAddr atom.id) slice ∗ ctx) spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  exact AbiCallOk.step_branchWord_bl hcode halign_pc hw0 hrange hsp hcap hok'
    (fun rb' hcs => Reaches.mono_pre drop_slice_ctx (hcont rb' hcs))

/-- `FrameX30` convenience wrapper around `step_atom_call26_addend`. -/
theorem step_atom_call26_addend_frameX30 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .call26 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (word32OfBytesLE atom.bytes off) &&& 0xfc000000#32 = 0x94000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTargetAddend atom.id off r.target r.addend) ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post := by
  rw [← hx30.1 rb ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)]
  refine step_atom_call26_addend hctx hrel hkind hndef hw0 halign_atom hsp hcap hok
    (fun rb' hcs => ?_)
  rw [hx30.2 rb rb' ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)]
  exact hcont rb' hcs

/-- Close a relocated tail-call `B` instruction (`r.kind = .jump26`, arbitrary `r.addend`) at
    `(atom, off)` via `AbiCallOk onExit (pl.callTargetAddend atom.id off r.target r.addend) ctx spec`. -/
theorem tail_atom_jump26_addend {onExit : ProcessOutcome → Prop}
    {ctx : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .jump26 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (word32OfBytesLE atom.bytes off) &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTargetAddend atom.id off r.target r.addend) ctx spec flavor) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
      (fun pc' => ⌜pc' = rb.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have hstand : isStandaloneRelocOffset atom off = true :=
    isStandaloneRelocOffset_of_kind hrel
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
      (by rw [hkind]; decide) (by rw [hkind]; decide)
  have hs := codeAtomRealizesSlice_standaloneReloc hreal hrel hstand
  rcases hs with ⟨hoff_align, hoff_bound, hsr, _⟩
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  simp only [singleRelocRealizesWord, hkind, hndef,
    Bool.false_eq_true, ↓reduceIte, Bool.and_eq_true, branchInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, hwElf⟩
  have hdest_eq : (pl.veneerAt atom.id off).getD (pl.resolveTarget r.target r.addend) =
      pl.callTargetAddend atom.id off r.target r.addend := rfl
  rw [hdest_eq] at hrange hwElf
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.branchWord (word32OfBytesLE atom.bytes off)
          (pl.atomAddr atom.id + BitVec.ofNat 64 off)
          (pl.callTargetAddend atom.id off r.target r.addend))) := by
    rw [← hwElf]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hdec := decode_branchWord_b hw0 hrange
  have hok' : AbiCallOk onExit (pl.callTargetAddend atom.id off r.target r.addend)
      (codeAt (pl.atomAddr atom.id) slice ∗ ctx) spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  exact AbiCallOk.tail_call_b hcode halign_pc hdec hsp hcap hok'

/-- Step a non-relocated indirect call `BLR Xn` at `(atom, off)` via
    `AbiCallOk onExit entry ctx spec`, advancing to `pc + 4#64`. -/
theorem step_atom_blr {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {rn : Reg}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (word32OfBytesLE atom.bytes off) = some (.blr rn) := by decide)
    (htarget : rb.readReg64 rn = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
          spec.post { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
        spec.pre { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } ∗ R)
      post := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  have hw_eq := codeAtomRealizesSlice_noReloc hreal hoff_align hoff_bound hnone
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (word32OfBytesLE atom.bytes off)) := by
    rw [← hw_eq]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hok' : AbiCallOk onExit entry (codeAt (pl.atomAddr atom.id) slice ∗ ctx) spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  exact AbiCallOk.step_blr hcode halign_pc hdec htarget hsp hcap hok'
    (fun rb' hcs => Reaches.mono_pre drop_slice_ctx (hcont rb' hcs))

/-- `FrameX30` convenience wrapper around `step_atom_blr` avoiding `{ rb with x30 := pc + 4 }`
    in `spec.pre` and `spec.post`. -/
theorem step_atom_blr_frameX30 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {rn : Reg}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (word32OfBytesLE atom.bytes off) = some (.blr rn) := by decide)
    (htarget : rb.readReg64 rn = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post := by
  rw [← hx30.1 rb ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)]
  refine step_atom_blr hctx hoff_align hoff_bound hnone halign_atom hdec htarget hsp hcap hok
    (fun rb' hcs => ?_)
  rw [hx30.2 rb rb' ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)]
  exact hcont rb' hcs

/-- Step a non-relocated intra-atom direct call `BL imm` at `(atom, off)` via
    `AbiCallOk onExit entry ctx spec`, advancing to `pc + 4#64`. -/
theorem step_atom_bl_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {imm : BitVec 64}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (word32OfBytesLE atom.bytes off) = some (.bl imm) := by decide)
    (htarget : (pl.atomAddr atom.id + BitVec.ofNat 64 off) + imm = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
          spec.post { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
        spec.pre { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } ∗ R)
      post := by
  have himm : imm = entry - (pl.atomAddr atom.id + BitVec.ofNat 64 off) := by
    rw [← htarget, BitVec.add_comm, BitVec.add_sub_cancel]
  rw [himm] at hdec
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  have hw_eq := codeAtomRealizesSlice_noReloc hreal hoff_align hoff_bound hnone
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (word32OfBytesLE atom.bytes off)) := by
    rw [← hw_eq]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hok' : AbiCallOk onExit entry (codeAt (pl.atomAddr atom.id) slice ∗ ctx) spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  exact AbiCallOk.step_bl hcode halign_pc hdec hsp hcap hok'
    (fun rb' hcs => Reaches.mono_pre drop_slice_ctx (hcont rb' hcs))

/-- `FrameX30` convenience wrapper around `step_atom_bl_noReloc`. -/
theorem step_atom_bl_noReloc_frameX30 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {imm : BitVec 64}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (word32OfBytesLE atom.bytes off) = some (.bl imm) := by decide)
    (htarget : (pl.atomAddr atom.id + BitVec.ofNat 64 off) + imm = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post := by
  rw [← hx30.1 rb ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)]
  refine step_atom_bl_noReloc hctx hoff_align hoff_bound hnone halign_atom hdec htarget
    hsp hcap hok (fun rb' hcs => ?_)
  rw [hx30.2 rb rb' ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)]
  exact hcont rb' hcs

/-- Close a non-relocated indirect tail-call `BR Xn` at `(atom, off)` via
    `AbiCallOk onExit entry ctx spec`. -/
theorem step_atom_tail_br {onExit : ProcessOutcome → Prop}
    {ctx : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {off : Nat} {rn : Reg}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ atom.bytes.length := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (word32OfBytesLE atom.bytes off) = some (.br rn) := by decide)
    (htarget : rb.readReg64 rn = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
      (fun pc' => ⌜pc' = rb.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') := by
  refine reaches_with_codeAtomLoaded hctx fun slice hreal => ?_
  have hb := codeAtomRealizesSlice_bounds hreal
  have halign_pc := atomOffset_align4 hb.2.2.1 hoff_align halign_atom
  have hw_eq := codeAtomRealizesSlice_noReloc hreal hoff_align hoff_bound hnone
  have hcode : (codeAt (pl.atomAddr atom.id) slice ∗ ctx) ⊢
      codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off)
        (leBytes32 (word32OfBytesLE atom.bytes off)) := by
    rw [← hw_eq]
    exact Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_slice (by omega) (by omega))
  have hok' : AbiCallOk onExit entry (codeAt (pl.atomAddr atom.id) slice ∗ ctx) spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  exact AbiCallOk.tail_call_br hcode halign_pc hdec htarget hsp hcap hok'

/-! ## 5. Secondary Placed-Atom Bridges (COMDAT Twins & Shared `.rodata` Subslices) -/

private theorem dataAtomRealizesBytes_unique (atom : ObjDataAtom) (pl : LinkPlacement)
    (base : BitVec 64) :
    ∀ (fuel off : Nat) (atomRest s1 s2 : List (BitVec 8)),
      s1.length = atom.size - off →
      s2.length = atom.size - off →
      dataAtomRealizesBytes atom pl base fuel off atomRest s1 = true →
      dataAtomRealizesBytes atom pl base fuel off atomRest s2 = true →
      s1 = s2
  | 0, off, _, s1, s2, hs1, hs2, h1, _ => by
    simp only [dataAtomRealizesBytes, decide_eq_true_eq] at h1
    have h0 : atom.size - off = 0 := by omega
    exact (List.eq_nil_of_length_eq_zero (hs1.trans h0)).trans
      (List.eq_nil_of_length_eq_zero (hs2.trans h0)).symm
  | fuel + 1, off, atomRest, s1, s2, hs1, hs2, h1, h2 => by
    simp only [dataAtomRealizesBytes] at h1 h2
    by_cases hge : off ≥ atom.size
    · have h0 : atom.size - off = 0 := by omega
      exact (List.eq_nil_of_length_eq_zero (hs1.trans h0)).trans
        (List.eq_nil_of_length_eq_zero (hs2.trans h0)).symm
    · simp only [hge, ↓reduceIte] at h1 h2
      cases hrel : relocSiteAt atom.relocs off with
      | none =>
        simp only [hrel, Bool.and_eq_true, beq_iff_eq] at h1 h2
        cases s1 with
        | nil => simp at hs1; omega
        | cons b1 r1 =>
          cases s2 with
          | nil => simp at hs2; omega
          | cons b2 r2 =>
            have hb : b1 = b2 := h1.1.trans h2.1.symm
            have hr : r1 = r2 :=
              dataAtomRealizesBytes_unique atom pl base fuel (off + 1) atomRest.tail r1 r2
                (by simp at hs1; omega) (by simp at hs2; omega) h1.2 h2.2
            rw [hb, hr]
      | some r =>
        simp only [hrel] at h1 h2
        cases hk : r.kind <;>
          simp only [hk, Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at h1 h2 <;>
          try contradiction
        · -- prel32
          rcases h1 with ⟨⟨⟨_, _⟩, htake1⟩, hrec1⟩
          rcases h2 with ⟨⟨⟨_, _⟩, htake2⟩, hrec2⟩
          have htake : s1.take 4 = s2.take 4 := htake1.trans htake2.symm
          have hdrop : s1.drop 4 = s2.drop 4 :=
            dataAtomRealizesBytes_unique atom pl base fuel (off + 4) (atomRest.drop 4)
              (s1.drop 4) (s2.drop 4) (by simp [hs1]; omega) (by simp [hs2]; omega) hrec1 hrec2
          rw [← List.take_append_drop 4 s1, ← List.take_append_drop 4 s2, htake, hdrop]
        · -- abs64
          rcases h1 with ⟨⟨_, htake1⟩, hrec1⟩
          rcases h2 with ⟨⟨_, htake2⟩, hrec2⟩
          have htake : s1.take 8 = s2.take 8 := htake1.trans htake2.symm
          have hdrop : s1.drop 8 = s2.drop 8 :=
            dataAtomRealizesBytes_unique atom pl base fuel (off + 8) (atomRest.drop 8)
              (s1.drop 8) (s2.drop 8) (by simp [hs1]; omega) (by simp [hs2]; omega) hrec1 hrec2
          rw [← List.take_append_drop 8 s1, ← List.take_append_drop 8 s2, htake, hdrop]
        · -- abs32
          rcases h1 with ⟨⟨_, htake1⟩, hrec1⟩
          rcases h2 with ⟨⟨_, htake2⟩, hrec2⟩
          have htake : s1.take 4 = s2.take 4 := htake1.trans htake2.symm
          have hdrop : s1.drop 4 = s2.drop 4 :=
            dataAtomRealizesBytes_unique atom pl base fuel (off + 4) (atomRest.drop 4)
              (s1.drop 4) (s2.drop 4) (by simp [hs1]; omega) (by simp [hs2]; omega) hrec1 hrec2
          rw [← List.take_append_drop 4 s1, ← List.take_append_drop 4 s2, htake, hdrop]

/-- `dataAtomRealizesSlice atom pl` uniquely determines the realized byte slice. -/
theorem dataAtomRealizesSlice_unique {atom : ObjDataAtom} {pl : LinkPlacement}
    {s1 s2 : List (BitVec 8)}
    (h1 : dataAtomRealizesSlice atom pl s1 = true)
    (h2 : dataAtomRealizesSlice atom pl s2 = true) :
    s1 = s2 := by
  unfold dataAtomRealizesSlice at h1 h2
  simp only [Bool.and_eq_true, beq_iff_eq] at h1 h2
  exact dataAtomRealizesBytes_unique atom pl (pl.atomAddr atom.id) atom.size 0 atom.bytes s1 s2
    (by omega) (by omega) h1.2 h2.2

/-- Derive `RODataAtomLoaded secondary pl` from a primary `RODataAtomLoaded primary pl` covering a
    shared or suffix-merged read-only slice `[primaryBase + off, primaryBase + off + secondary.size)`. -/
theorem RODataAtomLoaded.of_subslice {primary secondary : ObjDataAtom} {pl : LinkPlacement}
    {primarySlice : List (BitVec 8)} {off : Nat}
    (hprim : dataAtomRealizesSlice primary pl primarySlice = true)
    (haddr : pl.atomAddr secondary.id = pl.atomAddr primary.id + BitVec.ofNat 64 off := by decide)
    (hsub : off + secondary.size ≤ primary.size := by decide)
    (hsec : dataAtomRealizesSlice secondary pl ((primarySlice.drop off).take secondary.size) = true :=
      by decide) :
    RODataAtomLoaded primary pl ⊢ RODataAtomLoaded secondary pl := by
  unfold RODataAtomLoaded
  apply sepExists_elim
  intro sl
  apply pure_sepConj_elim_left
  intro hsl
  have heq : sl = primarySlice := dataAtomRealizesSlice_unique hsl hprim
  rw [heq]
  have hb := dataAtomRealizesSlice_bounds hprim
  have hpts := ptsTo_discarded_subslice (base := pl.atomAddr primary.id) (bs := primarySlice)
    (off := off) (len := secondary.size) (by omega) (by omega)
  rw [← haddr] at hpts
  exact Entails.trans hpts
    (Entails.trans (pure_sepConj_intro_left hsec Entails.rfl)
      (sepExists_intro
        (fun s => ⌜dataAtomRealizesSlice secondary pl s = true⌝ ∗
          ptsTo (pl.atomAddr secondary.id) .discarded s)
        ((primarySlice.drop off).take secondary.size)))

/-- Computable per-word relocation equivalence check between two placed `CodeAtom`s at `off`. -/
def singleRelocEquivUnder (id1 id2 : AtomId) (pl : LinkPlacement) (off : Nat)
    (o1 o2 : Option RelocSite) : Bool :=
  match o1, o2 with
  | none, none => true
  | some r1, some r2 =>
    r1.kind == r2.kind &&
    pl.resolveTarget r1.target r1.addend == pl.resolveTarget r2.target r2.addend &&
    pl.gotSlot r1.target == pl.gotSlot r2.target &&
    pl.isUndefWeakTarget r1.target == pl.isUndefWeakTarget r2.target &&
    pl.veneerAt id1 off == pl.veneerAt id2 off
  | _, _ => false

/-- Computable word-loop equivalence check between COMDAT-merged `CodeAtom`s `a1` and `a2` under `pl`. -/
def codeAtomsEquivWords (a1 a2 : CodeAtom) (pl : LinkPlacement) : Nat → Nat → Bool
  | 0, _ => true
  | 1, off =>
    singleRelocEquivUnder a1.id a2.id pl off (relocSiteAt a1.relocs off) (relocSiteAt a2.relocs off)
  | k' + 2, off =>
    match relaxableAdrpAddAt a1 off, relaxableAdrpAddAt a2 off with
    | some (rd1, r1), some (rd2, r2) =>
      rd1 == rd2 &&
      pl.resolveTarget r1.target r1.addend == pl.resolveTarget r2.target r2.addend &&
      codeAtomsEquivWords a1 a2 pl k' (off + 8)
    | none, none =>
      match relaxableGotPairAt a1 off, relaxableGotPairAt a2 off with
      | some (rd1, r1), some (rd2, r2) =>
        rd1 == rd2 &&
        pl.targetBase r1.target == pl.targetBase r2.target &&
        pl.gotSlot r1.target == pl.gotSlot r2.target &&
        codeAtomsEquivWords a1 a2 pl k' (off + 8)
      | none, none =>
        match relaxableTlsIePairAt a1 off, relaxableTlsIePairAt a2 off with
        | some (rd1, r1), some (rd2, r2) =>
          rd1 == rd2 &&
          pl.targetBase r1.target == pl.targetBase r2.target &&
          pl.gotSlot r1.target == pl.gotSlot r2.target &&
          codeAtomsEquivWords a1 a2 pl k' (off + 8)
        | none, none =>
          singleRelocEquivUnder a1.id a2.id pl off
            (relocSiteAt a1.relocs off) (relocSiteAt a2.relocs off) &&
          codeAtomsEquivWords a1 a2 pl (k' + 1) (off + 4)
        | _, _ => false
      | _, _ => false
    | _, _ => false
termination_by structural n => n

/-- Computable equivalence check showing that any slice realizing `a1` under `pl` also realizes `a2`. -/
def codeAtomsEquivUnder (a1 a2 : CodeAtom) (pl : LinkPlacement) : Bool :=
  pl.atomAddr a1.id == pl.atomAddr a2.id &&
  (pl.atomAddr a2.id).toNat % Nat.max a2.align 4 == 0 &&
  a1.bytes == a2.bytes &&
  a2.relocs.all (fun r => r.offset % 4 == 0 && decide (r.offset + 4 ≤ a2.bytes.length)) &&
  codeAtomsEquivWords a1 a2 pl (a1.bytes.length / 4) 0

private theorem singleRelocRealizesWord_of_equiv {id1 id2 : AtomId} {pl : LinkPlacement}
    {pc : BitVec 64} {off : Nat} {w0 wElf : BitVec 32} {o1 o2 : Option RelocSite} :
    singleRelocEquivUnder id1 id2 pl off o1 o2 = true →
    (match o1 with | none => wElf == w0 | some r => singleRelocRealizesWord id1 pl pc off w0 wElf r) =
    (match o2 with | none => wElf == w0 | some r => singleRelocRealizesWord id2 pl pc off w0 wElf r) := by
  intro heq
  cases o1 <;> cases o2 <;> simp only [singleRelocEquivUnder] at heq ⊢
  · contradiction
  · contradiction
  · rename_i r1 r2
    simp only [Bool.and_eq_true, beq_iff_eq] at heq
    rcases heq with ⟨⟨⟨⟨hk, ht⟩, hg⟩, hw⟩, hv⟩
    unfold singleRelocRealizesWord
    rw [hk, ht, hg, hw, hv]

private theorem codeAtomRealizesWords_of_equivWords (a1 a2 : CodeAtom) (pl : LinkPlacement)
    (base : BitVec 64) :
    ∀ (n off : Nat) (atomRest sliceRest : List (BitVec 8)),
      codeAtomsEquivWords a1 a2 pl n off = true →
      codeAtomRealizesWords a1 pl base n off atomRest sliceRest =
        codeAtomRealizesWords a2 pl base n off atomRest sliceRest
  | 0, _, _, _, _ => rfl
  | 1, off, atomRest, sliceRest, heq => by
    simp only [codeAtomsEquivWords] at heq
    simp only [codeAtomRealizesWords]
    exact singleRelocRealizesWord_of_equiv heq
  | k' + 2, off, atomRest, sliceRest, heq => by
    simp only [codeAtomsEquivWords] at heq
    simp only [codeAtomRealizesWords]
    cases h1 : relaxableAdrpAddAt a1 off <;> cases h2 : relaxableAdrpAddAt a2 off <;>
      simp only [h1, h2] at heq ⊢
    · cases g1 : relaxableGotPairAt a1 off <;> cases g2 : relaxableGotPairAt a2 off <;>
        simp only [g1, g2] at heq ⊢
      · cases t1 : relaxableTlsIePairAt a1 off <;> cases t2 : relaxableTlsIePairAt a2 off <;>
          simp only [t1, t2] at heq ⊢
        · simp only [Bool.and_eq_true] at heq
          exact congr
            (congrArg (· && ·) (singleRelocRealizesWord_of_equiv heq.1))
            (codeAtomRealizesWords_of_equivWords a1 a2 pl base (k' + 1) (off + 4)
              (List.drop 4 atomRest) (List.drop 4 sliceRest) heq.2)
        · contradiction
        · contradiction
        · rename_i p1 p2
          rcases p1 with ⟨rd1, r1⟩; rcases p2 with ⟨rd2, r2⟩
          simp only [Bool.and_eq_true, beq_iff_eq] at heq
          rcases heq with ⟨⟨⟨hrd, hs⟩, hg⟩, hrest⟩
          rw [hs, hg, codeAtomRealizesWords_of_equivWords a1 a2 pl base k' (off + 8) _ _ hrest]
      · contradiction
      · contradiction
      · rename_i p1 p2
        rcases p1 with ⟨rd1, r1⟩; rcases p2 with ⟨rd2, r2⟩
        simp only [Bool.and_eq_true, beq_iff_eq] at heq
        rcases heq with ⟨⟨⟨hrd, hs⟩, hg⟩, hrest⟩
        rw [hrd, hs, hg, codeAtomRealizesWords_of_equivWords a1 a2 pl base k' (off + 8) _ _ hrest]
    · contradiction
    · contradiction
    · rename_i p1 p2
      rcases p1 with ⟨rd1, r1⟩; rcases p2 with ⟨rd2, r2⟩
      simp only [Bool.and_eq_true, beq_iff_eq] at heq
      rcases heq with ⟨⟨hrd, ht⟩, hrest⟩
      rw [hrd, ht, codeAtomRealizesWords_of_equivWords a1 a2 pl base k' (off + 8) _ _ hrest]
termination_by structural n => n

/-- Derive `CodeAtomLoaded secondary pl` directly from a COMDAT-twin `CodeAtomLoaded primary pl`
    whenever `codeAtomsEquivUnder primary secondary pl = true` (`by decide`). -/
theorem CodeAtomLoaded.of_equiv {primary secondary : CodeAtom} {pl : LinkPlacement}
    (heq : codeAtomsEquivUnder primary secondary pl = true := by decide) :
    CodeAtomLoaded primary pl ⊢ CodeAtomLoaded secondary pl := by
  unfold codeAtomsEquivUnder at heq
  simp only [Bool.and_eq_true, beq_iff_eq] at heq
  rcases heq with ⟨⟨⟨⟨haddr, halign2⟩, hbytes⟩, hrel2⟩, hwords⟩
  unfold CodeAtomLoaded
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal1
  have hreal2 : codeAtomRealizesSlice secondary pl slice = true := by
    unfold codeAtomRealizesSlice at hreal1 ⊢
    simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hreal1 ⊢
    rcases hreal1 with ⟨⟨⟨⟨⟨hmod4, hslen⟩, _⟩, hbnd⟩, _⟩, hw1⟩
    refine ⟨⟨⟨⟨⟨?_, ?_⟩, halign2⟩, ?_⟩, hrel2⟩, ?_⟩
    · rwa [← hbytes]
    · rwa [← hbytes]
    · rwa [← haddr, ← hbytes]
    · rw [← haddr, ← hbytes,
        ← codeAtomRealizesWords_of_equivWords primary secondary pl (pl.atomAddr primary.id)
          (primary.bytes.length / 4) 0 primary.bytes slice hwords]
      exact hw1
  rw [haddr]
  exact Entails.trans (pure_sepConj_intro_left hreal2 Entails.rfl)
    (sepExists_intro
      (fun sl => ⌜codeAtomRealizesSlice secondary pl sl = true⌝ ∗
        codeAt (pl.atomAddr secondary.id) sl)
      slice)

/-! ## 6. Range-Local `[startOff, endOff)` Sub-Atom Ownership & Steppers (`CodeAtomRangeLoaded`) -/

/-- Persistent executable code-range ownership `[startOff, endOff)` of `atom` at
    `pl.atomAddr atom.id + BitVec.ofNat 64 startOff`, preserving the parent `atom.id`,
    `pl.atomAddr atom.id + off`, and `pl.veneerAt atom.id off` with zero placement wrapper. -/
@[expose] def CodeAtomRangeLoaded (atom : CodeAtom) (pl : LinkPlacement)
    (startOff endOff : Nat) : SepProp :=
  ∃ₛ subSlice,
    ⌜codeAtomRangeRealizesSlice atom pl startOff endOff subSlice = true⌝ ∗
    codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 startOff) subSlice

/-- `SepPersistent` instance for `CodeAtomRangeLoaded`. -/
instance instSepPersistentCodeAtomRangeLoaded (atom : CodeAtom) (pl : LinkPlacement)
    (startOff endOff : Nat) : SepPersistent (CodeAtomRangeLoaded atom pl startOff endOff) := by
  unfold CodeAtomRangeLoaded
  infer_instance

/-- `SepNoStop` instance for `CodeAtomRangeLoaded`. -/
instance instSepNoStopCodeAtomRangeLoaded (atom : CodeAtom) (pl : LinkPlacement)
    (startOff endOff : Nat) : SepNoStop (CodeAtomRangeLoaded atom pl startOff endOff) := by
  unfold CodeAtomRangeLoaded
  infer_instance

/-! ### Placement Rebinding & Dead-Symbol Masking Congruence Lemmas -/

/-- Transfer `CodeAtomLoaded callerAtom pl` to
    `CodeAtomLoaded canonAtom (rebindPlSym pl callerAtom.id canonAtom.id)` when both atoms
    share identical bytes and symbol-only relocations. -/
theorem codeAtomLoaded_rebindSym {callerAtom canonAtom : CodeAtom} {pl : LinkPlacement}
    (hbytes : callerAtom.bytes = canonAtom.bytes := by rfl)
    (hrelocs : callerAtom.relocs = canonAtom.relocs := by rfl)
    (halign : Nat.max callerAtom.align 4 % Nat.max canonAtom.align 4 = 0 := by decide)
    (hall : allSymCallRelocs canonAtom.relocs = true := by decide) :
    CodeAtomLoaded callerAtom pl ⊢
      CodeAtomLoaded canonAtom (rebindPlSym pl callerAtom.id canonAtom.id) := by
  unfold CodeAtomLoaded
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal
  have hreal' := codeAtomRealizesSlice_rebindSym hbytes hrelocs halign hall hreal
  rw [← rebindPlSym_atomAddr_self pl callerAtom.id canonAtom.id]
  exact Entails.trans (pure_sepConj_intro_left hreal' Entails.rfl)
    (sepExists_intro
      (fun sl =>
        ⌜codeAtomRealizesSlice canonAtom (rebindPlSym pl callerAtom.id canonAtom.id) sl = true⌝ ∗
        codeAt ((rebindPlSym pl callerAtom.id canonAtom.id).atomAddr canonAtom.id) sl)
      slice)

/-- `CodeAtomLoaded` is unchanged by `maskDeadSyms` when `atom` has no relocations targeting `dead`. -/
theorem codeAtomLoaded_maskDeadSyms {atom : CodeAtom} {pl : LinkPlacement} {dead : List String}
    (hno : noDeadSymRelocs dead atom.relocs = true := by decide) :
    CodeAtomLoaded atom pl = CodeAtomLoaded atom (maskDeadSyms pl dead) := by
  unfold CodeAtomLoaded
  simp only [maskDeadSyms_atomAddr, codeAtomRealizesSlice_maskDeadSyms hno]

/-- `CodeAtomRangeLoaded` is unchanged by `maskDeadSyms` when `atom` has no relocations targeting `dead`. -/
theorem codeAtomRangeLoaded_maskDeadSyms {atom : CodeAtom} {pl : LinkPlacement}
    {dead : List String} {startOff endOff : Nat}
    (hno : noDeadSymRelocs dead atom.relocs = true := by decide) :
    CodeAtomRangeLoaded atom pl startOff endOff =
      CodeAtomRangeLoaded atom (maskDeadSyms pl dead) startOff endOff := by
  unfold CodeAtomRangeLoaded
  simp only [maskDeadSyms_atomAddr, codeAtomRangeRealizesSlice_maskDeadSyms hno]

/-- `RODataAtomLoaded` is unchanged by `maskDeadSyms` when `atom` has no relocations targeting `dead`. -/
theorem roDataAtomLoaded_maskDeadSyms {atom : ObjDataAtom} {pl : LinkPlacement}
    {dead : List String}
    (hno : noDeadSymRelocs dead atom.relocs = true := by decide) :
    RODataAtomLoaded atom pl = RODataAtomLoaded atom (maskDeadSyms pl dead) := by
  unfold RODataAtomLoaded
  simp only [maskDeadSyms_atomAddr, dataAtomRealizesSlice_maskDeadSyms hno]

/-- `RWDataAtomInit` is unchanged by `maskDeadSyms` when `atom` has no relocations targeting `dead`. -/
theorem rwDataAtomInit_maskDeadSyms {atom : ObjDataAtom} {pl : LinkPlacement}
    {dead : List String}
    (hno : noDeadSymRelocs dead atom.relocs = true := by decide) :
    RWDataAtomInit atom pl = RWDataAtomInit atom (maskDeadSyms pl dead) := by
  unfold RWDataAtomInit
  simp only [maskDeadSyms_atomAddr, dataAtomRealizesSlice_maskDeadSyms hno]

/-- `BssDataAtomInit` is unchanged by `maskDeadSyms`. -/
theorem bssDataAtomInit_maskDeadSyms {atom : ObjDataAtom} {pl : LinkPlacement}
    {dead : List String} :
    BssDataAtomInit atom pl = BssDataAtomInit atom (maskDeadSyms pl dead) := rfl

/-- `GotSlotFrozen` is unchanged by `maskDeadSyms` when `tgt` is not in `dead`. -/
theorem gotSlotFrozen_maskDeadSyms {pl : LinkPlacement} {dead : List String} {tgt : TargetRef}
    (hno : noDeadSymTarget dead tgt = true := by decide) :
    GotSlotFrozen pl tgt = GotSlotFrozen (maskDeadSyms pl dead) tgt := by
  unfold GotSlotFrozen
  simp only [maskDeadSyms_gotSlot, maskDeadSyms_targetBase_of_noDead pl dead tgt hno]

/-- Single 4-byte-aligned literal instruction word `w0` at `pl.atomAddr atomId + off`. -/
@[expose] def CodeWordAt (atomId : AtomId) (pl : LinkPlacement) (off : Nat) (w0 : BitVec 32) :
    SepProp :=
  let pc := pl.atomAddr atomId + BitVec.ofNat 64 off
  ⌜pc.toNat % 4 = 0⌝ ∗ codeAt pc (leBytes32 w0)

/-- Single 4-byte-aligned relocated instruction word realizing `(w0, r)` at `pl.atomAddr atomId + off`. -/
@[expose] def CodeSingleRelocAt (atomId : AtomId) (pl : LinkPlacement) (off : Nat)
    (w0 : BitVec 32) (r : RelocSite) : SepProp :=
  let pc := pl.atomAddr atomId + BitVec.ofNat 64 off
  ∃ₛ wElf, ⌜SingleRelocProp atomId pl pc off w0 wElf r ∧ pc.toNat % 4 = 0⌝ ∗
    codeAt pc (leBytes32 wElf)

/-! ### Balanced `O(log K)` Word-Lookup Tree (`CodeWordTree`) for `CodeAtomLoaded` -/

/-- Balanced binary lookup tree of non-relocated 32-bit instruction words in a `CodeAtom`.
    Certifies `atom` once in linear `O(K + R)` time at `O(log K)` recursion depth, then resolves
    each non-relocated instruction word in `O(log K)` steps without linear `List` scans. -/
inductive CodeWordTree : Type where
  | empty : CodeWordTree
  | leaf (w? : Option (BitVec 32)) : CodeWordTree
  | branch (half : Nat) (l r : CodeWordTree) : CodeWordTree
  deriving Inhabited, Repr

/-- Look up the non-relocated 32-bit instruction word at 32-bit word index `idx = off / 4`. -/
@[expose] def CodeWordTree.lookup : CodeWordTree → Nat → Option (BitVec 32)
  | .empty, _ => none
  | .leaf w?, 0 => w?
  | .leaf _, _ + 1 => none
  | .branch half l r, idx =>
    if idx < half then l.lookup idx else r.lookup (idx - half)

/-- Tail-recursive check that relocation offsets in `rels` are `≥ prev` and non-decreasing. -/
@[expose] def relocsSortedFrom : Nat → List RelocSite → Bool
  | _, [] => true
  | prev, r :: rs =>
    if prev ≤ r.offset then relocsSortedFrom r.offset rs else false

/-- Drop leading relocations whose byte offset is strictly below `off`. -/
@[expose] def dropRelocsLt (off : Nat) : List RelocSite → List RelocSite
  | [] => []
  | r :: rs => if r.offset < off then dropRelocsLt off rs else r :: rs

/-- Check that `rels'` (already stripped of `< off` entries) has no entry at `off`. -/
@[expose] def noRelocAtHead (off : Nat) : List RelocSite → Bool
  | [] => true
  | r0 :: _ => decide (off < r0.offset)

/-- Single-pass `O(K + R)` validator for `CodeWordTree` at `O(log K)` recursion depth. -/
@[expose] def verifyCodeWordTree :
    CodeWordTree → Nat → Nat → List (BitVec 8) → List RelocSite →
      Option (List (BitVec 8) × List RelocSite)
  | .empty, 0, _, bs, rels => some (bs, rels)
  | .empty, _ + 1, _, _, _ => none
  | .leaf none, 1, _, _ :: _ :: _ :: _ :: bs', rels => some (bs', rels)
  | .leaf (some w), 1, off, b0 :: b1 :: b2 :: b3 :: bs', rels =>
    let rels' := dropRelocsLt off rels
    if noRelocAtHead off rels' && ((b3 ++ b2 ++ b1 ++ b0) == w) then
      some (bs', rels')
    else
      none
  | .leaf _, _, _, _, _ => none
  | .branch half l r, span, off, bs, rels =>
    if half ≤ span then
      match verifyCodeWordTree l half off bs rels with
      | none => none
      | some (bsMid, relsMid) =>
        verifyCodeWordTree r (span - half) (off + 4 * half) bsMid relsMid
    else
      none

/-- Computable whole-atom validity predicate for `tree : CodeWordTree` over `nWords` 32-bit words. -/
@[expose] def CodeWordTree.Valid (tree : CodeWordTree) (atom : CodeAtom) (nWords : Nat) : Bool :=
  Nat.max atom.align 4 % 4 == 0 &&
  relocsSortedFrom 0 atom.relocs &&
  (verifyCodeWordTree tree nWords 0 atom.bytes atom.relocs).isSome

private theorem getD_drop_byte : ∀ (a : Nat) (xs : List (BitVec 8)) (k : Nat),
    (xs.drop a).getD k 0#8 = xs.getD (a + k) 0#8
  | 0, _, _ => by simp
  | _ + 1, [], _ => by simp
  | a + 1, _ :: xs, k => by
    have heq : a + 1 + k = (a + k) + 1 := by omega
    rw [List.drop_succ_cons, heq]
    exact getD_drop_byte a xs k

private theorem word32OfBytesLE_drop_cw (xs : List (BitVec 8)) (a b : Nat) :
    word32OfBytesLE (xs.drop a) b = word32OfBytesLE xs (a + b) := by
  simp only [word32OfBytesLE, getD_drop_byte, Nat.add_assoc]

private theorem relocsSortedFrom_mono : ∀ {p1 p2 : Nat} {rels : List RelocSite},
    p1 ≤ p2 → relocsSortedFrom p2 rels = true → relocsSortedFrom p1 rels = true
  | _, _, [], _, _ => rfl
  | p1, p2, r :: rs, hle, h => by
    unfold relocsSortedFrom at h ⊢
    split at h
    · next h2 =>
      have h1 : p1 ≤ r.offset := Nat.le_trans hle h2
      simpa only [h1, ↓reduceIte] using h
    · nomatch h

private theorem relocsSortedFrom_lower : ∀ {prev : Nat} {rels : List RelocSite},
    relocsSortedFrom prev rels = true → ∀ r ∈ rels, prev ≤ r.offset
  | _, [], _, _, hr => nomatch hr
  | _, _ :: _, h, _, hr => by
    unfold relocsSortedFrom at h
    split at h
    · next hle =>
      cases hr with
      | head => exact hle
      | tail _ hm => exact Nat.le_trans hle (relocsSortedFrom_lower h _ hm)
    · nomatch h

private theorem relocsSortedFrom_dropRelocsLt (off : Nat) :
    ∀ {prev : Nat} {rels : List RelocSite},
      relocsSortedFrom prev rels = true →
      relocsSortedFrom prev (dropRelocsLt off rels) = true
  | _, [], _ => rfl
  | prev, r :: rs, h => by
    unfold relocsSortedFrom at h
    split at h
    · next hle =>
      unfold dropRelocsLt
      split
      · exact relocsSortedFrom_dropRelocsLt off (relocsSortedFrom_mono hle h)
      · unfold relocsSortedFrom
        simpa only [hle, ↓reduceIte] using h
    · nomatch h

private theorem mem_dropRelocsLt {off : Nat} {r : RelocSite} :
    ∀ {rels : List RelocSite}, r ∈ rels → off ≤ r.offset → r ∈ dropRelocsLt off rels
  | [], hr, _ => nomatch hr
  | r0 :: rs, hr, hge => by
    unfold dropRelocsLt
    split
    · next hlt =>
      cases hr with
      | head => omega
      | tail _ hm => exact mem_dropRelocsLt hm hge
    · exact hr

private def RelocTailInv (allRels rels : List RelocSite) (bound : Nat) : Prop :=
  (∀ r ∈ allRels, bound ≤ r.offset → r ∈ rels) ∧ relocsSortedFrom 0 rels = true

private theorem relocTailInv_weaken {allRels rels : List RelocSite} {b1 b2 : Nat}
    (hle : b1 ≤ b2) (h : RelocTailInv allRels rels b1) :
    RelocTailInv allRels rels b2 :=
  ⟨fun r hr hb2 => h.1 r hr (Nat.le_trans hle hb2), h.2⟩

private theorem relocTailInv_drop {allRels rels : List RelocSite} {bound off : Nat}
    (hle : bound ≤ off) (h : RelocTailInv allRels rels bound) :
    RelocTailInv allRels (dropRelocsLt off rels) off :=
  ⟨fun r hr hoff => mem_dropRelocsLt (h.1 r hr (Nat.le_trans hle hoff)) hoff,
   relocsSortedFrom_dropRelocsLt off h.2⟩

private theorem relocSiteAt_none_of_tailInv {allRels rels : List RelocSite} {off : Nat}
    (hinv : RelocTailInv allRels rels off)
    (hhead : noRelocAtHead off rels = true) :
    relocSiteAt allRels off = none := by
  unfold relocSiteAt
  rw [List.find?_eq_none]
  intro r hr
  rw [beq_iff_eq]
  intro heq
  have hmem : r ∈ rels := hinv.1 r hr (by omega)
  cases rels with
  | nil => nomatch hmem
  | cons r0 rs =>
    unfold noRelocAtHead at hhead
    rw [decide_eq_true_eq] at hhead
    have hsort := hinv.2
    unfold relocsSortedFrom at hsort
    have hz : 0 ≤ r0.offset := Nat.zero_le r0.offset
    simp only [hz, ↓reduceIte] at hsort
    cases hmem with
    | head => omega
    | tail _ hm =>
      have hge := relocsSortedFrom_lower hsort r hm
      omega

private theorem verifyCodeWordTree_props :
    ∀ (t : CodeWordTree) (span off : Nat) (bs bsOut : List (BitVec 8))
      (allRels rels relsOut : List RelocSite),
      verifyCodeWordTree t span off bs rels = some (bsOut, relsOut) →
      RelocTailInv allRels rels off →
      4 * span ≤ bs.length ∧
      bsOut = bs.drop (4 * span) ∧
      RelocTailInv allRels relsOut (off + 4 * span) ∧
      (∀ idx w, t.lookup idx = some w →
        idx < span ∧
        word32OfBytesLE bs (4 * idx) = w ∧
        relocSiteAt allRels (off + 4 * idx) = none)
  | .empty, 0, off, bs, bsOut, allRels, rels, relsOut, hv, hinv => by
    unfold verifyCodeWordTree at hv
    injection hv with hp; injection hp with hbs hrels
    subst hbs hrels
    refine ⟨by omega, by simp, ?_, ?_⟩
    · rwa [Nat.mul_zero, Nat.add_zero]
    · intro idx w hl; nomatch hl
  | .empty, _ + 1, _, _, _, _, _, _, hv, _ => by
    nomatch hv
  | .leaf w?, span, off, bs, bsOut, allRels, rels, relsOut, hv, hinv => by
    cases span with
    | zero => unfold verifyCodeWordTree at hv; cases w? <;> nomatch hv
    | succ s' =>
      cases s' with
      | succ _ => unfold verifyCodeWordTree at hv; cases w? <;> nomatch hv
      | zero =>
        cases w? with
        | none =>
          cases bs with | nil => nomatch hv | cons b0 bs1 =>
          cases bs1 with | nil => nomatch hv | cons b1 bs2 =>
          cases bs2 with | nil => nomatch hv | cons b2 bs3 =>
          cases bs3 with | nil => nomatch hv | cons b3 bs4 =>
          change some (bs4, rels) = some (bsOut, relsOut) at hv
          injection hv with hp; injection hp with hbs hrels
          subst hbs hrels
          refine ⟨by simp, rfl, relocTailInv_weaken (by omega) hinv, ?_⟩
          intro idx w hl
          cases idx with
          | zero => nomatch hl
          | succ _ => nomatch hl
        | some w0 =>
          cases bs with | nil => nomatch hv | cons b0 bs1 =>
          cases bs1 with | nil => nomatch hv | cons b1 bs2 =>
          cases bs2 with | nil => nomatch hv | cons b2 bs3 =>
          cases bs3 with | nil => nomatch hv | cons b3 bs4 =>
          change (if (noRelocAtHead off (dropRelocsLt off rels) && ((b3 ++ b2 ++ b1 ++ b0) == w0)) = true
            then some (bs4, dropRelocsLt off rels) else none) = some (bsOut, relsOut) at hv
          split at hv
          · next hcond =>
            injection hv with hp; injection hp with hbs hrels
            subst hbs hrels
            rw [Bool.and_eq_true, beq_iff_eq] at hcond
            have hinv' := relocTailInv_drop (Nat.le_refl off) hinv
            have hnone := relocSiteAt_none_of_tailInv hinv' hcond.1
            refine ⟨by simp, rfl, relocTailInv_weaken (by omega) hinv', ?_⟩
            intro idx w hl
            cases idx with
            | succ _ => nomatch hl
            | zero =>
              change some w0 = some w at hl
              injection hl with hw
              subst hw
              have hnone0 : relocSiteAt allRels (off + 4 * 0) = none := by
                rwa [Nat.mul_zero, Nat.add_zero]
              exact ⟨by omega, hcond.2, hnone0⟩
          · nomatch hv
  | .branch half l r, span, off, bs, bsOut, allRels, rels, relsOut, hv, hinv => by
    unfold verifyCodeWordTree at hv
    split at hv
    · next hhalf =>
      cases hvl : verifyCodeWordTree l half off bs rels with
      | none => rw [hvl] at hv; nomatch hv
      | some mid =>
        rcases mid with ⟨bsMid, relsMid⟩
        rw [hvl] at hv
        have ihl := verifyCodeWordTree_props l half off bs bsMid allRels rels relsMid hvl hinv
        have ihr := verifyCodeWordTree_props r (span - half) (off + 4 * half) bsMid bsOut
          allRels relsMid relsOut hv ihl.2.2.1
        have hbsMid_len : bsMid.length = bs.length - 4 * half := by
          rw [ihl.2.1, List.length_drop]
        refine ⟨by omega, ?_, ?_, ?_⟩
        · rw [ihr.2.1, ihl.2.1, List.drop_drop]
          congr 1; omega
        · have heq : (off + 4 * half) + 4 * (span - half) = off + 4 * span := by omega
          have hinv_r := ihr.2.2.1
          rwa [heq] at hinv_r
        · intro idx w hl
          unfold CodeWordTree.lookup at hl
          split at hl
          · next hlt =>
            obtain ⟨_, hw, hnr⟩ := ihl.2.2.2 idx w hl
            exact ⟨by omega, hw, hnr⟩
          · next hge =>
            obtain ⟨hlt_r, hw_r, hnr_r⟩ := ihr.2.2.2 (idx - half) w hl
            have hw : word32OfBytesLE bs (4 * idx) = w := by
              rw [ihl.2.1, word32OfBytesLE_drop_cw] at hw_r
              have hidx : 4 * half + 4 * (idx - half) = 4 * idx := by omega
              rwa [hidx] at hw_r
            have hnr : relocSiteAt allRels (off + 4 * idx) = none := by
              have hidx : (off + 4 * half) + 4 * (idx - half) = off + 4 * idx := by omega
              rwa [hidx] at hnr_r
            exact ⟨by omega, hw, hnr⟩
    · nomatch hv

/-- Extract `CodeWordAt atom.id pl off w` in `O(log K)` kernel steps from a certified
    `CodeWordTree.Valid tree atom nWords = true` and `tree.lookup (off / 4) = some w`. -/
theorem CodeWordTree.codeWordAt_of_lookup {atom : CodeAtom} {pl : LinkPlacement}
    {tree : CodeWordTree} {nWords off : Nat} {w : BitVec 32}
    (hvalid : tree.Valid atom nWords = true)
    (hoff_align : off % 4 = 0 := by decide)
    (hlookup : tree.lookup (off / 4) = some w := by rfl) :
    CodeAtomLoaded atom pl ⊢ CodeWordAt atom.id pl off w := by
  unfold CodeWordTree.Valid at hvalid
  simp only [Bool.and_eq_true, beq_iff_eq, Option.isSome_iff_exists] at hvalid
  rcases hvalid with ⟨⟨halign_atom, hsort⟩, ⟨⟨bsOut, relsOut⟩, hv⟩⟩
  have hinv0 : RelocTailInv atom.relocs atom.relocs 0 := ⟨fun _ hr _ => hr, hsort⟩
  obtain ⟨hlen_le, _, _, hlk⟩ :=
    verifyCodeWordTree_props tree nWords 0 atom.bytes bsOut atom.relocs atom.relocs relsOut hv hinv0
  obtain ⟨hlt, hw, hnone⟩ := hlk (off / 4) w hlookup
  have hoff_eq : 4 * (off / 4) = off := by omega
  rw [hoff_eq] at hw
  have hnone' : relocSiteAt atom.relocs off = none := by simpa [hoff_eq] using hnone
  have hbound : off + 4 ≤ atom.bytes.length := by omega
  unfold CodeWordAt
  rw [← hw]
  exact codeAtomLoaded_word_noReloc hoff_align hbound hnone' halign_atom

/-- Carve persistent ownership of `[startOff, endOff)` directly from `CodeAtomLoaded atom pl`
    whenever `validCodeSubrange atom startOff endOff = true`. -/
theorem CodeAtomLoaded.rangeLoaded {atom : CodeAtom} {pl : LinkPlacement}
    {startOff endOff : Nat}
    (hvalid : validCodeSubrange atom startOff endOff = true := by decide) :
    CodeAtomLoaded atom pl ⊢ CodeAtomRangeLoaded atom pl startOff endOff := by
  unfold CodeAtomLoaded CodeAtomRangeLoaded
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal
  obtain ⟨_, hslen, _, hb48, _⟩ := codeAtomRealizesSlice_bounds hreal
  have hv := hvalid
  unfold validCodeSubrange at hv
  simp only [Bool.and_eq_true, and_assoc, beq_iff_eq, decide_eq_true_eq] at hv
  obtain ⟨_, _, hse, hend_le, _, _⟩ := hv
  have hreal_sub := codeAtomRangeRealizesSlice_of_full hvalid hreal
  have hcarve := codeAt_subslice (base := pl.atomAddr atom.id) (bs := slice)
    (off := startOff) (len := endOff - startOff) (by omega) (by omega)
  exact Entails.trans (pure_sepConj_intro_left hreal_sub hcarve)
    (sepExists_intro
      (fun sl => ⌜codeAtomRangeRealizesSlice atom pl startOff endOff sl = true⌝ ∗
        codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 startOff) sl)
      ((slice.drop startOff).take (endOff - startOff)))

/-- Transfer `CodeAtomRangeLoaded parent pl startOff endOff` to a faithful sliced sub-atom `sub`
    (such as one built with `slice_atom_bytes%`). -/
theorem CodeAtomRangeLoaded.of_slicedSubAtom {parent sub : CodeAtom} {pl : LinkPlacement}
    {startOff endOff : Nat}
    (hsub : validSlicedSubAtom parent sub startOff endOff = true := by decide) :
    CodeAtomRangeLoaded parent pl startOff endOff ⊢
      CodeAtomRangeLoaded sub pl startOff endOff := by
  have hid : parent.id = sub.id := by
    unfold validSlicedSubAtom at hsub
    simp only [Bool.and_eq_true, and_assoc, decide_eq_true_eq] at hsub
    exact hsub.2.1
  unfold CodeAtomRangeLoaded
  apply sepExists_elim
  intro subSlice
  apply pure_sepConj_elim_left
  intro hreal
  have hreal' := codeAtomRangeRealizesSlice_of_slicedSubAtom hsub hreal
  rw [hid]
  exact Entails.trans (pure_sepConj_intro_left hreal' Entails.rfl)
    (sepExists_intro
      (fun sl => ⌜codeAtomRangeRealizesSlice sub pl startOff endOff sl = true⌝ ∗
        codeAt (pl.atomAddr sub.id + BitVec.ofNat 64 startOff) sl)
      subSlice)

/-- Carve `CodeAtomRangeLoaded sub pl startOff endOff` for a faithful sliced sub-atom `sub`
    directly from `CodeAtomLoaded parent pl`. -/
theorem CodeAtomLoaded.sliceRangeLoaded {parent sub : CodeAtom} {pl : LinkPlacement}
    {startOff endOff : Nat}
    (hsub : validSlicedSubAtom parent sub startOff endOff = true := by decide) :
    CodeAtomLoaded parent pl ⊢ CodeAtomRangeLoaded sub pl startOff endOff := by
  have hvalid : validCodeSubrange parent startOff endOff = true := by
    unfold validSlicedSubAtom at hsub
    simp only [Bool.and_eq_true] at hsub
    exact hsub.1.1.1.1.1
  exact Entails.trans (CodeAtomLoaded.rangeLoaded hvalid)
    (CodeAtomRangeLoaded.of_slicedSubAtom hsub)

/-- Carve `CodeAtomRangeLoaded sub pl startOff endOff` from `CodeAtomLoaded parent pl` when
    neither boundary (`startOff`, `endOff`) carries a relocation in `parent`, avoiding
    `isRelaxableSecondWord` / `rangeBytes` unfolding during `decide +kernel`. -/
theorem CodeAtomLoaded.sliceRange_noReloc {parent sub : CodeAtom} {pl : LinkPlacement}
    {startOff endOff : Nat}
    (h1 : relocSiteAt parent.relocs startOff = none := by rfl)
    (h2 : relocSiteAt parent.relocs endOff = none := by rfl)
    (hle : startOff ≤ endOff := by decide)
    (hlen : sub.bytes.length = endOff - startOff := by rfl)
    (hvalid :
      (startOff % 4 == 0 && endOff % 4 == 0 &&
        decide (startOff ≤ endOff ∧ endOff ≤ parent.bytes.length) &&
        decide (parent.id = sub.id) &&
        Nat.max parent.align 4 % Nat.max sub.align 4 == 0 &&
        sub.bytes == (parent.bytes.drop startOff).take (endOff - startOff) &&
        parent.relocs.all (fun r =>
          decide (r.offset < startOff ∨ endOff ≤ r.offset) ||
            relocSiteAt sub.relocs r.offset == some r) &&
        sub.relocs.all (fun r =>
          decide (r.offset < startOff ∨ endOff ≤ r.offset) ||
            relocSiteAt parent.relocs r.offset == some r)) = true := by decide +kernel) :
    CodeAtomLoaded parent pl ⊢ CodeAtomRangeLoaded sub pl startOff endOff := by
  refine CodeAtomLoaded.sliceRangeLoaded (parent := parent) (sub := sub) ?_
  unfold validSlicedSubAtom validCodeSubrange
  rw [(not_inRelaxablePair_of_noReloc h1).2.2.2,
      (not_inRelaxablePair_of_noReloc h2).2.2.2,
      CodeAtom.rangeBytes_of_presliced sub hle hlen]
  simp only [Bool.not_false, Bool.and_eq_true, and_assoc, and_true] at hvalid ⊢
  exact hvalid

/-- Carve a standalone relocation-free `sub : CodeAtom` (with arbitrary `sub.id`) out of
    `[startOff, startOff + sub.bytes.length)` of `parent` into `CodeAtomLoaded sub pl'` when
    `pl'.atomAddr sub.id = pl.atomAddr parent.id + BitVec.ofNat 64 startOff`. -/
theorem CodeAtomLoaded.sliceSubAtom_noReloc {parent sub : CodeAtom} {pl pl' : LinkPlacement}
    {startOff : Nat}
    (haddr : pl'.atomAddr sub.id = pl.atomAddr parent.id + BitVec.ofNat 64 startOff)
    (hsubRel : sub.relocs = [] := by rfl)
    (hvalid :
      (startOff % 4 == 0 &&
        sub.bytes.length % 4 == 0 &&
        decide (startOff + sub.bytes.length ≤ parent.bytes.length) &&
        Nat.max parent.align 4 % Nat.max sub.align 4 == 0 &&
        startOff % Nat.max sub.align 4 == 0 &&
        sub.bytes == (parent.bytes.drop startOff).take sub.bytes.length &&
        parent.relocs.all (fun r =>
          decide (r.offset < startOff ∨ startOff + sub.bytes.length ≤ r.offset))) = true := by
        decide +kernel) :
    CodeAtomLoaded parent pl ⊢ CodeAtomLoaded sub pl' := by
  unfold CodeAtomLoaded
  apply sepExists_elim
  intro slice
  apply pure_sepConj_elim_left
  intro hreal
  obtain ⟨_, hslen, _, hb48, _⟩ := codeAtomRealizesSlice_bounds hreal
  have hbound : startOff + sub.bytes.length ≤ parent.bytes.length := by
    have hv := hvalid
    simp only [Bool.and_eq_true, and_assoc, decide_eq_true_eq] at hv
    exact hv.2.2.1
  have hreal' := codeAtomRealizesSlice_sliceSubAtom_noReloc haddr hsubRel hvalid hreal
  have hcarve := codeAt_subslice (base := pl.atomAddr parent.id) (bs := slice)
    (off := startOff) (len := sub.bytes.length) (by omega) (by omega)
  rw [← haddr] at hcarve
  exact Entails.trans (pure_sepConj_intro_left hreal' hcarve)
    (sepExists_intro
      (fun sl => ⌜codeAtomRealizesSlice sub pl' sl = true⌝ ∗ codeAt (pl'.atomAddr sub.id) sl)
      ((slice.drop startOff).take sub.bytes.length))

/-- Narrow `CodeAtomRangeLoaded atom pl startOff endOff` to a nested subrange `[startOff', endOff')`
    on a full parent `CodeAtom`. -/
theorem CodeAtomRangeLoaded.subrange {atom : CodeAtom} {pl : LinkPlacement}
    {startOff endOff startOff' endOff' : Nat}
    (hs4' : startOff' % 4 = 0 := by decide)
    (he4' : endOff' % 4 = 0 := by decide)
    (hlo : startOff ≤ startOff' := by decide)
    (hse' : startOff' ≤ endOff' := by decide)
    (hhi : endOff' ≤ endOff := by decide)
    (hend_le : endOff ≤ atom.bytes.length := by decide)
    (hnot2_s : isRelaxableSecondWordRange atom startOff endOff startOff' = false := by decide)
    (hnot2_e : isRelaxableSecondWordRange atom startOff endOff endOff' = false := by decide) :
    CodeAtomRangeLoaded atom pl startOff endOff ⊢
      CodeAtomRangeLoaded atom pl startOff' endOff' := by
  unfold CodeAtomRangeLoaded
  apply sepExists_elim
  intro subSlice
  apply pure_sepConj_elim_left
  intro hreal
  obtain ⟨_, _, _, _, hslen, _, hb48, _⟩ := codeAtomRangeRealizesSlice_bounds hreal
  have hrbytes_eq : atom.rangeBytes startOff' endOff' =
      ((atom.rangeBytes startOff endOff).drop (startOff' - startOff)).take (endOff' - startOff') := by
    rw [CodeAtom.rangeBytes_of_full atom hse' (by omega),
        CodeAtom.rangeBytes_of_full atom (by omega) hend_le,
        List.drop_take, List.take_take,
        Nat.min_eq_left (by omega), List.drop_drop,
        Nat.add_sub_of_le hlo]
  have hreal' := codeAtomRangeRealizesSlice_of_subrange hreal hs4' he4' hlo hse' hhi
    hnot2_s hnot2_e hrbytes_eq
  have hcarve := codeAt_subslice
    (base := pl.atomAddr atom.id + BitVec.ofNat 64 startOff)
    (bs := subSlice) (off := startOff' - startOff) (len := endOff' - startOff')
    (by omega) (by omega)
  rw [addr_add_nat_assoc, Nat.add_sub_of_le hlo] at hcarve
  exact Entails.trans (pure_sepConj_intro_left hreal' hcarve)
    (sepExists_intro
      (fun sl => ⌜codeAtomRangeRealizesSlice atom pl startOff' endOff' sl = true⌝ ∗
        codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 startOff') sl)
      ((subSlice.drop (startOff' - startOff)).take (endOff' - startOff')))

/-- Alignment and address-space bounds entailed by `CodeAtomRangeLoaded atom pl startOff endOff`. -/
theorem codeAtomRangeLoaded_bounds {atom : CodeAtom} {pl : LinkPlacement}
    {startOff endOff : Nat} :
    CodeAtomRangeLoaded atom pl startOff endOff ⊢
      ⌜startOff % 4 = 0 ∧ endOff % 4 = 0 ∧ startOff ≤ endOff ∧
        (pl.atomAddr atom.id).toNat % Nat.max atom.align 4 = 0 ∧
        (pl.atomAddr atom.id).toNat + endOff ≤ 2 ^ 48⌝ := by
  unfold CodeAtomRangeLoaded
  apply sepExists_elim
  intro subSlice
  apply pure_sepConj_elim_left
  intro hreal
  have hb := codeAtomRangeRealizesSlice_bounds hreal
  exact pure_intro ⟨hb.1, hb.2.1, hb.2.2.1, hb.2.2.2.2.2.1, hb.2.2.2.2.2.2.1⟩

private theorem codeAt_word_of_subSlice {base : BitVec 64} {subSlice : List (BitVec 8)}
    {startOff off : Nat}
    (hstart : startOff ≤ off) (hsub : (off - startOff) + 4 ≤ subSlice.length)
    (hbound : subSlice.length ≤ 2 ^ 64) :
    codeAt (base + BitVec.ofNat 64 startOff) subSlice ⊢
      codeAt (base + BitVec.ofNat 64 off)
        (leBytes32 (word32OfBytesLE subSlice (off - startOff))) := by
  have hc := codeAt_word_of_slice (base := base + BitVec.ofNat 64 startOff)
    (slice := subSlice) (off := off - startOff) hsub hbound
  rwa [addr_add_nat_assoc, Nat.add_sub_of_le hstart] at hc

/-- Extract `CodeWordAt` (`⌜pc.toNat % 4 = 0⌝ ∗ codeAt pc (leBytes32 w0)`) at a non-relocated
    offset `off ∈ [startOff, endOff - 4]` inside `CodeAtomRangeLoaded atom pl startOff endOff`. -/
theorem codeAtomRangeLoaded_word_noReloc {atom : CodeAtom} {pl : LinkPlacement}
    {startOff endOff off : Nat}
    (hstart : startOff ≤ off := by decide)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ endOff := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide) :
    CodeAtomRangeLoaded atom pl startOff endOff ⊢
      CodeWordAt atom.id pl off (atom.wordAtRange startOff endOff off) := by
  unfold CodeAtomRangeLoaded CodeWordAt
  dsimp only
  apply sepExists_elim
  intro subSlice
  apply pure_sepConj_elim_left
  intro hreal
  have hb := codeAtomRangeRealizesSlice_bounds hreal
  have halign_pc := atomOffset_align4 hb.2.2.2.2.2.1 hoff_align halign_atom
  have hw_eq := codeAtomRangeRealizesSlice_noReloc hreal hstart hoff_align hoff_bound hnone
  refine pure_sepConj_intro_left halign_pc ?_
  rw [← hw_eq]
  exact codeAt_word_of_subSlice hstart (by omega) (by omega)

/-- Any relocation at `off ∈ [startOff, endOff)` whose kind is none of `.adrpHi21`, `.adrGotPage`,
    `.addLo12`, `.ld64GotLo12Nc`, `.tlsieAdrGottprelPage21`, or `.tlsieLd64GottprelLo12Nc` is
    automatically standalone inside `[startOff, endOff)`. -/
theorem isStandaloneRelocOffsetRange_of_kind {atom : CodeAtom} {startOff endOff off : Nat}
    {r : RelocSite}
    (hrel : relocSiteAt atom.relocs off = some r)
    (hne1 : r.kind ≠ .adrpHi21 := by decide)
    (hne2 : r.kind ≠ .adrGotPage := by decide)
    (hne3 : r.kind ≠ .addLo12 := by decide)
    (hne4 : r.kind ≠ .ld64GotLo12Nc := by decide)
    (hne5 : r.kind ≠ .tlsieAdrGottprelPage21 := by decide)
    (hne6 : r.kind ≠ .tlsieLd64GottprelLo12Nc := by decide) :
    isStandaloneRelocOffsetRange atom startOff endOff off = true := by
  unfold isStandaloneRelocOffsetRange isRelaxableSecondWordRange
  simp only [Bool.and_eq_true, Bool.not_eq_true', Option.isNone_iff_eq_none, and_assoc]
  refine ⟨?_, ?_, ?_, ?_⟩
  · unfold relaxableAdrpAddAtRange
    split
    · unfold relaxableAdrpAddWords; rw [hrel]; dsimp only
      have hk : (r.kind != .adrpHi21) = true := bne_iff_ne.mpr hne1
      rw [hk]; rfl
    · rfl
  · unfold relaxableGotPairAtRange
    split
    · unfold relaxableGotPairWords; rw [hrel]; dsimp only
      have hk : (r.kind != .adrGotPage || r.addend != 0) = true := by
        rw [Bool.or_eq_true]; exact Or.inl (bne_iff_ne.mpr hne2)
      rw [hk]; rfl
    · rfl
  · unfold relaxableTlsIePairAtRange
    split
    · unfold relaxableTlsIePairWords; rw [hrel]; dsimp only
      have hk : (r.kind != .tlsieAdrGottprelPage21 || r.addend != 0) = true := by
        rw [Bool.or_eq_true]; exact Or.inl (bne_iff_ne.mpr hne5)
      rw [hk]; rfl
    · rfl
  · by_cases hge : startOff + 4 ≤ off
    · simp only [decide_eq_true hge, Bool.true_and, Bool.or_eq_false_iff,
        Option.isSome_eq_false_iff, Option.isNone_iff_eq_none, and_assoc]
      have hoff_eq : off - 4 + 4 = off := by omega
      refine ⟨?_, ?_, ?_⟩
      · unfold relaxableAdrpAddAtRange
        split
        · unfold relaxableAdrpAddWords
          cases relocSiteAt atom.relocs (off - 4) with
          | none => rfl
          | some r1 =>
            dsimp only
            split
            · rfl
            · rw [hoff_eq, hrel]; dsimp only
              have hk : (r.kind == .addLo12) = false := beq_false_of_ne hne3
              simp [hk]
        · rfl
      · unfold relaxableGotPairAtRange
        split
        · unfold relaxableGotPairWords
          cases relocSiteAt atom.relocs (off - 4) with
          | none => rfl
          | some r1 =>
            dsimp only
            split
            · rfl
            · rw [hoff_eq, hrel]; dsimp only
              have hk : (r.kind == .ld64GotLo12Nc) = false := beq_false_of_ne hne4
              simp [hk]
        · rfl
      · unfold relaxableTlsIePairAtRange
        split
        · unfold relaxableTlsIePairWords
          cases relocSiteAt atom.relocs (off - 4) with
          | none => rfl
          | some r1 =>
            dsimp only
            split
            · rfl
            · rw [hoff_eq, hrel]; dsimp only
              have hk : (r.kind == .tlsieLd64GottprelLo12Nc) = false := beq_false_of_ne hne6
              simp [hk]
        · rfl
    · simp [hge]

/-- Extract `CodeSingleRelocAt` at a standalone relocated offset `off ∈ [startOff, endOff)`
    inside `CodeAtomRangeLoaded atom pl startOff endOff`. -/
theorem codeAtomRangeLoaded_word_singleReloc {atom : CodeAtom} {pl : LinkPlacement}
    {startOff endOff off : Nat} {r : RelocSite}
    (hstart : startOff ≤ off := by decide)
    (hlt_end : off < endOff := by decide)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hstand : isStandaloneRelocOffsetRange atom startOff endOff off = true := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide) :
    CodeAtomRangeLoaded atom pl startOff endOff ⊢
      CodeSingleRelocAt atom.id pl off (atom.wordAtRange startOff endOff off) r := by
  unfold CodeAtomRangeLoaded CodeSingleRelocAt
  dsimp only
  apply sepExists_elim
  intro subSlice
  apply pure_sepConj_elim_left
  intro hreal
  have hb := codeAtomRangeRealizesSlice_bounds hreal
  have hs := codeAtomRangeRealizesSlice_singleReloc hreal hstart hlt_end hrel hstand
  rcases hs with ⟨hoff_align, hoff_bound, _, hprop⟩
  have halign_pc := atomOffset_align4 hb.2.2.2.2.2.1 hoff_align halign_atom
  let wElf := word32OfBytesLE subSlice (off - startOff)
  refine Entails.trans ?_
    (sepExists_intro
      (fun w =>
        ⌜SingleRelocProp atom.id pl (pl.atomAddr atom.id + BitVec.ofNat 64 off) off
            (atom.wordAtRange startOff endOff off) w r ∧
          (pl.atomAddr atom.id + BitVec.ofNat 64 off).toNat % 4 = 0⌝ ∗
          codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 off) (leBytes32 w))
      wElf)
  exact pure_sepConj_intro_left ⟨hprop, halign_pc⟩
    (codeAt_word_of_subSlice hstart (by omega) (by omega))

private theorem reaches_with_codeAtomRangeLoaded {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P : SepProp} [SepPersistent ctx] {post : BitVec 64 → SepProp}
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff : Nat}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (h : ∀ subSlice : List (BitVec 8),
      codeAtomRangeRealizesSlice atom pl startOff endOff subSlice = true →
      Reaches onExit pc
        ((codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 startOff) subSlice ∗ ctx) ∗ P) post) :
    Reaches onExit pc (ctx ∗ P) post := by
  have hdup : (ctx ∗ P) ⊢ (CodeAtomRangeLoaded atom pl startOff endOff ∗ (ctx ∗ P)) :=
    extract_pers (Entails.trans (sepConj_elim_left ctx P) hctx)
  have hunpack : (CodeAtomRangeLoaded atom pl startOff endOff ∗ (ctx ∗ P)) ⊢
      ∃ₛ subSlice, ⌜codeAtomRangeRealizesSlice atom pl startOff endOff subSlice = true⌝ ∗
        ((codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 startOff) subSlice ∗ ctx) ∗ P) := by
    unfold CodeAtomRangeLoaded
    rw [sepExists_sepConj_left]
    refine sepExists_mono fun subSlice => ?_
    rw [sepConj_assoc, ← sepConj_assoc
      (codeAt (pl.atomAddr atom.id + BitVec.ofNat 64 startOff) subSlice) ctx P]
    exact Entails.rfl
  refine Reaches.mono_pre (Entails.trans hdup hunpack) ?_
  exact Reaches.exists_left fun subSlice => Reaches.pure_left fun hreal => h subSlice hreal

/-- Unpack `ctx ⊢ CodeWordAt atomId pl off w0` at the head of a `Reaches` goal. -/
theorem with_codeWordAt {onExit : ProcessOutcome → Prop}
    {ctx Q : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {post : BitVec 64 → SepProp}
    (hword : ctx ⊢ CodeWordAt atomId pl off w0)
    (hk :
      (ctx ⊢ codeAt (pl.atomAddr atomId + BitVec.ofNat 64 off) (leBytes32 w0)) →
      (pl.atomAddr atomId + BitVec.ofNat 64 off).toNat % 4 = 0 →
      Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ Q) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ Q) post := by
  have hpure : (ctx ∗ Q) ⊢ ⌜(pl.atomAddr atomId + BitVec.ofNat 64 off).toNat % 4 = 0⌝ :=
    Entails.trans (sepConj_elim_left ctx Q) (Entails.trans hword (sepConj_elim_left _ _))
  have hcode := Entails.trans hword (sepConj_elim_right _ _)
  exact Reaches.assert_pure hpure (hk hcode)

/-- Unpack `ctx ⊢ CodeSingleRelocAt atomId pl off w0 r` at the head of a `Reaches` goal. -/
theorem with_codeSingleRelocAt {onExit : ProcessOutcome → Prop}
    {ctx Q : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {r : RelocSite}
    {post : BitVec 64 → SepProp}
    (hsingle : ctx ⊢ CodeSingleRelocAt atomId pl off w0 r)
    (hk : ∀ wElf : BitVec 32,
      SingleRelocProp atomId pl (pl.atomAddr atomId + BitVec.ofNat 64 off) off w0 wElf r →
      (pl.atomAddr atomId + BitVec.ofNat 64 off).toNat % 4 = 0 →
      Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
        ((codeAt (pl.atomAddr atomId + BitVec.ofNat 64 off) (leBytes32 wElf) ∗ ctx) ∗ Q) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ Q) post := by
  let pc := pl.atomAddr atomId + BitVec.ofNat 64 off
  have hdup : (ctx ∗ Q) ⊢ ((CodeSingleRelocAt atomId pl off w0 r ∗ ctx) ∗ Q) := by
    refine Entails.trans (sepConj_mono_left Q (Entails.of_eq (pers_dup ctx))) ?_
    exact sepConj_mono_left Q (sepConj_mono_left ctx hsingle)
  refine Reaches.mono_pre hdup ?_
  unfold CodeSingleRelocAt
  dsimp only
  rw [sepExists_sepConj_left, sepExists_sepConj_left]
  refine Reaches.exists_left fun wElf => ?_
  have hpure :
      (((⌜SingleRelocProp atomId pl pc off w0 wElf r ∧ pc.toNat % 4 = 0⌝ ∗
          codeAt pc (leBytes32 wElf)) ∗ ctx) ∗ Q) ⊢
        ⌜SingleRelocProp atomId pl pc off w0 wElf r ∧ pc.toNat % 4 = 0⌝ :=
    Entails.trans (sepConj_elim_left _ Q)
      (Entails.trans (sepConj_elim_left _ ctx) (sepConj_elim_left _ _))
  refine Reaches.assert_pure hpure fun ⟨hprop, halign⟩ => ?_
  have hdrop_pure :
      (((⌜SingleRelocProp atomId pl pc off w0 wElf r ∧ pc.toNat % 4 = 0⌝ ∗
          codeAt pc (leBytes32 wElf)) ∗ ctx) ∗ Q) ⊢
        ((codeAt pc (leBytes32 wElf) ∗ ctx) ∗ Q) :=
    sepConj_mono_left Q (sepConj_mono_left ctx (sepConj_elim_right _ _))
  exact Reaches.mono_pre hdrop_pure (hk wElf hprop halign)

/-- Step 1 pure/branch instruction from `ctx ⊢ CodeWordAt atomId pl off w0`. -/
theorem step_word_pure {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc : BitVec 64}
    {post : BitVec 64 → SepProp}
    (hword : ctx ⊢ CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some inst)
    (heval : evalPureInstr? (pl.atomAddr atomId + BitVec.ofNat 64 off) inst rb =
      some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ R) post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post :=
  with_codeWordAt hword fun hcode halign =>
    Reaches.step_pure_in_ctx hcode halign hdec heval hcont

/-- Step 1 non-relocated pure/branch instruction inside `CodeAtomRangeLoaded atom pl startOff endOff`. -/
theorem step_range_pure_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat}
    {inst : Instr} {rb rb' : MachineRegs} {nextPc : BitVec 64}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ endOff := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (atom.wordAtRange startOff endOff off) = some inst)
    (heval : evalPureInstr? (pl.atomAddr atom.id + BitVec.ofNat 64 off) inst rb =
      some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ R) post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post :=
  step_word_pure
    (Entails.trans hctx (codeAtomRangeLoaded_word_noReloc hstart hoff_align hoff_bound hnone halign_atom))
    hdec heval hcont

/-- Step a 2-word `ADRP + ADD` (or `ld.lld`-relaxed `NOP + ADR`) pair inside
    `CodeAtomRangeLoaded atom pl startOff endOff`. -/
theorem step_range_adrpAdd {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat}
    {rdBits : BitVec 32} {r1 : RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hpair : relaxableAdrpAddAtRange atom startOff endOff off = some (rdBits, r1))
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 8#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromZRBits (rdBits.setWidth 5))
          (pl.resolveTarget r1.target r1.addend)) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine reaches_with_codeAtomRangeLoaded hctx fun subSlice hreal => ?_
  have hb := codeAtomRangeRealizesSlice_bounds hreal
  have hp_words : relaxableAdrpAddWords atom.relocs off
      (atom.wordAtRange startOff endOff off)
      (atom.wordAtRange startOff endOff (off + 4)) = some (rdBits, r1) := by
    unfold relaxableAdrpAddAtRange at hpair
    split at hpair
    · exact hpair
    · cases hpair
  rcases relaxableAdrpAddWords_props hp_words with
    ⟨hw0_hdr, hw1_hdr, hw0_rd, hw1_rd, hw1_rn, hrd_ne31⟩
  have hextr := codeAtomRangeRealizesSlice_adrpAdd hreal hpair
  dsimp only at hextr
  rcases hextr with ⟨hoff_align, hstart, hoff_bound8, hcases⟩
  let base := pl.atomAddr atom.id
  let pc := base + BitVec.ofNat 64 off
  let t := pl.resolveTarget r1.target r1.addend
  let idx := rdBits.setWidth 5
  have halign0 : pc.toNat % 4 = 0 := atomOffset_align4 hb.2.2.2.2.2.1 hoff_align halign_atom
  have halign4 : (pc + 4#64).toNat % 4 = 0 := align4_add4 halign0
  have hpc4_eq : pc + 4#64 = base + BitVec.ofNat 64 (off + 4) := addr_add_nat_assoc base off 4
  have hpc8_eq : ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64) + 4#64 =
      (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 8#64 := by
    rw [BitVec.add_assoc]; rfl
  have hcode0 : (codeAt (base + BitVec.ofNat 64 startOff) subSlice ∗ ctx) ⊢
      codeAt pc (leBytes32 (word32OfBytesLE subSlice (off - startOff))) :=
    Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_subSlice hstart (by omega) (by omega))
  have hcode1 : (codeAt (base + BitVec.ofNat 64 startOff) subSlice ∗ ctx) ⊢
      codeAt (pc + 4#64) (leBytes32 (word32OfBytesLE subSlice (off - startOff + 4))) := by
    rw [hpc4_eq, show off - startOff + 4 = (off + 4) - startOff by omega]
    exact Entails.trans (sepConj_elim_left _ ctx)
      (codeAt_word_of_subSlice (by omega) (by omega) (by omega))
  have hzr_gpr : Reg.fromZRBits idx = .gpr idx := gpr_fromZRBits_eq hrd_ne31
  have hsp_gpr : Reg.fromSPBits idx = .gpr idx := gpr_fromSPBits_eq hrd_ne31
  rcases hcases with ⟨hrange, hwElf0, hwElf1⟩ | ⟨hrange, hwElf0, hwElf1⟩
  · rw [hwElf0] at hcode0; rw [hwElf1] at hcode1
    rcases decode_adrpWord_eval rb hw0_hdr hrange with ⟨inst0, hdec0, hev0⟩
    rw [hw0_rd, hzr_gpr] at hev0
    refine Reaches.step_pure_in_ctx hcode0 halign0 hdec0 hev0 ?_
    let rb1 := rb.writeReg64 (.gpr idx) (Arm64.Obj.pageOf t)
    rcases decode_addLo12Word_eval (pc := pc + 4#64) (target := t) rb1 hw1_hdr with
      ⟨inst1, hdec1, hev1⟩
    rw [hw1_rd, hw1_rn, hsp_gpr] at hev1
    have hread1 := readReg64_writeReg64_gpr_self rb hrd_ne31 (Arm64.Obj.pageOf t)
    have hsum : Arm64.Obj.pageOf t + (t &&& 0xfff#64) = t := Carbon.Pure.pageOf_add_lo12Of t
    have hidem : rb1.writeReg64 (.gpr idx) t = rb.writeReg64 (Reg.fromZRBits idx) t := by
      rw [hzr_gpr]; exact writeReg64_gpr_idem rb (Arm64.Obj.pageOf t) t
    dsimp only [pc, base] at hev1
    rw [hread1, hsum, hidem, hpc8_eq] at hev1
    exact Reaches.step_pure_in_ctx hcode1 halign4 hdec1 hev1
      (Reaches.mono_pre drop_slice_ctx hcont)
  · rw [hwElf0] at hcode0; rw [hwElf1] at hcode1
    refine Reaches.step_pure_in_ctx hcode0 halign0 decode_nopWord (evalPureInstr?_nop pc rb) ?_
    rcases decode_adrWord_eval rb (adrTemplate_hdr rdBits) hrange with ⟨inst1, hdec1, hev1⟩
    rw [adrTemplate_extract0_5, hpc8_eq] at hev1
    exact Reaches.step_pure_in_ctx hcode1 halign4 hdec1 hev1
      (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a 2-word `ADRP :got: + LDR :got_lo12:` pair (plus GOT relaxations) inside
    `CodeAtomRangeLoaded atom pl startOff endOff` + `GotSlotFrozen pl r1.target`. -/
theorem step_range_gotPair {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat}
    {rdBits : BitVec 32} {r1 : RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hgot : ctx ⊢ GotSlotFrozen pl r1.target)
    (hpair : relaxableGotPairAtRange atom startOff endOff off = some (rdBits, r1))
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 8#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromZRBits (rdBits.setWidth 5))
          (pl.targetBase r1.target)) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine reaches_with_codeAtomRangeLoaded hctx fun subSlice hreal => ?_
  have hb := codeAtomRangeRealizesSlice_bounds hreal
  have hp_words : relaxableGotPairWords atom.relocs off
      (atom.wordAtRange startOff endOff off)
      (atom.wordAtRange startOff endOff (off + 4)) = some (rdBits, r1) := by
    unfold relaxableGotPairAtRange at hpair
    split at hpair
    · exact hpair
    · cases hpair
  rcases relaxableGotPairWords_props hp_words with
    ⟨hw0_hdr, hw1_hdr, hw0_rd, hw1_rd, hw1_rn, hrd_ne31⟩
  have hextr := codeAtomRangeRealizesSlice_gotPair hreal hpair
  dsimp only at hextr
  rcases hextr with ⟨hoff_align, hstart, hoff_bound8, hcases⟩
  let base := pl.atomAddr atom.id
  let pc := base + BitVec.ofNat 64 off
  let s := pl.targetBase r1.target
  let g := pl.gotSlot r1.target
  let idx := rdBits.setWidth 5
  have halign0 : pc.toNat % 4 = 0 := atomOffset_align4 hb.2.2.2.2.2.1 hoff_align halign_atom
  have halign4 : (pc + 4#64).toNat % 4 = 0 := align4_add4 halign0
  have hpc4_eq : pc + 4#64 = base + BitVec.ofNat 64 (off + 4) := addr_add_nat_assoc base off 4
  have hpc8_eq : ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64) + 4#64 =
      (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 8#64 := by
    rw [BitVec.add_assoc]; rfl
  have hcode0 : (codeAt (base + BitVec.ofNat 64 startOff) subSlice ∗ ctx) ⊢
      codeAt pc (leBytes32 (word32OfBytesLE subSlice (off - startOff))) :=
    Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_subSlice hstart (by omega) (by omega))
  have hcode1 : (codeAt (base + BitVec.ofNat 64 startOff) subSlice ∗ ctx) ⊢
      codeAt (pc + 4#64) (leBytes32 (word32OfBytesLE subSlice (off - startOff + 4))) := by
    rw [hpc4_eq, show off - startOff + 4 = (off + 4) - startOff by omega]
    exact Entails.trans (sepConj_elim_left _ ctx)
      (codeAt_word_of_subSlice (by omega) (by omega) (by omega))
  have hzr_gpr : Reg.fromZRBits idx = .gpr idx := gpr_fromZRBits_eq hrd_ne31
  have hsp_gpr : Reg.fromSPBits idx = .gpr idx := gpr_fromSPBits_eq hrd_ne31
  rcases hcases with
    ⟨hrange_g, hal_g, hwElf0, hwElf1⟩ | ⟨hrange_s, hwElf0, hwElf1⟩ | ⟨hrange_s, hwElf0, hwElf1⟩
  · rw [hwElf0] at hcode0; rw [hwElf1] at hcode1
    rcases decode_adrpWord_eval rb hw0_hdr hrange_g with ⟨inst0, hdec0, hev0⟩
    rw [hw0_rd, hzr_gpr] at hev0
    refine Reaches.step_pure_in_ctx hcode0 halign0 hdec0 hev0 ?_
    let rb1 := rb.writeReg64 (.gpr idx) (Arm64.Obj.pageOf g)
    have hdec1 := decode_ldstLo12Word_ldr64 (target := g) hw1_hdr hal_g
    rw [hw1_rd, hw1_rn, hzr_gpr, hsp_gpr] at hdec1
    have hpts_got : (codeAt (base + BitVec.ofNat 64 startOff) subSlice ∗ ctx) ⊢
        ptsTo g .discarded (leBytes64 s) := by
      refine Entails.trans (sepConj_elim_right _ ctx) ?_
      have h := hgot; unfold GotSlotFrozen at h
      rw [← Carbon.Pure.leBytes64_eq_bytesLE] at h; exact h
    have hea : rb1.readReg64 (.gpr idx) + (g &&& 0xfff#64) = g := by
      rw [readReg64_writeReg64_gpr_self rb hrd_ne31 (Arm64.Obj.pageOf g)]
      exact Carbon.Pure.pageOf_add_lo12Of g
    refine step_ldr64_offset_pers_in_ctx hcode1 hpts_got halign4 hdec1 (fun h => nomatch h) hea ?_
    have hidem : rb1.writeReg64 (.gpr idx) s = rb.writeReg64 (Reg.fromZRBits idx) s := by
      rw [hzr_gpr]; exact writeReg64_gpr_idem rb (Arm64.Obj.pageOf g) s
    rw [hidem, hpc8_eq]
    exact Reaches.mono_pre drop_slice_ctx hcont
  · rw [hwElf0] at hcode0; rw [hwElf1] at hcode1
    rcases decode_adrpWord_eval rb hw0_hdr hrange_s with ⟨inst0, hdec0, hev0⟩
    rw [hw0_rd, hzr_gpr] at hev0
    refine Reaches.step_pure_in_ctx hcode0 halign0 hdec0 hev0 ?_
    let rb1 := rb.writeReg64 (.gpr idx) (Arm64.Obj.pageOf s)
    have hdec1 := decode_ldrToAddLo12Word (atom.wordAtRange startOff endOff (off + 4)) s
    rw [hw1_rd, hw1_rn, hsp_gpr] at hdec1
    have hev1 := evalPureInstr?_addLo12 (pc + 4#64) s (.gpr idx) (.gpr idx) rb1
    have hread1 := readReg64_writeReg64_gpr_self rb hrd_ne31 (Arm64.Obj.pageOf s)
    have hsum : Arm64.Obj.pageOf s + (s &&& 0xfff#64) = s := Carbon.Pure.pageOf_add_lo12Of s
    have hidem : rb1.writeReg64 (.gpr idx) s = rb.writeReg64 (Reg.fromZRBits idx) s := by
      rw [hzr_gpr]; exact writeReg64_gpr_idem rb (Arm64.Obj.pageOf s) s
    dsimp only [pc, base] at hev1
    rw [hread1, hsum, hidem, hpc8_eq] at hev1
    exact Reaches.step_pure_in_ctx hcode1 halign4 hdec1 hev1
      (Reaches.mono_pre drop_slice_ctx hcont)
  · rw [hwElf0] at hcode0; rw [hwElf1] at hcode1
    refine Reaches.step_pure_in_ctx hcode0 halign0 decode_nopWord (evalPureInstr?_nop pc rb) ?_
    rcases decode_adrWord_eval rb (adrTemplate_hdr rdBits) hrange_s with ⟨inst1, hdec1, hev1⟩
    rw [adrTemplate_extract0_5, hpc8_eq] at hev1
    exact Reaches.step_pure_in_ctx hcode1 halign4 hdec1 hev1
      (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step an adjacent `ADRP :gottprel: + LDR :gottprel_lo12:` TLS IE pair inside `CodeAtomRangeLoaded`
    (either unrelaxed GOTTPREL load via `GotSlotFrozen` or IE->LE `MOVZ + MOVK` when
    `pl.gotSlot r1.target = 0#64`), writing `pl.targetBase r1.target` into `Xd` (`Xd ≠ XZR`). -/
theorem step_range_tlsIePair {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat}
    {rdBits : BitVec 32} {r1 : RelocSite} {rb : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hgot : pl.gotSlot r1.target = 0#64 ∨ (ctx ⊢ GotSlotFrozen pl r1.target))
    (hpair : relaxableTlsIePairAtRange atom startOff endOff off = some (rdBits, r1))
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 8#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromZRBits (rdBits.setWidth 5))
          (pl.targetBase r1.target)) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine reaches_with_codeAtomRangeLoaded hctx fun subSlice hreal => ?_
  have hb := codeAtomRangeRealizesSlice_bounds hreal
  have hp_words : relaxableTlsIePairWords atom.relocs off
      (atom.wordAtRange startOff endOff off)
      (atom.wordAtRange startOff endOff (off + 4)) = some (rdBits, r1) := by
    unfold relaxableTlsIePairAtRange at hpair
    split at hpair
    · exact hpair
    · cases hpair
  rcases relaxableTlsIePairWords_props hp_words with
    ⟨hw0_hdr, hw1_hdr, hw0_rd, hw1_rd, hw1_rn, hrd_ne31⟩
  have hextr := codeAtomRangeRealizesSlice_tlsIePair hreal hpair
  dsimp only at hextr
  rcases hextr with ⟨hoff_align, hstart, hoff_bound8, hcases⟩
  let base := pl.atomAddr atom.id
  let pc := base + BitVec.ofNat 64 off
  let s := pl.targetBase r1.target
  let g := pl.gotSlot r1.target
  let idx := rdBits.setWidth 5
  have halign0 : pc.toNat % 4 = 0 := atomOffset_align4 hb.2.2.2.2.2.1 hoff_align halign_atom
  have halign4 : (pc + 4#64).toNat % 4 = 0 := align4_add4 halign0
  have hpc4_eq : pc + 4#64 = base + BitVec.ofNat 64 (off + 4) := addr_add_nat_assoc base off 4
  have hpc8_eq : ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64) + 4#64 =
      (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 8#64 := by
    rw [BitVec.add_assoc]; rfl
  have hcode0 : (codeAt (base + BitVec.ofNat 64 startOff) subSlice ∗ ctx) ⊢
      codeAt pc (leBytes32 (word32OfBytesLE subSlice (off - startOff))) :=
    Entails.trans (sepConj_elim_left _ ctx) (codeAt_word_of_subSlice hstart (by omega) (by omega))
  have hcode1 : (codeAt (base + BitVec.ofNat 64 startOff) subSlice ∗ ctx) ⊢
      codeAt (pc + 4#64) (leBytes32 (word32OfBytesLE subSlice (off - startOff + 4))) := by
    rw [hpc4_eq, show off - startOff + 4 = (off + 4) - startOff by omega]
    exact Entails.trans (sepConj_elim_left _ ctx)
      (codeAt_word_of_subSlice (by omega) (by omega) (by omega))
  have hzr_gpr : Reg.fromZRBits idx = .gpr idx := gpr_fromZRBits_eq hrd_ne31
  have hsp_gpr : Reg.fromSPBits idx = .gpr idx := gpr_fromSPBits_eq hrd_ne31
  rcases hcases with ⟨hg_ne0, hrange_g, hal_g, hwElf0, hwElf1⟩ | ⟨hrange_s, hwElf0, hwElf1⟩
  · rcases hgot with hg0 | hgot_ctx
    · exact absurd hg0 hg_ne0
    · rw [hwElf0] at hcode0; rw [hwElf1] at hcode1
      rcases decode_adrpWord_eval rb hw0_hdr hrange_g with ⟨inst0, hdec0, hev0⟩
      rw [hw0_rd, hzr_gpr] at hev0
      refine Reaches.step_pure_in_ctx hcode0 halign0 hdec0 hev0 ?_
      let rb1 := rb.writeReg64 (.gpr idx) (Arm64.Obj.pageOf g)
      have hdec1 := decode_ldstLo12Word_ldr64 (target := g) hw1_hdr hal_g
      rw [hw1_rd, hw1_rn, hzr_gpr, hsp_gpr] at hdec1
      have hpts_got : (codeAt (base + BitVec.ofNat 64 startOff) subSlice ∗ ctx) ⊢
          ptsTo g .discarded (leBytes64 s) := by
        refine Entails.trans (sepConj_elim_right _ ctx) ?_
        have h := hgot_ctx; unfold GotSlotFrozen at h
        rw [← Carbon.Pure.leBytes64_eq_bytesLE] at h; exact h
      have hea : rb1.readReg64 (.gpr idx) + (g &&& 0xfff#64) = g := by
        rw [readReg64_writeReg64_gpr_self rb hrd_ne31 (Arm64.Obj.pageOf g)]
        exact Carbon.Pure.pageOf_add_lo12Of g
      refine step_ldr64_offset_pers_in_ctx hcode1 hpts_got halign4 hdec1 (fun h => nomatch h) hea ?_
      have hidem : rb1.writeReg64 (.gpr idx) s = rb.writeReg64 (Reg.fromZRBits idx) s := by
        rw [hzr_gpr]; exact writeReg64_gpr_idem rb (Arm64.Obj.pageOf g) s
      rw [hidem, hpc8_eq]
      exact Reaches.mono_pre drop_slice_ctx hcont
  · rw [hwElf0] at hcode0; rw [hwElf1] at hcode1
    rcases decode_tlsieMovzWord_eval (atom.wordAtRange startOff endOff off) pc s rb with
      ⟨inst0, hdec0, hev0⟩
    rw [hw0_rd, hzr_gpr] at hev0
    refine Reaches.step_pure_in_ctx hcode0 halign0 hdec0 hev0 ?_
    let rb1 := rb.writeReg64 (.gpr idx) (s &&& 0xffff0000#64)
    rcases decode_tlsieMovkWord_eval (atom.wordAtRange startOff endOff (off + 4)) (pc + 4#64) s rb1 with
      ⟨inst1, hdec1, hev1⟩
    rw [hw1_rd, hzr_gpr] at hev1
    have hread1 := readReg64_writeReg64_gpr_self rb hrd_ne31 (s &&& 0xffff0000#64)
    have hcomb : ((s &&& 0xffff0000#64) &&& 0xffffffffffff0000#64) ||| (s &&& 0xffff#64) = s :=
      tlsdesc_le_combine_of_lt s hrange_s
    have hidem : rb1.writeReg64 (.gpr idx) s = rb.writeReg64 (Reg.fromZRBits idx) s := by
      rw [hzr_gpr]; exact writeReg64_gpr_idem rb (s &&& 0xffff0000#64) s
    dsimp only [pc, base] at hev1
    rw [hread1, hcomb, hidem, hpc8_eq] at hev1
    exact Reaches.step_pure_in_ctx hcode1 halign4 hdec1 hev1
      (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a standalone `.adrpHi21` instruction from `CodeSingleRelocAt`. -/
theorem step_singleReloc_adrp {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hsingle : ctx ⊢ CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .adrpHi21 := by decide)
    (hw0 : w0 &&& 0x9f000000#32 = 0x90000000#32 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromZRBits (w0.extractLsb' 0 5))
          (Arm64.Obj.pageOf (pl.resolveTarget r.target r.addend))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine with_codeSingleRelocAt hsingle fun wElf hprop halign => ?_
  have hsr := (singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [singleRelocRealizesWord, hkind, Bool.and_eq_true, adrpInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, rfl⟩
  rcases decode_adrpWord_eval rb hw0 hrange with ⟨inst, hdec, heval⟩
  exact Reaches.step_pure_in_ctx (sepConj_elim_left _ ctx) halign hdec heval
    (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a standalone `.adrpHi21Nc` instruction from `CodeSingleRelocAt`. -/
theorem step_singleReloc_adrpNc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hsingle : ctx ⊢ CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .adrpHi21Nc := by decide)
    (hw0 : w0 &&& 0x9f000000#32 = 0x90000000#32 := by decide)
    (hrange : Arm64.Obj.AdrpInRange (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (pl.resolveTarget r.target r.addend))
    (hcont : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromZRBits (w0.extractLsb' 0 5))
          (Arm64.Obj.pageOf (pl.resolveTarget r.target r.addend))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine with_codeSingleRelocAt hsingle fun wElf hprop halign => ?_
  have hsr := (singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [singleRelocRealizesWord, hkind, beq_iff_eq] at hsr
  subst hsr
  rcases decode_adrpWord_eval rb hw0 hrange with ⟨inst, hdec, heval⟩
  exact Reaches.step_pure_in_ctx (sepConj_elim_left _ ctx) halign hdec heval
    (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a standalone `.adrGotPage` instruction from `CodeSingleRelocAt`. -/
theorem step_singleReloc_adrpGot {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hsingle : ctx ⊢ CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .adrGotPage := by decide)
    (hw0 : w0 &&& 0x9f000000#32 = 0x90000000#32 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromZRBits (w0.extractLsb' 0 5))
          (Arm64.Obj.pageOf (pl.gotSlot r.target))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine with_codeSingleRelocAt hsingle fun wElf hprop halign => ?_
  have hsr := (singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [singleRelocRealizesWord, hkind, Bool.and_eq_true, adrpInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, rfl⟩
  rcases decode_adrpWord_eval rb hw0 hrange with ⟨inst, hdec, heval⟩
  exact Reaches.step_pure_in_ctx (sepConj_elim_left _ ctx) halign hdec heval
    (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a standalone `.addLo12` instruction from `CodeSingleRelocAt`. -/
theorem step_singleReloc_addLo12 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hsingle : ctx ⊢ CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .addLo12 := by decide)
    (hw0 : w0 &&& 0xffc00000#32 = 0x91000000#32 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromSPBits (w0.extractLsb' 0 5))
          (rb.readReg64 (Reg.fromSPBits (w0.extractLsb' 5 5)) +
            Arm64.Obj.lo12Of (pl.resolveTarget r.target r.addend))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine with_codeSingleRelocAt hsingle fun wElf hprop halign => ?_
  have hsr := (singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [singleRelocRealizesWord, hkind, beq_iff_eq] at hsr
  subst hsr
  rcases decode_addLo12Word_eval
      (pc := pl.atomAddr atomId + BitVec.ofNat 64 off)
      (target := pl.resolveTarget r.target r.addend) rb hw0 with ⟨inst, hdec, heval⟩
  exact Reaches.step_pure_in_ctx (sepConj_elim_left _ ctx) halign hdec heval
    (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a standalone `.ld64GotLo12Nc` instruction from `CodeSingleRelocAt` + `GotSlotFrozen`. -/
theorem step_singleReloc_gotLdr {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hsingle : ctx ⊢ CodeSingleRelocAt atomId pl off w0 r)
    (hgot : ctx ⊢ GotSlotFrozen pl r.target)
    (hkind : r.kind = .ld64GotLo12Nc := by decide)
    (hw0 : w0 &&& 0xffc00000#32 = 0xf9400000#32 := by decide)
    (hrn_ne_sp : Reg.fromSPBits (w0.extractLsb' 5 5) ≠ .sp := by decide)
    (hbase_reg : rb.readReg64 (Reg.fromSPBits (w0.extractLsb' 5 5)) =
      Arm64.Obj.pageOf (pl.gotSlot r.target))
    (hcont : Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64 (Reg.fromZRBits (w0.extractLsb' 0 5))
          (pl.targetBase r.target)) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  refine with_codeSingleRelocAt hsingle fun wElf hprop halign => ?_
  have hsr := (singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [singleRelocRealizesWord, hkind, Bool.and_eq_true, lo12AlignedBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hal_g, rfl⟩
  have hdec := decode_ldstLo12Word_ldr64 (target := pl.gotSlot r.target) hw0 hal_g
  have hpts_got : (codeAt (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (leBytes32 (Arm64.Obj.lo12Word 3 w0 (pl.gotSlot r.target))) ∗ ctx) ⊢
      ptsTo (pl.gotSlot r.target) .discarded (leBytes64 (pl.targetBase r.target)) := by
    refine Entails.trans (sepConj_elim_right _ ctx) ?_
    have h := hgot; unfold GotSlotFrozen at h
    rw [← Carbon.Pure.leBytes64_eq_bytesLE] at h; exact h
  have hea : rb.readReg64 (Reg.fromSPBits (w0.extractLsb' 5 5)) +
      (pl.gotSlot r.target &&& 0xfff#64) = pl.gotSlot r.target := by
    rw [hbase_reg]; exact Carbon.Pure.pageOf_add_lo12Of (pl.gotSlot r.target)
  exact step_ldr64_offset_pers_in_ctx (sepConj_elim_left _ ctx) hpts_got halign hdec hrn_ne_sp hea
    (Reaches.mono_pre drop_slice_ctx hcont)

/-- Step a `.call26` `BL` instruction from `CodeSingleRelocAt`. -/
theorem step_singleReloc_call26 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hsingle : ctx ⊢ CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .call26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : w0 &&& 0xfc000000#32 = 0x94000000#32 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTarget atomId off r.target) ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
          spec.post { rb with x30 := (pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
        spec.pre { rb with x30 := (pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64 } ∗ R)
      post := by
  refine with_codeSingleRelocAt hsingle fun wElf hprop halign => ?_
  have hsr := (singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [singleRelocRealizesWord, hkind, hndef, hadd, LinkPlacement.resolveTarget_zero,
    Bool.false_eq_true, ↓reduceIte, Bool.and_eq_true, branchInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, rfl⟩
  have hdest_eq : (pl.veneerAt atomId off).getD (pl.targetBase r.target) =
      pl.callTarget atomId off r.target := rfl
  rw [hdest_eq] at hrange ⊢
  have hok' : AbiCallOk onExit (pl.callTarget atomId off r.target)
      (codeAt (pl.atomAddr atomId + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.branchWord w0 (pl.atomAddr atomId + BitVec.ofNat 64 off)
          (pl.callTarget atomId off r.target))) ∗ ctx) spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  exact AbiCallOk.step_branchWord_bl (sepConj_elim_left _ ctx) halign hw0 hrange hsp hcap hok'
    (fun rb' hcs => Reaches.mono_pre drop_slice_ctx (hcont rb' hcs))

/-- `FrameX30` wrapper around `step_singleReloc_call26`. -/
theorem step_singleReloc_call26_frameX30 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hsingle : ctx ⊢ CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .call26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : w0 &&& 0xfc000000#32 = 0x94000000#32 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTarget atomId off r.target) ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post := by
  rw [← hx30.1 rb ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)]
  refine step_singleReloc_call26 hsingle hkind hadd hndef hw0 hsp hcap hok (fun rb' hcs => ?_)
  rw [hx30.2 rb rb' ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)]
  exact hcont rb' hcs

/-- Close a relocated tail-call `.jump26` `B` from `CodeSingleRelocAt`. -/
theorem step_singleReloc_tail_jump26 {onExit : ProcessOutcome → Prop}
    {ctx : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    (hsingle : ctx ⊢ CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .jump26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : w0 &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTarget atomId off r.target) ctx spec flavor) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
      (fun pc' => ⌜pc' = rb.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') := by
  refine with_codeSingleRelocAt hsingle fun wElf hprop halign => ?_
  have hsr := (singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [singleRelocRealizesWord, hkind, hndef, hadd, LinkPlacement.resolveTarget_zero,
    Bool.false_eq_true, ↓reduceIte, Bool.and_eq_true, branchInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, rfl⟩
  have hdest_eq : (pl.veneerAt atomId off).getD (pl.targetBase r.target) =
      pl.callTarget atomId off r.target := rfl
  rw [hdest_eq] at hrange ⊢
  have hdec := decode_branchWord_b hw0 hrange
  have hok' : AbiCallOk onExit (pl.callTarget atomId off r.target)
      (codeAt (pl.atomAddr atomId + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.branchWord w0 (pl.atomAddr atomId + BitVec.ofNat 64 off)
          (pl.callTarget atomId off r.target))) ∗ ctx) spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  exact AbiCallOk.tail_call_b (sepConj_elim_left _ ctx) halign hdec hsp hcap hok'

/-- Step a `.call26` `BL` instruction (arbitrary `r.addend`) from `CodeSingleRelocAt`. -/
theorem step_singleReloc_call26_addend {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hsingle : ctx ⊢ CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .call26 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : w0 &&& 0xfc000000#32 = 0x94000000#32 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTargetAddend atomId off r.target r.addend) ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
          spec.post { rb with x30 := (pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
        spec.pre { rb with x30 := (pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64 } ∗ R)
      post := by
  refine with_codeSingleRelocAt hsingle fun wElf hprop halign => ?_
  have hsr := (singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [singleRelocRealizesWord, hkind, hndef,
    Bool.false_eq_true, ↓reduceIte, Bool.and_eq_true, branchInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, rfl⟩
  have hdest_eq : (pl.veneerAt atomId off).getD (pl.resolveTarget r.target r.addend) =
      pl.callTargetAddend atomId off r.target r.addend := rfl
  rw [hdest_eq] at hrange ⊢
  have hok' : AbiCallOk onExit (pl.callTargetAddend atomId off r.target r.addend)
      (codeAt (pl.atomAddr atomId + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.branchWord w0 (pl.atomAddr atomId + BitVec.ofNat 64 off)
          (pl.callTargetAddend atomId off r.target r.addend))) ∗ ctx) spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  exact AbiCallOk.step_branchWord_bl (sepConj_elim_left _ ctx) halign hw0 hrange hsp hcap hok'
    (fun rb' hcs => Reaches.mono_pre drop_slice_ctx (hcont rb' hcs))

/-- `FrameX30` wrapper around `step_singleReloc_call26_addend`. -/
theorem step_singleReloc_call26_addend_frameX30 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hsingle : ctx ⊢ CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .call26 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : w0 &&& 0xfc000000#32 = 0x94000000#32 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTargetAddend atomId off r.target r.addend) ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post := by
  rw [← hx30.1 rb ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)]
  refine step_singleReloc_call26_addend hsingle hkind hndef hw0 hsp hcap hok (fun rb' hcs => ?_)
  rw [hx30.2 rb rb' ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)]
  exact hcont rb' hcs

/-- Close a relocated tail-call `.jump26` `B` (arbitrary `r.addend`) from `CodeSingleRelocAt`. -/
theorem tail_singleReloc_jump26_addend {onExit : ProcessOutcome → Prop}
    {ctx : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    (hsingle : ctx ⊢ CodeSingleRelocAt atomId pl off w0 r)
    (hkind : r.kind = .jump26 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : w0 &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTargetAddend atomId off r.target r.addend) ctx spec flavor) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
      (fun pc' => ⌜pc' = rb.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') := by
  refine with_codeSingleRelocAt hsingle fun wElf hprop halign => ?_
  have hsr := (singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [singleRelocRealizesWord, hkind, hndef,
    Bool.false_eq_true, ↓reduceIte, Bool.and_eq_true, branchInRangeBV_iff, beq_iff_eq] at hsr
  rcases hsr with ⟨hrange, rfl⟩
  have hdest_eq : (pl.veneerAt atomId off).getD (pl.resolveTarget r.target r.addend) =
      pl.callTargetAddend atomId off r.target r.addend := rfl
  rw [hdest_eq] at hrange ⊢
  have hdec := decode_branchWord_b hw0 hrange
  have hok' : AbiCallOk onExit (pl.callTargetAddend atomId off r.target r.addend)
      (codeAt (pl.atomAddr atomId + BitVec.ofNat 64 off)
        (leBytes32 (Arm64.Obj.branchWord w0 (pl.atomAddr atomId + BitVec.ofNat 64 off)
          (pl.callTargetAddend atomId off r.target r.addend))) ∗ ctx) spec flavor :=
    AbiCallOk.mono_ctx (sepConj_elim_right _ ctx) hok
  exact AbiCallOk.tail_call_b (sepConj_elim_left _ ctx) halign hdec hsp hcap hok'

/-- Step an indirect call `BLR Xn` from `CodeWordAt`. -/
theorem step_word_blr {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {rn : Reg}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hword : ctx ⊢ CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some (.blr rn) := by decide)
    (htarget : rb.readReg64 rn = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
          spec.post { rb with x30 := (pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
        spec.pre { rb with x30 := (pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64 } ∗ R)
      post :=
  with_codeWordAt hword fun hcode halign =>
    AbiCallOk.step_blr hcode halign hdec htarget hsp hcap hok hcont

/-- `FrameX30` wrapper around `step_word_blr`. -/
theorem step_word_blr_frameX30 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {rn : Reg}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hword : ctx ⊢ CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some (.blr rn) := by decide)
    (htarget : rb.readReg64 rn = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post := by
  rw [← hx30.1 rb ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)]
  refine step_word_blr hword hdec htarget hsp hcap hok (fun rb' hcs => ?_)
  rw [hx30.2 rb rb' ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)]
  exact hcont rb' hcs

/-- Step a non-relocated direct call `BL imm` from `CodeWordAt`. -/
theorem step_word_bl {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {imm : BitVec 64}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hword : ctx ⊢ CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some (.bl imm) := by decide)
    (htarget : (pl.atomAddr atomId + BitVec.ofNat 64 off) + imm = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
          spec.post { rb with x30 := (pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
        spec.pre { rb with x30 := (pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64 } ∗ R)
      post := by
  have himm : imm = entry - (pl.atomAddr atomId + BitVec.ofNat 64 off) := by
    rw [← htarget, BitVec.add_comm, BitVec.add_sub_cancel]
  rw [himm] at hdec
  exact with_codeWordAt hword fun hcode halign =>
    AbiCallOk.step_bl hcode halign hdec hsp hcap hok hcont

/-- `FrameX30` wrapper around `step_word_bl`. -/
theorem step_word_bl_frameX30 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {imm : BitVec 64}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hword : ctx ⊢ CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some (.bl imm) := by decide)
    (htarget : (pl.atomAddr atomId + BitVec.ofNat 64 off) + imm = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post := by
  rw [← hx30.1 rb ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)]
  refine step_word_bl hword hdec htarget hsp hcap hok (fun rb' hcs => ?_)
  rw [hx30.2 rb rb' ((pl.atomAddr atomId + BitVec.ofNat 64 off) + 4#64)]
  exact hcont rb' hcs

/-- Close an indirect tail-call `BR Xn` from `CodeWordAt`. -/
theorem step_word_tail_br {onExit : ProcessOutcome → Prop}
    {ctx : SepProp} [SepPersistent ctx]
    {atomId : AtomId} {pl : LinkPlacement} {off : Nat} {w0 : BitVec 32} {rn : Reg}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    (hword : ctx ⊢ CodeWordAt atomId pl off w0)
    (hdec : Arm64.decode w0 = some (.br rn) := by decide)
    (htarget : rb.readReg64 rn = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    Reaches onExit (pl.atomAddr atomId + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
      (fun pc' => ⌜pc' = rb.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') :=
  with_codeWordAt hword fun hcode halign =>
    AbiCallOk.tail_call_br hcode halign hdec htarget hsp hcap hok

/-- Step a standalone `.adrpHi21` instruction inside `CodeAtomRangeLoaded`. -/
theorem step_range_single_adrp {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hlt_end : off < endOff := by decide)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .adrpHi21 := by decide)
    (hstand : isStandaloneRelocOffsetRange atom startOff endOff off = true := by decide)
    (hw0 : (atom.wordAtRange startOff endOff off) &&& 0x9f000000#32 = 0x90000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64
          (Reg.fromZRBits ((atom.wordAtRange startOff endOff off).extractLsb' 0 5))
          (Arm64.Obj.pageOf (pl.resolveTarget r.target r.addend))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post :=
  step_singleReloc_adrp
    (Entails.trans hctx (codeAtomRangeLoaded_word_singleReloc hstart hlt_end hrel hstand halign_atom))
    hkind hw0 hcont

/-- Step a standalone `.adrpHi21Nc` instruction inside `CodeAtomRangeLoaded`. -/
theorem step_range_single_adrpNc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hlt_end : off < endOff := by decide)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .adrpHi21Nc := by decide)
    (hw0 : (atom.wordAtRange startOff endOff off) &&& 0x9f000000#32 = 0x90000000#32 := by decide)
    (hrange : Arm64.Obj.AdrpInRange (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (pl.resolveTarget r.target r.addend))
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64
          (Reg.fromZRBits ((atom.wordAtRange startOff endOff off).extractLsb' 0 5))
          (Arm64.Obj.pageOf (pl.resolveTarget r.target r.addend))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post := by
  have hstand := isStandaloneRelocOffsetRange_of_kind (startOff := startOff) (endOff := endOff) hrel
    (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide)
    (by rw [hkind]; decide) (by rw [hkind]; decide)
  exact step_singleReloc_adrpNc
    (Entails.trans hctx (codeAtomRangeLoaded_word_singleReloc hstart hlt_end hrel hstand halign_atom))
    hkind hw0 hrange hcont

/-- Step a standalone `.adrGotPage` instruction inside `CodeAtomRangeLoaded`. -/
theorem step_range_single_adrpGot {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hlt_end : off < endOff := by decide)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .adrGotPage := by decide)
    (hstand : isStandaloneRelocOffsetRange atom startOff endOff off = true := by decide)
    (hw0 : (atom.wordAtRange startOff endOff off) &&& 0x9f000000#32 = 0x90000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64
          (Reg.fromZRBits ((atom.wordAtRange startOff endOff off).extractLsb' 0 5))
          (Arm64.Obj.pageOf (pl.gotSlot r.target))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post :=
  step_singleReloc_adrpGot
    (Entails.trans hctx (codeAtomRangeLoaded_word_singleReloc hstart hlt_end hrel hstand halign_atom))
    hkind hw0 hcont

/-- Step a standalone `.addLo12` instruction inside `CodeAtomRangeLoaded`. -/
theorem step_range_single_addLo12 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hlt_end : off < endOff := by decide)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .addLo12 := by decide)
    (hstand : isStandaloneRelocOffsetRange atom startOff endOff off = true := by decide)
    (hw0 : (atom.wordAtRange startOff endOff off) &&& 0xffc00000#32 = 0x91000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64
          (Reg.fromSPBits ((atom.wordAtRange startOff endOff off).extractLsb' 0 5))
          (rb.readReg64 (Reg.fromSPBits ((atom.wordAtRange startOff endOff off).extractLsb' 5 5)) +
            Arm64.Obj.lo12Of (pl.resolveTarget r.target r.addend))) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post :=
  step_singleReloc_addLo12
    (Entails.trans hctx (codeAtomRangeLoaded_word_singleReloc hstart hlt_end hrel hstand halign_atom))
    hkind hw0 hcont

/-- Step a standalone `.ld64GotLo12Nc` GOT load inside `CodeAtomRangeLoaded` + `GotSlotFrozen`. -/
theorem step_range_single_gotLdr {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {r : RelocSite}
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hgot : ctx ⊢ GotSlotFrozen pl r.target)
    (hstart : startOff ≤ off := by decide)
    (hlt_end : off < endOff := by decide)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .ld64GotLo12Nc := by decide)
    (hstand : isStandaloneRelocOffsetRange atom startOff endOff off = true := by decide)
    (hw0 : (atom.wordAtRange startOff endOff off) &&& 0xffc00000#32 = 0xf9400000#32 := by decide)
    (hrn_ne_sp : Reg.fromSPBits ((atom.wordAtRange startOff endOff off).extractLsb' 5 5) ≠ .sp := by decide)
    (hbase_reg :
      rb.readReg64 (Reg.fromSPBits ((atom.wordAtRange startOff endOff off).extractLsb' 5 5)) =
        Arm64.Obj.pageOf (pl.gotSlot r.target))
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hcont : Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
      (ctx ∗ regsOwn (rb.writeReg64
          (Reg.fromZRBits ((atom.wordAtRange startOff endOff off).extractLsb' 0 5))
          (pl.targetBase r.target)) ∗ R)
      post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off) (ctx ∗ regsOwn rb ∗ R) post :=
  step_singleReloc_gotLdr
    (Entails.trans hctx (codeAtomRangeLoaded_word_singleReloc hstart hlt_end hrel hstand halign_atom))
    hgot hkind hw0 hrn_ne_sp hbase_reg hcont

/-- Step a relocated `BL` (`.call26`) inside `CodeAtomRangeLoaded` using `pl.callTarget atom.id off r.target`. -/
theorem step_range_call26 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hlt_end : off < endOff := by decide)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .call26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (atom.wordAtRange startOff endOff off) &&& 0xfc000000#32 = 0x94000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTarget atom.id off r.target) ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
          spec.post { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
        spec.pre { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } ∗ R)
      post := by
  have hstand := isStandaloneRelocOffsetRange_of_kind (startOff := startOff) (endOff := endOff) hrel
    (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide)
    (by rw [hkind]; decide) (by rw [hkind]; decide)
  exact step_singleReloc_call26
    (Entails.trans hctx (codeAtomRangeLoaded_word_singleReloc hstart hlt_end hrel hstand halign_atom))
    hkind hadd hndef hw0 hsp hcap hok hcont

/-- `FrameX30` convenience wrapper around `step_range_call26`. -/
theorem step_range_call26_frameX30 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hlt_end : off < endOff := by decide)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .call26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (atom.wordAtRange startOff endOff off) &&& 0xfc000000#32 = 0x94000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTarget atom.id off r.target) ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post := by
  have hstand := isStandaloneRelocOffsetRange_of_kind (startOff := startOff) (endOff := endOff) hrel
    (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide)
    (by rw [hkind]; decide) (by rw [hkind]; decide)
  exact step_singleReloc_call26_frameX30 hx30
    (Entails.trans hctx (codeAtomRangeLoaded_word_singleReloc hstart hlt_end hrel hstand halign_atom))
    hkind hadd hndef hw0 hsp hcap hok hcont

/-- Close a relocated tail-call `B` (`.jump26`) inside `CodeAtomRangeLoaded`. -/
theorem step_range_tail_jump26 {onExit : ProcessOutcome → Prop}
    {ctx : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hlt_end : off < endOff := by decide)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .jump26 := by decide)
    (hadd : r.addend = 0 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (atom.wordAtRange startOff endOff off) &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTarget atom.id off r.target) ctx spec flavor) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
      (fun pc' => ⌜pc' = rb.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') := by
  have hstand := isStandaloneRelocOffsetRange_of_kind (startOff := startOff) (endOff := endOff) hrel
    (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide)
    (by rw [hkind]; decide) (by rw [hkind]; decide)
  exact step_singleReloc_tail_jump26
    (Entails.trans hctx (codeAtomRangeLoaded_word_singleReloc hstart hlt_end hrel hstand halign_atom))
    hkind hadd hndef hw0 hsp hcap hok

/-- Step a relocated `BL` (`.call26`, arbitrary `r.addend`) inside `CodeAtomRangeLoaded` using
    `pl.callTargetAddend atom.id off r.target r.addend`. -/
theorem step_range_call26_addend {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hlt_end : off < endOff := by decide)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .call26 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (atom.wordAtRange startOff endOff off) &&& 0xfc000000#32 = 0x94000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTargetAddend atom.id off r.target r.addend) ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
          spec.post { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
        spec.pre { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } ∗ R)
      post := by
  have hstand := isStandaloneRelocOffsetRange_of_kind (startOff := startOff) (endOff := endOff) hrel
    (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide)
    (by rw [hkind]; decide) (by rw [hkind]; decide)
  exact step_singleReloc_call26_addend
    (Entails.trans hctx (codeAtomRangeLoaded_word_singleReloc hstart hlt_end hrel hstand halign_atom))
    hkind hndef hw0 hsp hcap hok hcont

/-- `FrameX30` convenience wrapper around `step_range_call26_addend`. -/
theorem step_range_call26_addend_frameX30 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hlt_end : off < endOff := by decide)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .call26 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (atom.wordAtRange startOff endOff off) &&& 0xfc000000#32 = 0x94000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTargetAddend atom.id off r.target r.addend) ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post := by
  have hstand := isStandaloneRelocOffsetRange_of_kind (startOff := startOff) (endOff := endOff) hrel
    (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide)
    (by rw [hkind]; decide) (by rw [hkind]; decide)
  exact step_singleReloc_call26_addend_frameX30 hx30
    (Entails.trans hctx (codeAtomRangeLoaded_word_singleReloc hstart hlt_end hrel hstand halign_atom))
    hkind hndef hw0 hsp hcap hok hcont

/-- Close a relocated tail-call `B` (`.jump26`, arbitrary `r.addend`) inside `CodeAtomRangeLoaded`. -/
theorem tail_range_jump26_addend {onExit : ProcessOutcome → Prop}
    {ctx : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {r : RelocSite}
    {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hlt_end : off < endOff := by decide)
    (hrel : relocSiteAt atom.relocs off = some r)
    (hkind : r.kind = .jump26 := by decide)
    (hndef : pl.isUndefWeakTarget r.target = false := by decide)
    (hw0 : (atom.wordAtRange startOff endOff off) &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit (pl.callTargetAddend atom.id off r.target r.addend) ctx spec flavor) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
      (fun pc' => ⌜pc' = rb.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') := by
  have hstand := isStandaloneRelocOffsetRange_of_kind (startOff := startOff) (endOff := endOff) hrel
    (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide) (by rw [hkind]; decide)
    (by rw [hkind]; decide) (by rw [hkind]; decide)
  exact tail_singleReloc_jump26_addend
    (Entails.trans hctx (codeAtomRangeLoaded_word_singleReloc hstart hlt_end hrel hstand halign_atom))
    hkind hndef hw0 hsp hcap hok

/-- Step an indirect call `BLR Xn` inside `CodeAtomRangeLoaded`. -/
theorem step_range_blr {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {rn : Reg}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ endOff := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (atom.wordAtRange startOff endOff off) = some (.blr rn) := by decide)
    (htarget : rb.readReg64 rn = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
          spec.post { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
        spec.pre { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } ∗ R)
      post :=
  step_word_blr
    (Entails.trans hctx (codeAtomRangeLoaded_word_noReloc hstart hoff_align hoff_bound hnone halign_atom))
    hdec htarget hsp hcap hok hcont

/-- `FrameX30` convenience wrapper around `step_range_blr`. -/
theorem step_range_blr_frameX30 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {rn : Reg}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ endOff := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (atom.wordAtRange startOff endOff off) = some (.blr rn) := by decide)
    (htarget : rb.readReg64 rn = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post :=
  step_word_blr_frameX30 hx30
    (Entails.trans hctx (codeAtomRangeLoaded_word_noReloc hstart hoff_align hoff_bound hnone halign_atom))
    hdec htarget hsp hcap hok hcont

/-- Step a non-relocated intra-atom direct call `BL imm` inside `CodeAtomRangeLoaded`. -/
theorem step_range_bl_noReloc {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {imm : BitVec 64}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ endOff := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (atom.wordAtRange startOff endOff off) = some (.bl imm) := by decide)
    (htarget : (pl.atomAddr atom.id + BitVec.ofNat 64 off) + imm = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
          spec.post { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
        spec.pre { rb with x30 := (pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64 } ∗ R)
      post :=
  step_word_bl
    (Entails.trans hctx (codeAtomRangeLoaded_word_noReloc hstart hoff_align hoff_bound hnone halign_atom))
    hdec htarget hsp hcap hok hcont

/-- `FrameX30` convenience wrapper around `step_range_bl_noReloc`. -/
theorem step_range_bl_noReloc_frameX30 {onExit : ProcessOutcome → Prop}
    {ctx R : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {imm : BitVec 64}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ endOff := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (atom.wordAtRange startOff endOff off) = some (.bl imm) := by decide)
    (htarget : (pl.atomAddr atom.id + BitVec.ofNat 64 off) + imm = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit ((pl.atomAddr atom.id + BitVec.ofNat 64 off) + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post :=
  step_word_bl_frameX30 hx30
    (Entails.trans hctx (codeAtomRangeLoaded_word_noReloc hstart hoff_align hoff_bound hnone halign_atom))
    hdec htarget hsp hcap hok hcont

/-- Close an indirect tail-call `BR Xn` inside `CodeAtomRangeLoaded`. -/
theorem step_range_tail_br {onExit : ProcessOutcome → Prop}
    {ctx : SepProp} [SepPersistent ctx]
    {atom : CodeAtom} {pl : LinkPlacement} {startOff endOff off : Nat} {rn : Reg}
    {entry : BitVec 64} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    (hctx : ctx ⊢ CodeAtomRangeLoaded atom pl startOff endOff)
    (hstart : startOff ≤ off := by decide)
    (hoff_align : off % 4 = 0 := by decide)
    (hoff_bound : off + 4 ≤ endOff := by decide)
    (hnone : relocSiteAt atom.relocs off = none := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hdec : Arm64.decode (atom.wordAtRange startOff endOff off) = some (.br rn) := by decide)
    (htarget : rb.readReg64 rn = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    Reaches onExit (pl.atomAddr atom.id + BitVec.ofNat 64 off)
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
      (fun pc' => ⌜pc' = rb.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') :=
  step_word_tail_br
    (Entails.trans hctx (codeAtomRangeLoaded_word_noReloc hstart hoff_align hoff_bound hnone halign_atom))
    hdec htarget hsp hcap hok

end Carbon.ObjLink

namespace Carbon

export ObjLink (
  CodeAtomLoaded
  CodeAtomRangeLoaded
  CodeWordAt
  CodeSingleRelocAt
  CodeWordTree
  relocsSortedFrom
  dropRelocsLt
  noRelocAtHead
  verifyCodeWordTree
  RODataAtomLoaded
  GotSlotFrozen
  VeneerLoaded
  RWDataAtomInit
  BssDataAtomInit
  dataAtomRealizesSlice_unique
  codeAtomsEquivUnder
  roDataAtomLoaded_bounds
  roDataAtomLoaded_noRelocs
  roDataAtomLoaded_extract_slice
  roDataAtomLoaded_read_byte
  codeAtomLoaded_bounds
  codeAtomLoaded_word_noReloc
  isStandaloneRelocOffset
  isStandaloneRelocOffset_of_kind
  codeAtomLoaded_word_singleReloc
  codeAtomLoaded_word_singleReloc_of_notInPair
  codeAtomRangeLoaded_bounds
  codeAtomRangeLoaded_word_noReloc
  isStandaloneRelocOffsetRange_of_kind
  codeAtomRangeLoaded_word_singleReloc
  with_codeWordAt
  with_codeSingleRelocAt
  step_word_pure
  step_word_blr
  step_word_blr_frameX30
  step_word_tail_br
  step_singleReloc_adrp
  step_singleReloc_adrpNc
  step_singleReloc_adrpGot
  step_singleReloc_addLo12
  step_singleReloc_gotLdr
  step_singleReloc_call26
  step_singleReloc_call26_frameX30
  step_singleReloc_tail_jump26
  step_atom_pure_noReloc
  step_atom_adrpAdd
  step_atom_gotPair
  step_atom_tlsIePair
  step_atom_single_adrp
  step_atom_single_adrpNc
  step_atom_single_adrpGot
  step_atom_single_addLo12
  step_atom_single_gotLdr
  step_range_pure_noReloc
  step_range_adrpAdd
  step_range_gotPair
  step_range_tlsIePair
  step_range_single_adrp
  step_range_single_adrpNc
  step_range_single_adrpGot
  step_range_single_addLo12
  step_range_single_gotLdr
  veneerLoaded_abiCallOk
  veneerLoaded_abiCallOk_of_targetAlign
  step_atom_call26
  step_atom_call26_frameX30
  step_atom_tail_jump26
  step_atom_blr
  step_atom_blr_frameX30
  step_atom_tail_br
  step_range_call26
  step_range_call26_frameX30
  step_range_tail_jump26
  step_range_blr
  step_range_blr_frameX30
  step_range_tail_br
  rebindPlSym
  rebindPlAtom1
  maskDeadSyms
  noDeadSymTarget
  noDeadSymRelocs
  allSymCallRelocs
  codeAtomLoaded_rebindSym
  codeAtomLoaded_maskDeadSyms
  codeAtomRangeLoaded_maskDeadSyms
  roDataAtomLoaded_maskDeadSyms
  rwDataAtomInit_maskDeadSyms
  bssDataAtomInit_maskDeadSyms
  gotSlotFrozen_maskDeadSyms
  step_word_bl
  step_word_bl_frameX30
  step_singleReloc_call26_addend
  step_singleReloc_call26_addend_frameX30
  tail_singleReloc_jump26_addend
  step_atom_call26_addend
  step_atom_call26_addend_frameX30
  tail_atom_jump26_addend
  step_atom_bl_noReloc
  step_atom_bl_noReloc_frameX30
  step_range_call26_addend
  step_range_call26_addend_frameX30
  tail_range_jump26_addend
  step_range_bl_noReloc
  step_range_bl_noReloc_frameX30
)

end Carbon

end
