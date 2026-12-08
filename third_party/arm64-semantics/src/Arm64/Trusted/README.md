# `Arm64/Trusted/`: The AArch64 Trusted Computing Base

Everything under `Arm64/Trusted/` (plus the top-level umbrella [`Arm64.lean`](../../Arm64.lean), which imports [`Arm64/Trusted.lean`](../Trusted.lean)) is **trusted** (`Role::Spec`, Lake library `Arm64`, definitions only, 0 theorems). Nothing here may import `ProofLib`, `VerifiedLibraries`, `CaseStudies`, Mathlib, or any test module (`Arm64.Testing.*`, `ProofLib.Testing.*`); `check-trust-guards` enforces this. Library layering is `Arm64 < ProofLib < VerifiedLibraries < CaseStudies/<Campaign> < Theorems`.

Spec files should `import Arm64` (or `import Arm64.Trusted.Process` for whole-binary ELF specs) rather than individual modules: `Arm64` brings in the `Init`-only pure alignment/byte/ASCII definitions in [`Pure/`](Pure/), the ISA and Linux syscall semantics, relocatable object placement in `Object/`, ASCII decimal formatting/parsing in [`Spec/`](Spec/), and literal/byte elaborators in [`Surface/`](Surface/) (`ascii!` / `asciic!` / `asciiCode!`, `file_bytes%`). Program logic (`SepProp`, `World`, Hoare judgments, and `AbiCallOk`) is **untrusted** and lives in [`../../ProofLib/Logic/`](../../ProofLib/Logic/) ([`../../ProofLib/Logic.lean`](../../ProofLib/Logic.lean)) outside the TCB. Spec files must not import `ProofLib` (it contains no `Role::Spec` modules); a campaign that needs a domain-specific specification helper defines a small local one in its own `Spec/` directory. For the design principles, the per-definition lookup table, and the list of untrusted components that validate this code, see [`Arm64/README.md`](../README.md); for how it is tested, see [`Arm64/TESTING.md`](../TESTING.md) and [`Arm64/Testing/`](../Testing/README.md).

For the list of supported instruction families and how atomics, barriers, hints and system registers are modeled sequentially, see [`ISA/README.md`](ISA/README.md).

## Which file to read for X

| Need | File |
|---|---|
| `Init`-only pure definitions umbrella (`import Arm64.Trusted.Pure`, safe for `Proofs/Pure/` and `ProofLib/Pure/` modules) | [`Pure.lean`](Pure.lean) |
| Pure 4 KiB page and stack alignment definitions (`Obj.pageSize`, `Obj.pageOf`, `Obj.lo12Of`, `Process.pageAlignDown`, `Process.pageAlignUp`, `Process.alignUp16`) | [`Pure/Align.lean`](Pure/Align.lean) |
| Pure little-endian byte/word conversions and byte-slice lookup helpers (`leBytes16`/`32`/`64`/`128`, `word16OfBytesLE`/`32`/`64`/`128`, `Obj.bytesLE`, `Obj.wordOfBytesLE`, `Obj.bytesOfWordLE`, `Obj.bytesAt`, `Process.bytesOfString`) | [`Pure/Bytes.lean`](Pure/Bytes.lean) |
| Pure base-10 ASCII decimal integer formatting and parsing (`natToDigits10`, `formatDecimalNat`, `formatDecimalInt`, `parseDecimalNat`, `parseDecimalUInt` / `parseDecimalU64` / `parseDecimalU32`, `parseDecimalInt`, `parseDecimalSInt` / `parseDecimalI64`) | [`Pure/Ascii.lean`](Pure/Ascii.lean) |
| OS-free AArch64 ISA umbrella (`import Arm64.Trusted.ISA`, zero Linux/Syscall/Process imports) | [`ISA.lean`](ISA.lean) |
| Instruction AST (`Instr`, `Reg`, `CondCode`, `AddrMode`, `AddSubOp`, …) | [`ISA/Syntax.lean`](ISA/Syntax.lean) |
| 32-bit word → `Instr` decoder (`Arm64.decode`, `decodeBitMasks`) | [`ISA/Decode.lean`](ISA/Decode.lean) |
| Architectural byte-addressable memory, 3-bit `Perm`, and `VmMeta` (`Mem`, `Perm`, `read64`, `canExec`) | [`ISA/Memory.lean`](ISA/Memory.lean) |
| Architectural CPU state parameterized by `OsExt` / `VmExt` (`CpuState`, `RegFile`, `VRegFile`, `PState`, `ExecStatus`) | [`ISA/State.lean`](ISA/State.lean) |
| IEEE-754 binary32/binary64 semantics | [`ISA/Float.lean`](ISA/Float.lean) |
| Single-instruction evaluator (`execInstWithSvc`, `noSyscalls`, `AddWithCarry64`, `ConditionHolds`) | [`ISA/Eval.lean`](ISA/Eval.lean) |
| `CpuProgram` (with default trap `svc`), instruction fetch, `Step` / `Steps` / `StepsUntil` | [`ISA/Semantics.lean`](ISA/Semantics.lean) |
| Linux VM metadata (`LinuxVmMeta`, `Memory`), OS state (`LinuxOsState`, `State`, `FsState`, `Oracle`, signals), and `Program` abbreviation | [`Linux/State.lean`](Linux/State.lean), [`Linux/Program.lean`](Linux/Program.lean) |
| Modular Linux AArch64 syscall families, `execInstLinux`, and `Program.linux` / `Program.pureMem` bundles (`Syscall.dispatch`, `Syscall.none`, `Syscall.stdioWrite`, `Syscall.stdioCli`, `Syscall.fileIo`, `Syscall.alloc`, `Syscall.standard`, `execSyscall`) | [`Syscalls.lean`](Syscalls.lean) ([`Syscalls/`](Syscalls/README.md)) |
| AArch64 static relocation word encodings & range predicates (`Obj.RelocKind`, `Obj.RelocEntry`, `Obj.SymDataInfo`, `branchWord`, `adrpWord`, `adrWord`, `lo12Word`) | [`Object/Reloc.lean`](Object/Reloc.lean) |
| Static ELF64 (`ET_EXEC`) process inputs, loader, initial stack/auxv/fds, `file_bytes%`, and whole-binary contracts (`ProcessInputs`, `ElfImage`, `ElfImage.parse`, `ElfImage.loadState`, `loadElf`, `ProcessPartialRunsTo`, `ProcessRunsTo`, `ElfRunsTo`, `ElfPartialRunsTo`, `ElfCorrect`, `ElfSafe`); symbol-keyed function overrides (`ElfRunsToWithOverrides`) | [`Process.lean`](Process.lean) ([`Process/`](Process/README.md)) |
| Canonical ASCII decimal integer formatting and parsing re-export (`Arm64.Trusted.Spec.AsciiNum`) | [`Spec/AsciiNum.lean`](Spec/AsciiNum.lean) |
| Compile-time ASCII byte and character literals (`ascii!"..." : List (BitVec 8)`, `asciic!"x" : BitVec 8`, `asciiCode!"x" : Nat`) | [`Surface/Ascii.lean`](Surface/Ascii.lean) |
| `include_bytes%` elaborator used by generated `*Obj.lean` files (not re-exported by `Arm64`) | [`Surface/IncludeBytes.lean`](Surface/IncludeBytes.lean) |
| `file_bytes% "path" sha256 "<hex>"` SHA-256-pinned file-byte elaborator (re-exported by `Arm64.Trusted.Process`) | [`Surface/FileBytes.lean`](Surface/FileBytes.lean) |

