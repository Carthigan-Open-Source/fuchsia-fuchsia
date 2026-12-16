-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

/-!
# Architecture-Neutral Target ABI Descriptors (`TargetAbi`)

Parameterizes code generation over target-specific ABI limits without leaking any
ISA definitions, register names, or verification-engine types into the neutral
codegen pipeline:

* **Direct-return threshold**: `TargetAbi.maxRegReturnBytes` governs whether a generated return
  type fits in return registers or requires an indirect out-buffer wrapper (`usesSret`).
* **Code-generation budgets**: `TargetAbi.codegenBudget` governs per-function instruction and
  stack-frame budgets used to decide helper outlining and stack-buffer wrappers.
-/

namespace FidlgenCurry.Arch

/-- Code-generation budgets governing helper outlining and stack-buffer sizing
    for verification-friendly `#![no_std]` Rust output. -/
structure CodegenBudget where
  /-- Target upper bound on compiled instructions per verified local function
      before splitting into sub-helpers (e.g. 80 instructions). -/
  maxLocalInsts : Nat
  /-- Maximum stack frame size (bytes) budgeted for a single generated entry point. -/
  maxStackFrameBytes : Nat
  /-- Maximum total FIDL wire payload size (bytes) eligible for an automatic
      stack-allocated `send` convenience wrapper (`send` + `send_into` stays
      within `maxStackFrameBytes`). -/
  maxStackSendBytes : Nat
  /-- Maximum number of inline fields encoded/decoded directly before outlining
      a dedicated helper function. -/
  maxInlineFieldsPerFn : Nat
  deriving BEq, DecidableEq, Repr

/-- Architecture-neutral target ABI configuration consumed by Rust and Lean emitters. -/
structure TargetAbi where
  /-- Canonical target architecture identifier (e.g. `"arm64"`, `"x86_64"`, `"riscv64"`). -/
  name : String
  /-- Pointer size in bytes (`8` on LP64 targets). -/
  ptrBytes : Nat
  /-- Required stack-pointer alignment in bytes at function call boundaries. -/
  stackAlignBytes : Nat
  /-- Maximum aggregate return value size (bytes) passed directly in return registers
      without an indirect caller-allocated return slot. -/
  maxRegReturnBytes : Nat
  /-- Number of general-purpose argument registers in the C calling convention. -/
  maxRegArgCount : Nat
  /-- Verification-friendly code generation budgets for this target. -/
  codegenBudget : CodegenBudget
  deriving BEq, DecidableEq, Repr

namespace TargetAbi

/-- 64-bit ARM (AAPCS64) target configuration. -/
def arm64 : TargetAbi :=
  { name := "arm64"
    ptrBytes := 8
    stackAlignBytes := 16
    maxRegReturnBytes := 16
    maxRegArgCount := 8
    codegenBudget :=
      { maxLocalInsts := 80
        maxStackFrameBytes := 512
        maxStackSendBytes := 192
        maxInlineFieldsPerFn := 16 } }

/-- 64-bit x86 (System V AMD64 ABI) target configuration. -/
def x86_64 : TargetAbi :=
  { name := "x86_64"
    ptrBytes := 8
    stackAlignBytes := 16
    maxRegReturnBytes := 16
    maxRegArgCount := 6
    codegenBudget :=
      { maxLocalInsts := 96
        maxStackFrameBytes := 512
        maxStackSendBytes := 192
        maxInlineFieldsPerFn := 16 } }

/-- 64-bit RISC-V (LP64D calling convention) target configuration. -/
def riscv64 : TargetAbi :=
  { name := "riscv64"
    ptrBytes := 8
    stackAlignBytes := 16
    maxRegReturnBytes := 16
    maxRegArgCount := 8
    codegenBudget :=
      { maxLocalInsts := 80
        maxStackFrameBytes := 512
        maxStackSendBytes := 192
        maxInlineFieldsPerFn := 16 } }

/-- All built-in target configurations. -/
def all : List TargetAbi := [arm64, x86_64, riscv64]

/-- Resolve a target ABI from a CLI `--arch` flag value (case-insensitive,
    accepting common aliases `"aarch64"` and `"amd64"`). -/
