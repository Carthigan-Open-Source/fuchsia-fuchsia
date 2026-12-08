# `Arm64`: Trusted AArch64 Semantics and Whole-Process Model

`Arm64/` holds the **Trusted Computing Base (TCB)** of the verification engine, plus the differential and conformance test suites that validate it. It defines what AArch64 machine code and Linux AArch64 system calls mean, and what it means for a statically linked ELF64 binary to satisfy a formal specification.

| Directory | Lake library | Trusted? | Contents |
|---|---|---|---|
| [`Arm64.lean`](../Arm64.lean) + [`Arm64/Trusted/`](./Trusted/README.md) (umbrella `Arm64/Trusted.lean`) | `Arm64` (package `arm64`, [`Arm64/lakefile.toml`](./lakefile.toml)) | **Yes (TCB, `Role::Spec`)** | Pure byte/alignment helpers, AArch64 ISA semantics, Linux `7.3` syscalls, static relocation word encodings, static ELF64 process loading & `ElfRunsTo` |
| [`Arm64/Testing/`](./Testing/README.md) (umbrella `Arm64/Testing.lean`) | `Arm64Testing` / `Testing` ([`Arm64/Testing/lakefile.toml`](./Testing/lakefile.toml), [`lakefile.lean`](../lakefile.lean)) | No (`Role::Test`) | Instruction encoder, ISA conformance theorems, regression tests, and LLVM + Unicorn + Sail + `qemu-aarch64` differential harnesses |

**Lake package.** [`Arm64/lakefile.toml`](./lakefile.toml) defines the `arm64` Lake package, which has no dependencies and owns only `Arm64.lean` + `Arm64.Trusted.*` (`srcDir = ".."`, so module paths are resolved from the repository root). `lake -d Arm64 build` compiles the trusted library with nothing else on `LEAN_PATH` and without a Rust toolchain. [`ProofLib/lakefile.toml`](../ProofLib/lakefile.toml) (package `prooflib`) requires `arm64`.

> **ISA Testing, Formal Validation & Differential Conformance**: See **[`Arm64/TESTING.md`](./TESTING.md)** and **[`Arm64/Testing/README.md`](./Testing/README.md)** for the validation architecture covering concrete & `decide +kernel` conformance suites ([`Arm64/Testing/Conformance/IsaConformance.lean`](./Testing/Conformance/IsaConformance.lean)), LLVM + Unicorn + `ld.lld` differential testing (`run-trusted-tests`), the Sail Armv9.4-A formal reference oracle, `qemu-aarch64` loader/syscall/process differential testing, and official ARM A64 XML/ASL 1.0 extraction & review (`tools/dev/arm-asl-extract`, [`.agents/skills/review-arm64-asl/SKILL.md`](../.agents/skills/review-arm64-asl/SKILL.md)).

## Design Principles

- **Definitions only, zero program logic in the TCB:** Modules in `Arm64.lean` and `Arm64/Trusted/` contain pure data types, evaluators, and whole-process propositions — never theorems, lemmas, proof tactics, separation logic, or Hoare triples (enforced in CI by `check-trust-guards`). Auditing a verified whole-binary theorem requires reading only the definitions here and the theorem statement in a `Spec/` and `Theorems/` file, never any proof in [`ProofLib/`](../ProofLib/README.md) or `Proofs/`.
- **Execute from memory with conservative permissions:** Instructions are fetched and decoded directly from 64-bit byte-addressable virtual memory (`Program.fetchMem`), where each byte carries read/write/execute permissions (`Perm`). Executable memory is never writable (W^X), read-only and executable bytes remain frozen across steps, and unmapped accesses fault fail-closed.
- **Separation-logic-free whole-binary specifications, compositional untrusted proofs:** Whole-binary specifications state `ElfRunsTo` directly over `ElfImage.parse`, `ElfImage.loadState`, and `Arm64.Step Program.pureMem` ([`Arm64/Trusted/Process/`](./Trusted/Process/README.md)). Compositional per-atom relocation reasoning (`Carbon.ObjLink`), separation logic (`Carbon.SepProp`), and AAPCS64 subroutine contracts (`AbiSpec`, `AbiCallOk`) live outside the TCB in [`ProofLib/`](../ProofLib/README.md) and are kernel-proved down to `Arm64.Step` and `ElfRunsTo`.

## Sub-Layers

The trusted code lives in [`Arm64/Trusted/`](./Trusted/README.md) and is organized into cleanly layered subdirectories:

