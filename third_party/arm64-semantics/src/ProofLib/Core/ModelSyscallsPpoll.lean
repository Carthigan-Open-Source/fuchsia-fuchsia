/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.ModelSyscalls
import ProofLib.Core.Model

/-!
# Raw `SYS_ppoll` (`73`) Step Soundness (`ProofLib.Core.ModelSyscallsPpoll`)

- **Layer / Role**: Internal engine syscall model (`ProofLib:Proof`, imported **privately** by
  `ProofLib.Logic.Core`).
- **Purpose**: Proves `RawStepAt4` soundness for `SYS_ppoll` (`73`) standard-descriptor validity
  probes (`nfds = 0` and `1 ≤ nfds ≤ 1024` over open `{0, 1, 2}` descriptors).
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon

open Arm64 Arm64.Process

local infixr:65 " ⊙ " => Iris.CMRA.op
private local instance : Std.Associative (α := MachineFrag) Iris.CMRA.op :=
  ⟨fun _ _ _ => Iris.CMRA.assoc.symm⟩
private local instance : Std.Commutative (α := MachineFrag) Iris.CMRA.op :=
  ⟨fun _ _ => Iris.CMRA.comm⟩

private theorem write8_read8_self {m : Memory} {addr : BitVec 64}
    (hperm : m.perm addr = some Perm.rw) (hnlf : m.isLazyFree addr = false) :
    m.write8 addr (m.read8 addr) = m := by
  apply Mem.ext; funext a
  simp only [Mem.write8]
  split
  · next heq =>
    subst heq
    simp only [Mem.perm, Mem.isLazyFree, Mem.read8] at hperm hnlf ⊢
    cases hc : m.cells a with
    | none => simp [hc] at hperm
    | some cb =>
      rcases cb with ⟨mp, b⟩
      cases mp with
      | none => simp [hc] at hperm
      | some pv =>
        rcases pv with ⟨p, v⟩
        simp only [hc] at hnlf ⊢
        cases v; simp only at hnlf; subst hnlf; rfl
  · rfl

