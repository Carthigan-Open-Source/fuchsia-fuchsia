/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Canonical Linux-free AArch64 machine aliases and Fuchsia ABI policy
(`role = "trusted"`, definitions only -- zero theorems, zero tactics, zero Linux imports).

Binds VX's Zircon TCB to pure architectural `Arm64.Trusted.ISA` (`OsExt = Unit`,
`VmMeta = Unit`, pure 3-bit `Perm`) and `Specs.Dsl.Core` (`AbiPolicy.fixedX18PreserveTpidr`),
ensuring 0 Linux OS/syscall symbols enter the transitive TCB closure.
-/
module

public import Arm64.Trusted.ISA
public import Specs.Dsl.Core

namespace Sdk.Vx.Tcb.Machine.Arm64

@[expose] public section

/-- Linux-free AArch64 CPU state (`OsExt = Unit`, `VmMeta = Unit`). -/
abbrev Cpu := _root_.Arm64.CpuState Unit Unit

/-- Linux-free AArch64 byte-addressed memory (`VmMeta = Unit`, pure 3-bit `Perm`). -/
abbrev Mem := _root_.Arm64.Mem Unit

/-- Linux-free AArch64 code image (`OsExt = Unit`, `VmMeta = Unit`). -/
abbrev Program := _root_.Arm64.CpuProgram Unit Unit

/-- Pure architectural 3-bit memory permissions (`r`, `w`, `x`). -/
abbrev Perm := _root_.Arm64.Perm

/-- Fuchsia AArch64 platform-register `AbiPolicy` for VX (`x18 := .reserved`,
    `tpidr := .preserved`): reserves `x18` (`-Zfixed-x18`, required by the
    Fuchsia AArch64 platform and vDSO ABI even though VX components omit
    ShadowCallStack instrumentation) and preserves `tpidr_el0`. Pass to
    `Specs.Dsl.CallingConventionPreservedWith VX_ABI` (or `subroutine_ok_with`)
    to combine these obligations with AAPCS64 callee-saved preservation
    (`sp`, `x19..x29`, `d8..d15`). -/
def VX_ABI : Specs.Dsl.AbiPolicy :=
  Specs.Dsl.AbiPolicy.fixedX18PreserveTpidr

/-- Build a `Program` from 32-bit little-endian machine code words loaded at `base`.
    Symbol addresses in `symbols` are absolute and must lie at or after `base`
    (offsets are stored as `(a - base).toNat`). -/
def Program.ofWords (base : BitVec 64) (words : List (BitVec 32))
    (symbols : List (String × BitVec 64) := [])
    (svc : Cpu → Cpu := fun s => s.setStatus (.Exception "unhandled SVC")) : Program :=
  @_root_.Arm64.CpuProgram.ofWords Unit Unit base words symbols svc

/-- Every byte in the non-wrapping range `[base, base + len)` (`base.toNat + len ≤ 2 ^ 64`)
    is mapped read-only (`Perm.ro`, frozen). -/
def Mem.RO (m : Mem) (base : BitVec 64) (len : Nat) : Prop :=
  base.toNat + len ≤ 2 ^ 64 ∧
  ∀ a : BitVec 64, (a - base).toNat < len → m.perm a = some _root_.Arm64.Perm.ro

/-- Every byte in the non-wrapping range `[base, base + len)` (`base.toNat + len ≤ 2 ^ 64`)
    is mapped read-write (`Perm.rw`). -/
def Mem.RW (m : Mem) (base : BitVec 64) (len : Nat) : Prop :=
  base.toNat + len ≤ 2 ^ 64 ∧
  ∀ a : BitVec 64, (a - base).toNat < len → m.perm a = some _root_.Arm64.Perm.rw

end

end Sdk.Vx.Tcb.Machine.Arm64