| Sub-layer | Directory | Contents |
|---|---|---|
| 1. `Init`-only pure helpers | [`Arm64/Trusted/Pure/`](./Trusted/Pure/) | `Align`, `Ascii`, `Bytes` (4 KiB page/stack alignment, decimal ASCII helpers, little-endian byte/word conversions) |
| 2. Instruction-level semantics ([coverage & sequential model](./Trusted/ISA/README.md)) | [`Arm64/Trusted/ISA/`](./Trusted/ISA/) | `Syntax`, `Decode`, `Memory`, `State`, `Float`, `Eval`, `Semantics` (instruction AST, decoder, memory/permissions, architectural state, IEEE-754 FP, `execInst`, `Program.pureMem`, `Step`/`Steps`) |
| 3. Linux `7.3` AArch64 syscalls ([syscall reference](./Trusted/Syscalls/README.md)) | [`Arm64/Trusted/Syscalls/`](./Trusted/Syscalls/) | `Common`, `Alloc`, `FileIo`, `Misc`, `Poll`, `Random`, `Signals`, `Stdio`, `Time` (`Include/`, `Fs/`, `Mm/`, `Kernel/`, `Drivers/`, umbrella `Syscalls.lean`) |
| 4. Static relocation encodings | [`Arm64/Trusted/Object/`](./Trusted/Object/README.md) | `Reloc` (`Obj.RelocKind`, branch/ADRP/ADR/lo12/TLSIE word patchers and range predicates) |
| 5. Static ELF64 whole-process semantics ([loader & judgments](./Trusted/Process/README.md)) | [`Arm64/Trusted/Process/`](./Trusted/Process/) | `Types`, `Assumptions`, `Loader`, `Semantics`, `Overrides` (`ProcessInputs`, `ProcessOutcome`, `ElfImage.parse`, `loadElf`, `ElfRunsTo`, `elfRunsTo_oomTrue_of_budgeted`, `ElfRunsToWithOverrides`) |
| 6. Specification helpers & surface elaborators | [`Arm64/Trusted/Spec/`](./Trusted/Spec/), [`Arm64/Trusted/Surface/`](./Trusted/Surface/) | `Spec/AsciiNum.lean` (`parseDecimalU64`, `formatDecimalNat`), `Surface/Ascii.lean` (`ascii!`, `asciic!`, `asciiCode!`), `Surface/IncludeBytes.lean` (`include_bytes%`), `Surface/FileBytes.lean` (`file_bytes% ... sha256`) |

## Quick Module Lookup Table ("Which file to read/import for X")

Whole-binary `Spec/Top.lean` files typically `public import Arm64.Trusted.Process` (plus `Arm64.Trusted.Spec.AsciiNum` or `Arm64` when needed).

| Need / Concept | Module | Key Definitions & Exports |
|---|---|---|
| Pure page/stack alignment, little-endian bytes, and decimal ASCII helpers | `Arm64/Trusted/Pure.lean` (`Pure/{Align,Ascii,Bytes}.lean`) | `Obj.pageSize`, `Process.pageAlignDown`/`Up`, `leBytes16`/`32`/`64`/`128`, `word16OfBytesLE`..`word128OfBytesLE`, `Process.bytesOfString` |
| Register names, operand widths, condition codes, A64 instruction AST | `Arm64/Trusted/ISA/Syntax.lean` | `Reg`, `VReg`, `MemWidth`, `RegWidth`, `CondCode`, `ShiftType`, `ExtendType`, `AddrMode`, `PairAddrMode`, `Instr` |
| Byte-addressable architectural virtual memory, 3-bit `Perm`, `VmMeta`, W^X, endian reads/writes | `Arm64/Trusted/ISA/Memory.lean` | `Perm`, `VmMeta`, `Mem`, `read8`..`read128`, `write8`..`write128`, `readBytes`, `writeBytes`, `canRead`, `canWrite`, `canExec`, `KeepsFrozen` |
| Architectural CPU state (`X0..X30`, `SP`, `PC`, `NZCV`, `V0..V31`, `TPIDR_EL0`, `FPSR`, `DIT`, `os : OsExt`) | `Arm64/Trusted/ISA/State.lean` | `PState`, `RegFile`, `VRegFile`, `ExecStatus`, `CpuState`, `readReg64`, `writeReg64`, `readReg32`, `writeReg32`, `readVReg128`, `writeVReg128` |
| Linux VM metadata, OS state (VFS, signals, `brk`, oracle), and Linux `State`/`Memory`/`Program` aliases | `Arm64/Trusted/Linux/{State,Program}.lean` | `LinuxVmMeta`, `Memory`, `LinuxOsState`, `State`, `Program`, `FsState`, `Oracle`, `SigAction` |
| IEEE-754 binary32/binary64 floating-point semantics, rounding, and conversions | `Arm64/Trusted/ISA/Float.lean` | `FpRoundMode`, `FpFormat`, `fpAbs32`/`64`, `fpAdd32`/`64`, `fpSub32`/`64`, `fpMul32`/`64`, `fpDiv32`/`64`, `fpSqrt32`/`64`, `fpFma32`/`64`, `evalFp*` |
| 32-bit machine word (`BitVec 32`) → `Instr` decoding & logical bitmasks | `Arm64/Trusted/ISA/Decode.lean` | `Arm64.decode`, `decodeBitMasks`, `decodeBitMasksValid`, `decodeBitMasksVal` |
| Single-instruction architectural execution semantics | `Arm64/Trusted/ISA/Eval.lean` | `execInstWithSvc`, `noSyscalls`, `AddWithCarry32`/`64`, `ConditionHolds`, `evalAddrMode`, `evalBitfield`, `evalAesOp` |
| Modular Linux `7.3` AArch64 syscall semantics and `Program.linux` / `Program.pureMem` bundles | `Arm64/Trusted/Syscalls.lean` (`Syscalls/`) | `Syscall.dispatch`, `Syscall.stdioCli`, `Syscall.fileIo`, `Syscall.alloc`, `Syscall.standard`, `execSyscall`, `execInstLinux`, `Program.linux`, `Program.pureMem` |
| `CpuProgram`, instruction fetch from memory, `Step` / `Steps` operational semantics | `Arm64/Trusted/ISA/Semantics.lean` | `CpuProgram`, `CpuProgram.fetchMem`, `Step`, `Steps`, `StepsUntil` |
| AArch64 static relocation word encodings & range predicates | `Arm64/Trusted/Object/Reloc.lean` | `Obj.RelocKind`, `branchWord`, `adrpWord`, `adrWord`, `lo12Word`, `tlsieMovzWord`, `ldrToAddWord` |
| Static ELF64 (`ET_EXEC`) process loading, `file_bytes%`, and whole-binary `ElfRunsTo` contracts | `Arm64/Trusted/Process.lean` (`Process/`) | `file_bytes%`, `ProcessInputs`, `ElfImage`, `ProcessOutcome`, `ElfImage.parse`, `ElfImage.loadState`, `loadElf`, `ElfRunsTo`, `elfRunsTo_oomTrue_of_budgeted`, `ElfPartialRunsTo`, `ElfCorrect`, `ElfSafe`, `ElfRunsToWithOverrides` |
| Canonical ASCII decimal integer formatting and parsing | `Arm64/Trusted/Spec/AsciiNum.lean` | `formatDecimalNat`, `formatDecimalInt`, `parseDecimalNat`, `parseDecimalU64`, `parseDecimalI64` |
| Compile-time ASCII literals and binary slice/file elaborators | `Arm64/Trusted/Surface/{Ascii,IncludeBytes,FileBytes}.lean` | `ascii!`, `asciic!`, `asciiCode!`, `include_bytes% "path" off len`, `file_bytes% "path" sha256 "<hex>"` |