def ofName? (raw : String) : Option TargetAbi :=
  match raw with
  | "arm64" | "aarch64" => some arm64
  | "x86_64" | "amd64" => some x86_64
  | "riscv64" => some riscv64
  | _ =>
    match raw.toLower with
    | "arm64" | "aarch64" => some arm64
    | "x86_64" | "amd64" => some x86_64
    | "riscv64" => some riscv64
    | _ => none

/-- Whether returning a value of `returnBytes` bytes exceeds the target's direct
    register return capacity and requires an indirect caller-allocated return slot. -/
def usesSret (abi : TargetAbi) (returnBytes : Nat) : Bool :=
  decide (returnBytes > abi.maxRegReturnBytes)

/-- Whether a wire payload of `wireBytes` bytes fits within the automatic
    stack-buffer `send` convenience threshold. -/
def fitsStackSend (abi : TargetAbi) (wireBytes : Nat) : Bool :=
  decide (wireBytes ≤ abi.codegenBudget.maxStackSendBytes)

/-- Whether an estimated local instruction count exceeds the per-function budget. -/
def exceedsLocalBudget (abi : TargetAbi) (estInsts : Nat) : Bool :=
  decide (estInsts > abi.codegenBudget.maxLocalInsts)

/-- Basic structural validity predicate for any `TargetAbi`. -/
def isWellFormed (abi : TargetAbi) : Bool :=
  !abi.name.isEmpty &&
  abi.ptrBytes > 0 &&
  abi.stackAlignBytes > 0 &&
  abi.stackAlignBytes % abi.ptrBytes == 0 &&
  abi.maxRegReturnBytes ≥ abi.ptrBytes &&
  abi.maxRegArgCount > 0 &&
  abi.codegenBudget.maxLocalInsts > 0 &&
  abi.codegenBudget.maxStackFrameBytes ≥ abi.codegenBudget.maxStackSendBytes

theorem arm64_maxRegReturnBytes : arm64.maxRegReturnBytes = 16 := rfl

theorem x86_64_maxRegReturnBytes : x86_64.maxRegReturnBytes = 16 := rfl

theorem riscv64_maxRegReturnBytes : riscv64.maxRegReturnBytes = 16 := rfl

theorem usesSret_eq_true_iff (abi : TargetAbi) (n : Nat) :
    abi.usesSret n = true ↔ n > abi.maxRegReturnBytes := by
  simp [usesSret]

theorem fitsStackSend_eq_true_iff (abi : TargetAbi) (n : Nat) :
    abi.fitsStackSend n = true ↔ n ≤ abi.codegenBudget.maxStackSendBytes := by
  simp [fitsStackSend]

theorem all_wellFormed : all.all isWellFormed = true := by
  decide

theorem ofName_roundtrip :
    all.all (fun abi => ofName? abi.name == some abi) = true := by
  decide

end TargetAbi

/-! ### Canonical `//sdk/vx/` Lean Module Paths & Namespaces (`TcbPaths`) -/

namespace TcbPaths

def fidlWireModule : String := "sdk.vx.tcb.fidl.Wire"
def fidlSchemaModule : String := "sdk.vx.tcb.fidl.Schema"
def fidlIrModule : String := "sdk.vx.tcb.fidl.Ir"
def fidlPersistModule : String := "sdk.vx.tcb.fidl.Persist"
def unicodeUtf8Module : String := "sdk.vx.tcb.unicode.Utf8"
def zirconTypesModule : String := "sdk.vx.tcb.zircon.types.Bytes"
def wireSpecsPrefix : String := "sdk.vx.specs.fidl."

def fidlWireNs : String := "Sdk.Vx.Tcb.Fidl.Wire"
def fidlSchemaNs : String := "Sdk.Vx.Tcb.Fidl.Schema"
def fidlIrNs : String := "Sdk.Vx.Tcb.Fidl.Ir"
def fidlPersistNs : String := "Sdk.Vx.Tcb.Fidl.Persist"
def fidlWireSpecsNs : String := "Sdk.Vx.Specs.Fidl"
def zirconTypesNs : String := "Sdk.Vx.Tcb.Zircon.Types"
def zirconSyscallsNs : String := "Sdk.Vx.Tcb.Zircon.Syscalls"

end TcbPaths

end FidlgenCurry.Arch