private theorem writeBytes_noop_of_read8 {m : Memory} {base : BitVec 64} {pre : List (BitVec 8)}
    (h : ∀ (k : Nat) (hk : k < pre.length),
      m.perm (base + BitVec.ofNat 64 k) = some Perm.rw ∧
      m.isLazyFree (base + BitVec.ofNat 64 k) = false ∧
      m.read8 (base + BitVec.ofNat 64 k) = pre[k]'hk) :
    m.writeBytes base pre = m := by
  induction pre generalizing m base with
  | nil => rfl
  | cons b rest ih =>
    simp only [Mem.writeBytes]
    obtain ⟨hp0, hnlf0, hr0⟩ := h 0 (Nat.zero_lt_succ _)
    simp only [BitVec.add_zero, List.getElem_cons_zero] at hp0 hnlf0 hr0
    rw [← hr0, write8_read8_self hp0 hnlf0]
    apply ih
    intro k hk
    rw [add_one_add_ofNat64]
    obtain ⟨hpk, hnlfk, hrk⟩ := h (k + 1) (Nat.succ_lt_succ hk)
    exact ⟨hpk, hnlfk, by simpa using hrk⟩

private theorem write16_ppoll_entry_eq {m : Memory} {entry : BitVec 64}
    {b0 b1 b2 b3 b4 b5 : BitVec 8}
    (h : ∀ (k : Nat) (hk : k < 6),
      m.perm (entry + BitVec.ofNat 64 k) = some Perm.rw ∧
      m.isLazyFree (entry + BitVec.ofNat 64 k) = false ∧
      m.read8 (entry + BitVec.ofNat 64 k) = [b0, b1, b2, b3, b4, b5][k]'hk) :
    m.write16 (entry + 6#64) 0#16 = m.writeBytes entry [b0, b1, b2, b3, b4, b5, 0#8, 0#8] := by
  have hpre : m.writeBytes entry [b0, b1, b2, b3, b4, b5] = m := writeBytes_noop_of_read8 h
  have happ := writeBytes_append m entry [b0, b1, b2, b3, b4, b5] [0#8, 0#8]
  simp only [List.length_cons, List.length_nil] at happ
  change (m.writeBytes entry [b0, b1, b2, b3, b4, b5]).writeBytes (entry + 6#64) [0#8, 0#8] =
    m.writeBytes entry [b0, b1, b2, b3, b4, b5, 0#8, 0#8] at happ
  rw [hpre] at happ
  rw [write16_eq_writeBytes]
  have hle0 : leBytes16 0#16 = [0#8, 0#8] := rfl
  rw [hle0, happ]

private theorem evalPpollEntries_stdio_loop {fs : FsState} {m : Memory} {ufds : BitVec 64}
    (hfd0 : ∃ d0, fs.fds 0#64 = some d0 ∧ (d0.kind == .stdio || d0.kind == .localFile) = true)
    (hfd1 : ∃ d1, fs.fds 1#64 = some d1 ∧ (d1.kind == .stdio || d1.kind == .localFile) = true)
    (hfd2 : ∃ d2, fs.fds 2#64 = some d2 ∧ (d2.kind == .stdio || d2.kind == .localFile) = true)
    {rem idx count : Nat} {bs : List (BitVec 8)}
    (hnowrap : ufds.toNat + (idx + rem) * 8 ≤ 2 ^ 64)
    (hlen : bs.length = rem * 8)
    (hcells : ∀ (k : Nat) (hk : k < bs.length),
      m.perm (ufds + BitVec.ofNat 64 (idx * 8 + k)) = some Perm.rw ∧
      m.isLazyFree (ufds + BitVec.ofNat 64 (idx * 8 + k)) = false ∧
      m.read8 (ufds + BitVec.ofNat 64 (idx * 8 + k)) = bs[k]'hk)
    (hentries : ∀ j < rem,
      (word32OfBytesLE bs (j * 8) = 0#32 ∨
       word32OfBytesLE bs (j * 8) = 1#32 ∨
       word32OfBytesLE bs (j * 8) = 2#32) ∧
      word16OfBytesLE bs (j * 8 + 4) = 0#16) :
    evalPpollEntries fs m ufds rem idx count =
      some (m.writeBytes (ufds + BitVec.ofNat 64 (idx * 8)) (ppollClearRevents bs), count) := by
  induction rem generalizing m idx bs with
  | zero =>
    have hnil : bs = [] := List.eq_nil_of_length_eq_zero (by omega)
    subst hnil
    simp [evalPpollEntries, ppollClearRevents, Mem.writeBytes]
  | succ rem ih =>
    rcases bs with _ | ⟨b0, _ | ⟨b1, _ | ⟨b2, _ | ⟨b3, _ | ⟨b4, _ | ⟨b5, _ | ⟨b6, _ | ⟨b7, rest⟩⟩⟩⟩⟩⟩⟩⟩
    · simp only [List.length_nil] at hlen; omega
    · simp only [List.length_cons, List.length_nil] at hlen; omega
    · simp only [List.length_cons, List.length_nil] at hlen; omega
    · simp only [List.length_cons, List.length_nil] at hlen; omega
    · simp only [List.length_cons, List.length_nil] at hlen; omega
    · simp only [List.length_cons, List.length_nil] at hlen; omega
    · simp only [List.length_cons, List.length_nil] at hlen; omega
    · simp only [List.length_cons, List.length_nil] at hlen; omega
    have hlen_rest : rest.length = rem * 8 := by simp only [List.length_cons] at hlen; omega
    let entry := ufds + BitVec.ofNat 64 (idx * 8)
    have hcell_entry : ∀ (k : Nat) (hk : k < 8),
        m.perm (entry + BitVec.ofNat 64 k) = some Perm.rw ∧
        m.isLazyFree (entry + BitVec.ofNat 64 k) = false ∧
        m.read8 (entry + BitVec.ofNat 64 k) =
          (b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: rest)[k]'(by simp; omega) := by
      intro k hk
      rw [bv_add_ofNat_add_local]
      exact hcells k (by simp; omega)
    have hr8_8 : ∀ (k : Nat) (hk : k < 8),
        m.read8 (entry + BitVec.ofNat 64 k) = [b0, b1, b2, b3, b4, b5, b6, b7][k]'hk := by
      intro k hk
      match k, hk with
      | 0, _ | 1, _ | 2, _ | 3, _ | 4, _ | 5, _ | 6, _ | 7, _ =>
        exact (hcell_entry _ (by omega)).2.2
    have hr32 : m.read32 entry =
        word32OfBytesLE (b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: rest) 0 := by
      have h1 := mem_read32_at_local m entry [b0, b1, b2, b3, b4, b5, b6, b7] hr8_8 (off := 0) (by simp)
      simpa [word32OfBytesLE] using h1
    have hr16 : m.read16 (entry + 4#64) =
        word16OfBytesLE (b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: rest) 4 := by
      have h1 := mem_read16_at_local m entry [b0, b1, b2, b3, b4, b5, b6, b7] hr8_8 (off := 4) (by simp)
      simpa [word16OfBytesLE] using h1
    obtain ⟨hfd_v, hev_v⟩ := hentries 0 (Nat.zero_lt_succ _)
    simp only [Nat.zero_mul, Nat.zero_add] at hfd_v hev_v
    have hw16 : m.write16 (entry + 6#64) 0#16 = m.writeBytes entry [b0, b1, b2, b3, b4, b5, 0#8, 0#8] := by
      apply write16_ppoll_entry_eq
      intro k hk
      match k, hk with
      | 0, _ => exact hcell_entry 0 (by decide)
      | 1, _ => exact hcell_entry 1 (by decide)
      | 2, _ => exact hcell_entry 2 (by decide)
      | 3, _ => exact hcell_entry 3 (by decide)
      | 4, _ => exact hcell_entry 4 (by decide)
      | 5, _ => exact hcell_entry 5 (by decide)
    have hstep1 : evalPpollEntries fs m ufds (rem + 1) idx count =
        evalPpollEntries fs (m.writeBytes entry [b0, b1, b2, b3, b4, b5, 0#8, 0#8])
          ufds rem (idx + 1) count := by
      simp only [evalPpollEntries]
      change (let fd := m.read32 entry
        let events := m.read16 (entry + 4#64)
        if (fd != 0#32 && fd != 1#32 && fd != 2#32) || events != 0#16 then none
        else match fs.fds (fd.zeroExtend 64) with
          | none => _
          | some desc =>
            if desc.kind == .stdio || desc.kind == .localFile then
              evalPpollEntries fs (m.write16 (entry + 6#64) 0#16) ufds rem (idx + 1) count
            else none) = _
      rw [hr32, hr16, hev_v, hw16]
      rcases hfd_v with h0 | h1 | h2
      · obtain ⟨d0, hd0, hk0⟩ := hfd0
        rw [h0]; simp [hd0, hk0]
      · obtain ⟨d1, hd1, hk1⟩ := hfd1
        rw [h1]; simp [hd1, hk1]
      · obtain ⟨d2, hd2, hk2⟩ := hfd2
        rw [h2]; simp [hd2, hk2]
    rw [hstep1]
    let m1 := m.writeBytes entry [b0, b1, b2, b3, b4, b5, 0#8, 0#8]
    have hih := ih (m := m1) (idx := idx + 1) (bs := rest)
      (by omega) hlen_rest ?_ ?_
    · rw [hih]
      have hwb : m1.writeBytes (ufds + BitVec.ofNat 64 ((idx + 1) * 8)) (ppollClearRevents rest) =
          m.writeBytes (ufds + BitVec.ofNat 64 (idx * 8))
            (ppollClearRevents (b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: rest)) := by
        have hidx_step : ufds + BitVec.ofNat 64 ((idx + 1) * 8) =
            entry + BitVec.ofNat 64 ([b0, b1, b2, b3, b4, b5, 0#8, 0#8] : List (BitVec 8)).length := by
          dsimp only [entry]
          rw [bv_add_ofNat_add_local]
          congr 2; simp; omega
        rw [hidx_step]
        exact writeBytes_append m entry [b0, b1, b2, b3, b4, b5, 0#8, 0#8] (ppollClearRevents rest)
      rw [hwb]
    · intro k hk
      let a := ufds + BitVec.ofNat 64 ((idx + 1) * 8 + k)
      have ha_sub : (a - entry).toNat = 8 + k := by
        have hdiff : a - entry = BitVec.ofNat 64 (8 + k) := by
          dsimp only [a, entry]
          have hsum : (idx + 1) * 8 + k = idx * 8 + (8 + k) := by omega
          rw [hsum, ← bv_add_ofNat_add_local, BitVec.add_comm entry, BitVec.add_sub_cancel]
        rw [hdiff, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
      have hpw := writeBytes_pointwise m entry [b0, b1, b2, b3, b4, b5, 0#8, 0#8] (by simp) a
      have hnlt : ¬ (a - entry).toNat < ([b0, b1, b2, b3, b4, b5, 0#8, 0#8] : List (BitVec 8)).length := by
        rw [ha_sub]; simp
      simp only [hnlt, ↓reduceDIte] at hpw
      have hcells_eq : m1.cells a = m.cells a := hpw
      have hp_eq : m1.perm a = m.perm a := by simp [Mem.perm, hcells_eq]
      have hnlf_eq : m1.isLazyFree a = m.isLazyFree a := by simp [Mem.isLazyFree, hcells_eq]
      have hr8_eq : m1.read8 a = m.read8 a := by simp [Mem.read8, hcells_eq]
      have hidx_eq : (idx + 1) * 8 + k = idx * 8 + (k + 8) := by omega
      obtain ⟨hp, hnlf, hr⟩ := hcells (k + 8) (by simp only [List.length_cons] at hlen ⊢; omega)
      rw [← hidx_eq] at hp hnlf hr
      exact ⟨hp_eq.trans hp, hnlf_eq.trans hnlf, hr8_eq.trans hr⟩
    · intro j hj
      obtain ⟨hfd_j, hev_j⟩ := hentries (j + 1) (Nat.succ_lt_succ hj)
      have hw32 : word32OfBytesLE (b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: rest) ((j + 1) * 8) =
          word32OfBytesLE rest (j * 8) := by
        have h1 : (j + 1) * 8 = j * 8 + 8 := by omega
        simp only [word32OfBytesLE, h1]; rfl
      have hw16' : word16OfBytesLE (b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: b6 :: b7 :: rest) ((j + 1) * 8 + 4) =
          word16OfBytesLE rest (j * 8 + 4) := by
        have h1 : (j + 1) * 8 + 4 = (j * 8 + 4) + 8 := by omega
        simp only [word16OfBytesLE, h1]; rfl
      rw [hw32] at hfd_j; rw [hw16'] at hev_j
      exact ⟨hfd_j, hev_j⟩

private theorem fd0_of_fragStdin {s : State} {rem : List (BitVec 8)} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragStdin rem • bf)) :
    ∃ d0, s.fs.fds 0#64 = some d0 ∧ (d0.kind == .stdio || d0.kind == .localFile) = true := by
  have hr : MachineRelProp s (fragStdin rem) := machineRelProp_mono hrel ⟨bf, rfl⟩
  obtain ⟨pos, hfd0, _⟩ := hr.2.2.2.2.2.2.2.2.2.1
  exact ⟨stdioStdinFd pos, hfd0, rfl⟩

private theorem fd_of_fragFdOwn {s : State} {fd : BitVec 64} {dq : Iris.DFrac} {e : FdEntry}
    {bf : MachineFrag}
    (hne0 : fd ≠ 0#64)
    (hkind : e.kind = .stdio ∨ e.kind = .localFile)
    (hrel : MachineRelProp s (fragFdOwn fd dq e • bf)) :
    ∃ d, s.fs.fds fd = some d ∧ (d.kind == .stdio || d.kind == .localFile) = true := by
  have hr : MachineRelProp s (fragFdOwn fd dq e) := machineRelProp_mono hrel ⟨bf, rfl⟩
  have hbeq0 : (fd == 0#64) = false := beq_eq_false_iff_ne.mpr hne0
  have hlookup : (fragFdOwn fd dq e).fds fd = some (dq, Iris.toAgree (DiscreteVal.mk e)) := by
    simp [fragFdOwn, hbeq0]
  obtain ⟨_, _, entry, hag, hsfd⟩ := hr.2.2.2.2.2.2.2.1 fd _ hlookup
  have heq : (⟨e⟩ : DiscreteVal FdEntry) = ⟨entry⟩ :=
    Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hag)
  cases heq
  refine ⟨e, hsfd, ?_⟩
  rcases hkind with hk | hk <;> (rw [hk]; decide)

theorem ptsTo_full_cells_of_rel {s : State} {addr : BitVec 64} {bs : List (BitVec 8)}
    {bf : MachineFrag}
    (hlen : bs.length ≤ 2 ^ 64)
    (hrel : MachineRelProp s (fragPtsTo addr (.own 1) bs • bf)) :
    (∀ (k : Nat) (hk : k < bs.length),
      s.mem.perm (addr + BitVec.ofNat 64 k) = some Perm.rw ∧
      s.mem.isLazyFree (addr + BitVec.ofNat 64 k) = false ∧
      s.mem.read8 (addr + BitVec.ofNat 64 k) = bs[k]'hk) ∧
    s.mem.canWrite addr bs.length = true ∧
    MachineRelProp s (fragPtsToUninit addr bs.length • bf) := by
  have hcells : ∀ (k : Nat) (hk : k < bs.length),
      s.mem.perm (addr + BitVec.ofNat 64 k) = some Perm.rw ∧
      s.mem.isLazyFree (addr + BitVec.ofNat 64 k) = false ∧
      s.mem.read8 (addr + BitVec.ofNat 64 k) = bs[k]'hk := by
    have hr : MachineRelProp s (fragPtsTo addr (.own 1) bs) := machineRelProp_mono hrel ⟨bf, rfl⟩
    intro k hk
    let a := addr + BitVec.ofNat 64 k
    have hsub : (a - addr).toNat = k := by
      have hd : a - addr = BitVec.ofNat 64 k := by
        dsimp only [a]; rw [BitVec.add_comm addr, BitVec.add_sub_cancel]
      rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    have hlt : (a - addr).toNat < bs.length := by omega
    have hda : (fragPtsTo addr (.own 1) bs).dataMem a =
        some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk (bs[(a - addr).toNat]'hlt)))) := by
      simp only [fragPtsTo, hlen, hlt, ↓reduceIte, ↓reduceDIte]
    obtain ⟨_, b, hb, hnlf, hr8, hperm⟩ := hr.2.2.1 a _ hda
    have heq : (⟨bs[(a - addr).toNat]'hlt⟩ : DiscreteVal (BitVec 8)) = ⟨b⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hb)
    cases heq
    refine ⟨hperm, hnlf, ?_⟩
    rw [hr8]; simp [hsub]
  have hrel_u : MachineRelProp s (fragPtsToUninit addr bs.length • bf) := by
    rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin,
                      hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, hor, hoi⟩
    refine ⟨hregs, htpidr, ?_, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin,
            hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, hor, hoi⟩
    intro a c hc
    change ((fragPtsToUninit addr bs.length).dataMem a) • (bf.dataMem a) = some c at hc
    by_cases hidx : (a - addr).toNat < bs.length
    · let b := bs[(a - addr).toNat]'hidx
      have hfrag_q : (fragPtsTo addr (.own 1) bs).dataMem a =
          some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk b))) := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte, b]
      have hcell : ∀ c0,
          Iris.CMRA.op (some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk b)) : DataCellUR))
            (bf.dataMem a) = some c0 → DataCellRel s.mem a c0 := by
        intro c0 hc0
        apply hdata a c0
        change (fragPtsTo addr (.own 1) bs).dataMem a • bf.dataMem a = some c0
        rw [hfrag_q]; exact hc0
      obtain ⟨hbfa, hperm, hnlf, _⟩ := dataCellRel_op_own_one_frame_none hcell
      have hfrag_u : (fragPtsToUninit addr bs.length).dataMem a =
          some (.inl (.excl (DiscreteVal.mk .uninit))) := by
        simp only [fragPtsToUninit, hlen, hidx, ↓reduceIte]
      rw [hfrag_u, hbfa] at hc
      injection hc with hc_eq; subst hc_eq
      exact ⟨hperm, hnlf⟩
    · have hfrag_u : (fragPtsToUninit addr bs.length).dataMem a = none := by
        simp only [fragPtsToUninit, hlen, hidx, ↓reduceIte]
      have hfrag_q : (fragPtsTo addr (.own 1) bs).dataMem a = none := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte]
      apply hdata a c
      change (fragPtsTo addr (.own 1) bs).dataMem a • bf.dataMem a = some c
      rw [hfrag_q]; rw [hfrag_u] at hc; exact hc
  obtain ⟨_, hcw⟩ := canWrite_of_fragPtsToUninit hrel_u
  exact ⟨hcells, hcw, hrel_u⟩

private theorem allPpollReventsWritable_of_canWrite {m : Memory} {ufds : BitVec 64} {nfds : Nat}
    (hcw : m.canWrite ufds (nfds * 8) = true) :
    allPpollReventsWritable m ufds nfds = true := by
  unfold allPpollReventsWritable
  rw [List.all_eq_true]
  intro i hi
  rw [List.mem_range] at hi
  have h6 : ((m.perm (ufds + BitVec.ofNat 64 (i * 8 + 6))).w &&
      !(m.perm (ufds + BitVec.ofNat 64 (i * 8 + 6))).x) = true :=
    allPerm_at_offset_world hcw (by omega)
  have h7 : ((m.perm (ufds + BitVec.ofNat 64 (i * 8 + 7))).w &&
      !(m.perm (ufds + BitVec.ofNat 64 (i * 8 + 7))).x) = true :=
    allPerm_at_offset_world hcw (by omega)
  have hstep : ufds + BitVec.ofNat 64 (i * 8 + 6) + 1#64 = ufds + BitVec.ofNat 64 (i * 8 + 7) :=
    bv_add_ofNat_add_local ufds (i * 8 + 6) 1
  simp [Mem.canWrite, Mem.allPerm, hstep, h6, h7]

/-- `SYS_ppoll` (`73`) with `nfds = 0`, zero 16-byte `timespec` at `tsp ≠ 0`, and `sigmask = 0`. -/
theorem step_sys_ppoll_zero_raw {pc : BitVec 64} {rb : MachineRegs}
    {dqTsp : Iris.DFrac} {tspBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_PPOLL)
    (hnfds0 : (rb.x1.truncate 32).toNat = 0)
    (htsp_ne : rb.x2 ≠ 0#64)
    (htsp_nowrap : rb.x2.toNat + 16 ≤ 2 ^ 64)
    (htsp_len : tspBs.length = 16)
    (htsp_sec : word64OfBytesLE tspBs 0 = 0#64)
    (htsp_nsec : word64OfBytesLE tspBs 8 = 0#64)
    (hsigmask : rb.x3 = 0#64)
    (hufds_va : rb.x0.toNat ≤ USER_VA_LIMIT := by omega) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo rb.x2 dqTsp tspBs))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragPtsTo rb.x2 dqTsp tspBs)) := by
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragPtsTo rb.x2 dqTsp tspBs)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragPtsTo rb.x2 dqTsp tspBs) hrel_b
  obtain ⟨_, hcrTsp, _, hr8Tsp⟩ :=
    canRead_and_readBytes_of_fragPtsTo (addr := rb.x2) (dq := dqTsp) (bs := tspBs)
      (bf := fragRegs rb) (rel_perm (by ac_rfl) hrel_b)
  have hallRTsp : s.mem.allPerm (·.r) rb.x2 16 = true := by
    rw [htsp_len] at hcrTsp; exact (Bool.and_eq_true _ _).mp hcrTsp |>.1
  have hcr16 : s.mem.canRead rb.x2 16 = true := by rwa [← htsp_len]
  have hrSec : s.mem.read64 rb.x2 = 0#64 := by
    have h := mem_read64_at_local s.mem rb.x2 tspBs hr8Tsp (off := 0) (by omega)
    simpa [htsp_sec] using h
  have hrNsec : s.mem.read64 (rb.x2 + 8#64) = 0#64 := by
    have h := mem_read64_at_local s.mem rb.x2 tspBs hr8Tsp (off := 8) (by omega)
    simpa [htsp_nsec] using h
  have hstd : Syscall.standard s = (s.writeReg64 Reg.x0 0#64).advancePC := by
    have hd : Syscall.standard s = execPpoll s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execPpoll s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]
    unfold execPpoll
    rw [readReg64_x0 hrb, readReg32_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, readReg64_x4 hrb,
        hnfds0, hsigmask]
    dsimp only
    rw [hrSec, hrNsec]
    have htsp_beq : (rb.x2 == 0#64) = false := beq_eq_false_iff_ne.mpr htsp_ne
    have hnmax : ¬ (0 > FsState.maxOpenFds) := by decide
    have htv0 : ((0#64 : BitVec 64).slt 0#64 || (0#64 : BitVec 64).slt 0#64 ||
        !decide ((0#64 : BitVec 64).toNat < 1000000000)) = false := by decide
    rw [htv0]
    simp only [htsp_beq, Bool.false_eq_true, ↓reduceIte, htsp_nowrap, decide_true, Bool.not_true,
      hallRTsp, Bool.or_false, hcr16, bne_self_eq_false, Bool.false_and, hnmax, beq_self_eq_true,
      hufds_va]
  have heval : Program.pureMem.evalInst (.system false 0#16) s =
      (s.writeReg64 Reg.x0 0#64).advancePC := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only
  rw [heval]
  refine ⟨hrun, by simp [CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragPtsTo rb.x2 dqTsp tspBs,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hrel' : MachineRelProp s (fragRegs rb ⊙ fragPtsTo rb.x2 dqTsp tspBs ⊙ bf) :=
    rel_perm (by ac_rfl) hrel
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragPtsTo rb.x2 dqTsp tspBs) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragPtsTo rb.x2 dqTsp tspBs ⊙ bf by ac_rfl]
  exact upd_regs hrel'
    (by rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_ppoll` (`73`) probing `nfds` (`1 ≤ nfds ≤ 1024`) open standard descriptors `{0, 1, 2}`
    with `events = 0`, zero 16-byte `timespec` at `tsp ≠ 0`, and `sigmask = 0`: clears every entry's
    `revents` to `0#16` (`ppollClearRevents ufdsBs`) and returns `x0 = 0#64`. -/
theorem step_sys_ppoll_stdio_raw {pc : BitVec 64} {rb : MachineRegs}
    {ufdsBs tspBs rem : List (BitVec 8)}
    {dqTsp dq1 dq2 : Iris.DFrac} {e1 e2 : FdEntry}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_PPOLL)
    (hnfds_pos : 0 < (rb.x1.truncate 32).toNat)
    (hnfds_max : (rb.x1.truncate 32).toNat ≤ FsState.maxOpenFds)
    (hufds_nowrap : rb.x0.toNat + (rb.x1.truncate 32).toNat * 8 ≤ 2 ^ 64)
    (hufds_valid : ValidPpollStdioBuf (rb.x1.truncate 32).toNat ufdsBs)
    (htsp_ne : rb.x2 ≠ 0#64)
    (htsp_nowrap : rb.x2.toNat + 16 ≤ 2 ^ 64)
    (htsp_len : tspBs.length = 16)
    (htsp_sec : word64OfBytesLE tspBs 0 = 0#64)
    (htsp_nsec : word64OfBytesLE tspBs 8 = 0#64)
    (hsigmask : rb.x3 = 0#64)
    (he1 : e1.kind = .stdio ∨ e1.kind = .localFile)
    (he2 : e2.kind = .stdio ∨ e2.kind = .localFile) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗
            ownFrag (fragPtsTo rb.x0 (.own 1) ufdsBs) ∗
            ownFrag (fragPtsTo rb.x2 dqTsp tspBs) ∗
            ownFrag (fragStdin rem) ∗
            ownFrag (fragFdOwn 1#64 dq1 e1) ∗
            ownFrag (fragFdOwn 2#64 dq2 e2))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragPtsTo rb.x0 (.own 1) (ppollClearRevents ufdsBs)) ∗
            ownFrag (fragPtsTo rb.x2 dqTsp tspBs) ∗
            ownFrag (fragStdin rem) ∗
            ownFrag (fragFdOwn 1#64 dq1 e1) ∗
            ownFrag (fragFdOwn 2#64 dq2 e2)) := by
  let restF := fragPtsTo rb.x2 dqTsp tspBs ⊙ fragStdin rem ⊙
    fragFdOwn 1#64 dq1 e1 ⊙ fragFdOwn 2#64 dq2 e2
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) ufdsBs ⊙ restF)
    halign decode_svc0Word (by dsimp only [restF]; simp only [ownFrag_op]; exact .rfl)
    fun s hrun hpc hrel_b => ?_
  let nfds := (rb.x1.truncate 32).toNat
  have hrb := regs_of_fragRegs (bf := fragPtsTo rb.x0 (.own 1) ufdsBs ⊙ restF) hrel_b
  obtain ⟨hufds_len, hufds_entries⟩ := hufds_valid
  have hlen_le64 : ufdsBs.length ≤ 2 ^ 64 := by omega
  obtain ⟨_, hcrUfds, _, _⟩ :=
    canRead_and_readBytes_of_fragPtsTo (addr := rb.x0) (dq := .own 1) (bs := ufdsBs)
      (bf := fragRegs rb ⊙ restF) (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨hcellsUfds, hcwUfds, _⟩ :=
    ptsTo_full_cells_of_rel hlen_le64 (bf := fragRegs rb ⊙ restF) (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcrTsp, _, hr8Tsp⟩ :=
    canRead_and_readBytes_of_fragPtsTo (addr := rb.x2) (dq := dqTsp) (bs := tspBs)
      (bf := fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) ufdsBs ⊙ fragStdin rem ⊙
        fragFdOwn 1#64 dq1 e1 ⊙ fragFdOwn 2#64 dq2 e2)
      (by dsimp only [restF] at hrel_b; exact rel_perm (by ac_rfl) hrel_b)
  have hfd0 := fd0_of_fragStdin
    (bf := fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) ufdsBs ⊙ fragPtsTo rb.x2 dqTsp tspBs ⊙
      fragFdOwn 1#64 dq1 e1 ⊙ fragFdOwn 2#64 dq2 e2)
    (by dsimp only [restF] at hrel_b; exact rel_perm (by ac_rfl) hrel_b)
  have hfd1 := fd_of_fragFdOwn (by decide : (1#64 : BitVec 64) ≠ 0#64) he1
    (bf := fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) ufdsBs ⊙ fragPtsTo rb.x2 dqTsp tspBs ⊙
      fragStdin rem ⊙ fragFdOwn 2#64 dq2 e2)
    (by dsimp only [restF] at hrel_b; exact rel_perm (by ac_rfl) hrel_b)
  have hfd2 := fd_of_fragFdOwn (by decide : (2#64 : BitVec 64) ≠ 0#64) he2
    (bf := fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) ufdsBs ⊙ fragPtsTo rb.x2 dqTsp tspBs ⊙
      fragStdin rem ⊙ fragFdOwn 1#64 dq1 e1)
    (by dsimp only [restF] at hrel_b; exact rel_perm (by ac_rfl) hrel_b)
  have hallRTsp : s.mem.allPerm (·.r) rb.x2 16 = true := by
    rw [htsp_len] at hcrTsp; exact (Bool.and_eq_true _ _).mp hcrTsp |>.1
  have hcr16 : s.mem.canRead rb.x2 16 = true := by rwa [← htsp_len]
  have hallRUfds : s.mem.allPerm (·.r) rb.x0 (nfds * 8) = true := by
    rw [hufds_len] at hcrUfds; exact (Bool.and_eq_true _ _).mp hcrUfds |>.1
  have hcrUfds' : s.mem.canRead rb.x0 (nfds * 8) = true := by rwa [← hufds_len]
  have hcwUfds' : s.mem.canWrite rb.x0 (nfds * 8) = true := by rwa [← hufds_len]
  have hrSec : s.mem.read64 rb.x2 = 0#64 := by
    have h := mem_read64_at_local s.mem rb.x2 tspBs hr8Tsp (off := 0) (by omega)
    simpa [htsp_sec] using h
  have hrNsec : s.mem.read64 (rb.x2 + 8#64) = 0#64 := by
    have h := mem_read64_at_local s.mem rb.x2 tspBs hr8Tsp (off := 8) (by omega)
    simpa [htsp_nsec] using h
  have heval_entries :
      evalPpollEntries s.fs s.mem rb.x0 nfds 0 0 =
        some (s.mem.writeBytes rb.x0 (ppollClearRevents ufdsBs), 0) := by
    have hloop := evalPpollEntries_stdio_loop hfd0 hfd1 hfd2 (rem := nfds) (idx := 0) (count := 0)
      (bs := ufdsBs) (by simpa [nfds] using hufds_nowrap) hufds_len
      (fun k hk => by simpa using hcellsUfds k hk) hufds_entries
    simpa using hloop
  let newBs := ppollClearRevents ufdsBs
  let sOut := ((s.setMem (s.mem.writeBytes rb.x0 newBs)).writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execPpoll s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execPpoll s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]
    unfold execPpoll
    rw [readReg64_x0 hrb, readReg32_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, readReg64_x4 hrb,
        hsigmask]
    dsimp only
    rw [hrSec, hrNsec, heval_entries]
    have htsp_beq : (rb.x2 == 0#64) = false := beq_eq_false_iff_ne.mpr htsp_ne
    have hnmax : ¬ (nfds > FsState.maxOpenFds) := by dsimp only [nfds]; omega
    have hnfds_beq : (nfds == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; dsimp only [nfds] at this; omega
    dsimp only [nfds] at hnmax hnfds_beq hallRUfds hcrUfds' hcwUfds'
    have hrevW : allPpollReventsWritable s.mem rb.x0 (rb.x1.truncate 32).toNat = true :=
      allPpollReventsWritable_of_canWrite hcwUfds'
    have htv0 : ((0#64 : BitVec 64).slt 0#64 || (0#64 : BitVec 64).slt 0#64 ||
        !decide ((0#64 : BitVec 64).toNat < 1000000000)) = false := by decide
    rw [htv0]
    simp only [htsp_beq, Bool.false_eq_true, ↓reduceIte, htsp_nowrap, decide_true, Bool.not_true,
      hallRTsp, Bool.or_false, hcr16, bne_self_eq_false, Bool.false_and, hnmax,
      hnfds_beq, hufds_nowrap, hallRUfds, hcrUfds', hrevW, sOut, newBs]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact writeBytes_preserves_frozen
        (by dsimp only [newBs]; rw [length_ppollClearRevents, hufds_len]; exact hcwUfds') a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only
  rw [heval]
  refine ⟨hrun, by simp [sOut, CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragPtsTo rb.x0 (.own 1) newBs ⊙ restF,
    fun bf hrel => ?_, by dsimp only [restF, newBs]; simp only [ownFrag_op]; exact .rfl⟩
  have hrel_perm : MachineRelProp s
      (fragPtsTo rb.x0 (.own 1) ufdsBs ⊙ (fragRegs rb ⊙ restF ⊙ bf)) := rel_perm (by ac_rfl) hrel
  obtain ⟨_, _, hrel_u⟩ := ptsTo_full_cells_of_rel hlen_le64 hrel_perm
  have hlen_new : newBs.length = ufdsBs.length := length_ppollClearRevents ufdsBs
  rw [← hlen_new] at hrel_u
  have hmem_upd := machineRelProp_setMem_writeBytes_uninit hrel_u
  have hmem_upd' : MachineRelProp (s.setMem (s.mem.writeBytes rb.x0 newBs))
      (fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) newBs ⊙ restF ⊙ bf) := rel_perm (by ac_rfl) hmem_upd
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragPtsTo rb.x0 (.own 1) newBs ⊙ restF) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragPtsTo rb.x0 (.own 1) newBs ⊙ restF ⊙ bf by ac_rfl]
  exact upd_regs hmem_upd'
    (by dsimp only [sOut]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
            MachineRegs.ofState_setMem, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

end Carbon
