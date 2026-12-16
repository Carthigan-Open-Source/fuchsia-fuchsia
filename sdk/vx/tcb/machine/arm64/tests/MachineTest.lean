/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Proofs, non-wrapping memory-permission invariants, and instruction-fetch
vectors for `//sdk/vx/tcb/machine/arm64:machine` (`Sdk.Vx.Tcb.Machine.Arm64`).
-/
import sdk.vx.tcb.machine.arm64.Machine

namespace Sdk.Vx.Tcb.Machine.Arm64.Tests

open Sdk.Vx.Tcb.Machine.Arm64

/-! ## Pure Architectural Type Instantiations -/

theorem cpu_eq_unit_ext : Cpu = _root_.Arm64.CpuState Unit Unit := rfl
theorem mem_eq_unit_ext : Mem = _root_.Arm64.Mem Unit := rfl
theorem program_eq_unit_ext : Program = _root_.Arm64.CpuProgram Unit Unit := rfl
theorem perm_eq_arm64_perm : Perm = _root_.Arm64.Perm := rfl

/-! ## Fuchsia AArch64 ABI Policy (`VX_ABI`) -/

theorem vx_abi_reserves_x18_and_preserves_tpidr :
    VX_ABI.x18 = .reserved ∧
    VX_ABI.tpidr = .preserved ∧
    VX_ABI ≠ Specs.Dsl.AbiPolicy.sysv ∧
    VX_ABI ≠ Specs.Dsl.AbiPolicy.fixedX18 := by
  decide