## Navigation & Audit Rule

- **100% Theorem-Free TCB (`Role::Spec`):** `Arm64.lean` and `Arm64/Trusted/` are enforced by `check-trust-guards` to contain **0 theorems or lemmas**. All proof rules, separation-logic tactics, and symbolic execution live in [`ProofLib/`](../ProofLib/README.md).
- **Check Top-of-File Headers or Outlines First:** Every `.lean` file in `Arm64/Trusted/` and `Arm64/Testing/` starts with a concise `/-! ... -/` summary header within the first 35 lines. Always inspect the first 35 lines or run `./tools/dev/lean-sig/lean-sig outline Arm64/Trusted/<SubLayer>/<Module>.lean` before reading further, and never read large modules (`Syntax.lean`, `Decode.lean`, `Eval.lean`) end-to-end.

## What Lives Outside the TCB (Untrusted Validation & Proof Libraries)

| Untrusted component | Location | Why it is not in the TCB |
|---|---|---|
| Separation logic, `AbiSpec`/`AbiCallOk`, symbolic execution, and static ELF carving (`Carbon.*`) | [`ProofLib/`](../ProofLib/README.md) | Kernel-proved down to `Arm64.Step` and `ElfRunsTo`; never imported by `Role::Spec` or `Role::Theorems` statements. |
| Instruction encoder (`Arm64.encode`, `encodeInst`, `encodeHex`) & ISA conformance checks | [`Arm64/Testing/Harness/Encode.lean`](./Testing/Harness/Encode.lean), [`Arm64/Testing/Conformance/IsaConformance.lean`](./Testing/Conformance/IsaConformance.lean) | Specs only fetch and **decode** bytes from memory, so the encoder and conformance checks sit outside `Arm64/Trusted/`. |
| Differential ISA & FP harnesses (LLVM, Unicorn, Sail Armv9.4-A, SoftFloat) | `Arm64/Testing/Harness/{TestCase,Compare,DifferentialEval,FpEval,Serve}.lean`, `Arm64/Testing/Generators/TrustedSuite.lean` | Compare `execInst` and `Float.lean` against independent external oracles. |
| `qemu-aarch64` ELF loader, syscall, and end-to-end binary differential suites | [`Arm64/Testing/ElfLoaderDiff/`](./Testing/ElfLoaderDiff/README.md), [`Arm64/Testing/SyscallDiff/`](./Testing/SyscallDiff/README.md), [`Arm64/Testing/ProcessE2E/`](./Testing/ProcessE2E/README.md) | Validate `ElfImage.loadState` and `execSyscall` empirically against `qemu-aarch64` and Linux `7.3`. |

See [`TESTING.md`](./TESTING.md) and [`Testing/README.md`](./Testing/README.md) for how these layers fit together.