The instruction **encoder** and ISA conformance suites are deliberately *not* here: they live in [`Arm64/Testing/Harness/Encode.lean`](../Testing/Harness/Encode.lean) and [`Arm64/Testing/`](../Testing/README.md), because specs only decode.

## Why the spec vocabulary is trusted: Pollack consistency

A kernel-checked proof only shows that the theorem *as elaborated* holds. Whether it means what an auditor thinks it means depends on how whole-binary specifications in `CaseStudies/<Campaign>/Spec*.lean` and `CaseStudies/<Campaign>/Theorems/*.lean` expand, and those contracts are stated solely in terms of [`Process/`](Process/README.md) (`ElfRunsTo` over `Step Program.pureMem`), [`Spec/`](Spec/), and [`Surface/`](Surface/). Zero program logic lives in the TCB: all separation-logic connectives, machine resource models, Hoare judgments, and AAPCS64 contracts live in untrusted [`../../ProofLib/`](../../ProofLib/README.md), with `Carbon.SepProp` sealed across `.olean` boundaries behind `Iris`:

| Untrusted public logic (`ProofLib/Logic/`) | Untrusted `Iris` model & support (`ProofLib/Core/`, `ProofLib/BV/`, `ProofLib/ABI/`) |
| :--- | :--- |
| [`../../ProofLib/Logic/Core.lean`](../../ProofLib/Logic/Core.lean), [`../../ProofLib/Logic/SepProp.lean`](../../ProofLib/Logic/SepProp.lean) | [`../../ProofLib/Core/World.lean`](../../ProofLib/Core/World.lean) (`WorldUR` resource algebra) |
| [`../../ProofLib/Logic/World.lean`](../../ProofLib/Logic/World.lean) | [`../../ProofLib/Core/Model.lean`](../../ProofLib/Core/Model.lean) (`SafeRun` adequacy model), [`../../ProofLib/BV/Regs.lean`](../../ProofLib/BV/Regs.lean) (`MachineRegs`) |
| [`../../ProofLib/Logic/Hoare.lean`](../../ProofLib/Logic/Hoare.lean) | [`../../ProofLib/Core/ObjUnit.lean`](../../ProofLib/Core/ObjUnit.lean) (`CodeAtomLoaded`, `RODataAtomLoaded`), [`../../ProofLib/Logic/Syscalls.lean`](../../ProofLib/Logic/Syscalls.lean) |
| [`../../ProofLib/Logic/ABI.lean`](../../ProofLib/Logic/ABI.lean) | [`../../ProofLib/ABI/Sret.lean`](../../ProofLib/ABI/Sret.lean), [`../../ProofLib/ABI/RustRepr.lean`](../../ProofLib/ABI/RustRepr.lean), [`../../ProofLib/ABI/DeriveFnSpecs.lean`](../../ProofLib/ABI/DeriveFnSpecs.lean) |