theorem vx_abi_preserved_iff (s0 sf : Cpu) :
    Specs.Dsl.AbiPolicyPreserved VX_ABI s0 sf ↔
      sf.readReg64 (.gpr 18#5) = s0.readReg64 (.gpr 18#5) ∧
      sf.tpidrEl0 = s0.tpidrEl0 :=
  Iff.rfl

theorem calling_convention_preserved_with_vx_abi_iff (s0 sf : Cpu) :
    Specs.Dsl.CallingConventionPreservedWith VX_ABI s0 sf ↔
      Specs.Dsl.CallingConventionPreserved s0 sf ∧
      sf.readReg64 (.gpr 18#5) = s0.readReg64 (.gpr 18#5) ∧
      sf.tpidrEl0 = s0.tpidrEl0 :=
  Iff.rfl

/-! ## Non-Wrapping Memory Permission Predicates (`Mem.RO`, `Mem.RW`) -/

theorem perm_ro_and_rw_bits :
    _root_.Arm64.Perm.ro = ⟨true, false, false⟩ ∧
    _root_.Arm64.Perm.rw = ⟨true, true, false⟩ ∧
    _root_.Arm64.Perm.ro ≠ _root_.Arm64.Perm.rw := by
  decide

theorem mem_ro_empty_range (m : Mem) (base : BitVec 64) : Mem.RO m base 0 :=
  ⟨by have := base.isLt; omega, fun _ ha => by omega⟩

theorem mem_rw_empty_range (m : Mem) (base : BitVec 64) : Mem.RW m base 0 :=
  ⟨by have := base.isLt; omega, fun _ ha => by omega⟩

/-- Any range wrapping past `2 ^ 64` is rejected for every `m : Mem` (even if every byte is `Perm.ro`). -/
theorem mem_ro_rejects_wrapping_range (m : Mem) :
    ¬Mem.RO m 0xFFFFFFFFFFFFFFFC#64 8 := by
  rintro ⟨hbound, _⟩
  simp at hbound

/-- Any range wrapping past `2 ^ 64` is rejected for every `m : Mem` (even if every byte is `Perm.rw`). -/
theorem mem_rw_rejects_wrapping_range (m : Mem) :
    ¬Mem.RW m 0xFFFFFFFFFFFFFFFC#64 8 := by
  rintro ⟨hbound, _⟩
  simp at hbound

theorem mem_ro_rejects_oversized_len (m : Mem) (base : BitVec 64) :
    ¬Mem.RO m base (2 ^ 64 + 1) := by
  rintro ⟨hbound, _⟩
  omega

private theorem sub_toNat_lt_iff {base a : BitVec 64} {len : Nat}
    (hnoWrap : base.toNat + len ≤ 2 ^ 64) :
    (a - base).toNat < len ↔ base.toNat ≤ a.toNat ∧ a.toNat < base.toNat + len := by
  have ha := a.isLt
  have hb := base.isLt
  rw [BitVec.toNat_sub]
  by_cases hge : base.toNat ≤ a.toNat
  · have heq : (2 ^ 64 - base.toNat + a.toNat) % 2 ^ 64 = a.toNat - base.toNat := by
      have : 2 ^ 64 - base.toNat + a.toNat = 2 ^ 64 + (a.toNat - base.toNat) := by omega
      rw [this, Nat.add_mod_left, Nat.mod_eq_of_lt (by omega)]
    rw [heq]
    omega
  · have hlt : 2 ^ 64 - base.toNat + a.toNat < 2 ^ 64 := by omega
    rw [Nat.mod_eq_of_lt hlt]
    omega

/-- `Mem.RO` is equivalent to non-wrapping arithmetic interval `[base.toNat, base.toNat + len)`. -/
theorem mem_ro_iff_nonwrapping_interval (m : Mem) (base : BitVec 64) (len : Nat) :
    Mem.RO m base len ↔
      base.toNat + len ≤ 2 ^ 64 ∧
      ∀ a : BitVec 64, base.toNat ≤ a.toNat → a.toNat < base.toNat + len →
        m.perm a = some _root_.Arm64.Perm.ro := by
  constructor
  · rintro ⟨hnoWrap, hperm⟩
    refine ⟨hnoWrap, fun a hlo hhi => hperm a ((sub_toNat_lt_iff hnoWrap).mpr ⟨hlo, hhi⟩)⟩
  · rintro ⟨hnoWrap, hperm⟩
    refine ⟨hnoWrap, fun a hlt => ?_⟩
    obtain ⟨hlo, hhi⟩ := (sub_toNat_lt_iff hnoWrap).mp hlt
    exact hperm a hlo hhi

/-- `Mem.RW` is equivalent to non-wrapping arithmetic interval `[base.toNat, base.toNat + len)`. -/
theorem mem_rw_iff_nonwrapping_interval (m : Mem) (base : BitVec 64) (len : Nat) :
    Mem.RW m base len ↔
      base.toNat + len ≤ 2 ^ 64 ∧
      ∀ a : BitVec 64, base.toNat ≤ a.toNat → a.toNat < base.toNat + len →
        m.perm a = some _root_.Arm64.Perm.rw := by
  constructor
  · rintro ⟨hnoWrap, hperm⟩
    refine ⟨hnoWrap, fun a hlo hhi => hperm a ((sub_toNat_lt_iff hnoWrap).mpr ⟨hlo, hhi⟩)⟩
  · rintro ⟨hnoWrap, hperm⟩
    refine ⟨hnoWrap, fun a hlt => ?_⟩
    obtain ⟨hlo, hhi⟩ := (sub_toNat_lt_iff hnoWrap).mp hlt
    exact hperm a hlo hhi

theorem mem_ro_not_empty_mem (base : BitVec 64) {len : Nat} (hlen : 0 < len) :
    ¬Mem.RO _root_.Arm64.Mem.empty base len := by
  rintro ⟨_, hperm⟩
  have := hperm base (by simpa using hlen)
  simp [_root_.Arm64.Mem.empty, _root_.Arm64.Mem.perm] at this

theorem mem_rw_not_empty_mem (base : BitVec 64) {len : Nat} (hlen : 0 < len) :
    ¬Mem.RW _root_.Arm64.Mem.empty base len := by
  rintro ⟨_, hperm⟩
  have := hperm base (by simpa using hlen)
  simp [_root_.Arm64.Mem.empty, _root_.Arm64.Mem.perm] at this

theorem mem_ro_rw_disjoint (m : Mem) (base : BitVec 64) {len : Nat} (hlen : 0 < len) :
    ¬(Mem.RO m base len ∧ Mem.RW m base len) := by
  rintro ⟨⟨_, hro⟩, ⟨_, hrw⟩⟩
  have h1 := hro base (by simpa using hlen)
  have h2 := hrw base (by simpa using hlen)
  rw [h1] at h2
  cases h2

private theorem subrange_no_wrap {base : BitVec 64} {off len len' : Nat}
    (hbase : base.toNat + len ≤ 2 ^ 64) (hfit : off + len' ≤ len) :
    (base + BitVec.ofNat 64 off).toNat + len' ≤ 2 ^ 64 := by
  have hb := base.isLt
  by_cases h0 : len' = 0
  · subst h0
    have := (base + BitVec.ofNat 64 off).isLt
    omega
  · have hoff : base.toNat + off < 2 ^ 64 := by omega
    rw [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    omega

theorem mem_ro_subrange {m : Mem} {base : BitVec 64} {off len len' : Nat}
    (h : Mem.RO m base len) (hfit : off + len' ≤ len) :
    Mem.RO m (base + BitVec.ofNat 64 off) len' := by
  rcases h with ⟨hbase, hperm⟩
  refine ⟨subrange_no_wrap hbase hfit, fun a ha => hperm a ?_⟩
  have ha' : (a - (base + BitVec.ofNat 64 off)).toNat < len' := ha
  have hsum : a - base = (a - (base + BitVec.ofNat 64 off)) + BitVec.ofNat 64 off := by
    bv_omega
  rw [hsum, BitVec.toNat_add, BitVec.toNat_ofNat]
  omega

theorem mem_rw_subrange {m : Mem} {base : BitVec 64} {off len len' : Nat}
    (h : Mem.RW m base len) (hfit : off + len' ≤ len) :
    Mem.RW m (base + BitVec.ofNat 64 off) len' := by
  rcases h with ⟨hbase, hperm⟩
  refine ⟨subrange_no_wrap hbase hfit, fun a ha => hperm a ?_⟩
  have ha' : (a - (base + BitVec.ofNat 64 off)).toNat < len' := ha
  have hsum : a - base = (a - (base + BitVec.ofNat 64 off)) + BitVec.ofNat 64 off := by
    bv_omega
  rw [hsum, BitVec.toNat_add, BitVec.toNat_ofNat]
  omega

/-! ## `Program.ofWords` Fail-Closed Defaults & Instruction Fetch -/

theorem program_ofWords_defaults (base : BitVec 64) (words : List (BitVec 32))
    (s : Cpu) (name : String) :
    let prog := Program.ofWords base words
    prog.stubs = [] ∧
    prog.externs name = none ∧
    prog.overrides name = none ∧
    prog.svc s = s.setStatus (.Exception "unhandled SVC") :=
  ⟨rfl, rfl, rfl, rfl⟩

theorem program_ofWords_fetch_and_symbols :
    let base : BitVec 64 := 0x10000#64
    -- `movz x0, #42`, `add x0, x0, x1`, `svc #0`, `ret`.
    let prog := Program.ofWords base
      [0xD2800540#32, 0x8B010000#32, 0xD4000001#32, 0xD65F03C0#32]
      [("entry", base), ("done", base + 12#64)]
    prog.findSymbol? "entry" = some 0 ∧
    prog.findSymbol? "done" = some 12 ∧
    prog.findSymbol? "missing" = none ∧
    prog.fnAddr "done" = 0x1000C#64 ∧
    (prog.fetch base).isSome = true ∧
    (prog.fetch (base + 4#64)).isSome = true ∧
    (prog.fetch (base + 8#64)).isSome = true ∧
    (prog.fetch (base + 12#64)).isSome = true ∧
    prog.fetch (base + 2#64) = none ∧
    prog.fetch (base + 16#64) = none := by
  decide

end Sdk.Vx.Tcb.Machine.Arm64.Tests
