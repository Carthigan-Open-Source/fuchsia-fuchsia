# `Arm64/Trusted/Object/` — AArch64 Static Relocation Encodings

This directory defines (in the trusted computing base) the AArch64 static relocation word patchers and range predicates shared with `Arm64/Trusted/Process/`. Under `D11.A`, relocatable object placement and per-section atom realization live outside the TCB in untrusted [`ProofLib/Core/ObjUnit.lean`](../../../ProofLib/Core/ObjUnit.lean) and [`ProofLib/BV/RelocWords.lean`](../../../ProofLib/BV/RelocWords.lean).

| File | Key definitions | Read when |
| --- | --- | --- |
| [`Reloc.lean`](Reloc.lean) | `Obj.RelocKind`, `Obj.RelocEntry`, `Obj.SymCodeInfo`, `Obj.SymDataInfo`, `pageSize`, `bytesLE`, `pageOf`, `lo12Of`, `wordOfBytesLE`, `bytesOfWordLE`, `lookup`, `lookupUnique`, `branchWord` / `BranchInRange`, `adrpWord` / `AdrpInRange`, `adrWord` / `AdrInRange`, `lo12Word` / `Lo12Aligned`, `imm19Word` / `Imm19InRange`, `tstbr14Word` / `TstBr14InRange`, `Prel32InRange`, `Abs32InRange`, `TlsIeInRange`, `tlsieMovzWord`, `tlsieMovkWord`, `ldrToAddWord`, `isLdr64UnsignedWord` | auditing AArch64 static relocation word patchers, linker relaxation encodings, and immediate range predicates |

Per-section `Carbon.ObjLink` atom extraction, relocation/relaxation patching, and stock-linker static ELF placement matching are tested in [`tools/rust-obj2lean/src/untrusted_atoms/tests.rs`](../../../tools/rust-obj2lean/src/untrusted_atoms/tests.rs).
