# Starnix eBPF Agent Guide

This guide captures invariants for `//src/starnix/lib/ebpf/`, building on
[`//AGENTS.md`](../../../../AGENTS.md) and
[`//src/starnix/AGENTS.md`](../../AGENTS.md).

## Formal Verification (`ebpf_core`)

- **Read verification docs before changing `core/`**: `ebpf_core`
  (`core/src/**`) is formally verified by Lean 4 in `verification/`. Read
  [`verification/README.md`](verification/README.md),
  [`verification/REVIEW.md`](verification/REVIEW.md), and
  [`//build/testing/formal_verification/README.md`][fv-readme] first.
- **Keep `ebpf_core` in the Charon/Aeneas Rust subset**:
  - Preserve `#![no_std]` and `#![forbid(unsafe_code)]`, and keep `ebpf_core`
    free of external crate dependencies (`core` and `alloc` only; no `deps` or
    `proc_macro_deps` in `BUILD.bazel`). Adding crate dependencies builds under
    `fx build` and passes toolchain-absent CQ while breaking standalone
    `charon rustc` extraction.
  - Avoid `Iterator` / `for`-loop trait machinery and stdlib combinators that
    cause Aeneas to emit `axiom`s rejected by the verification runner (e.g.,
    `.chain()` / `core::iter::Chain`); prefer small manual index-based `while`
    loops and `Vec`-backed collections over `BTreeSet`/`BTreeMap`.
- **Keep `verification/`, `BUILD.bazel`, and `BUILD.gn` in sync**:
  - Update `verification/proof/` when modifying `core/`. Leave
    `verification/spec/` untouched unless intentionally changing the formal
    contract (`min_risk: high`; requires matching `**Informal**:` docstrings per
    `verification/REVIEW.md`).
  - When adding or removing files in `core/src/`, update `BUILD.bazel`
    (`exports_files` and `ebpf_core` `srcs`), sync `BUILD.gn` (below
    `## BAZEL2GN SENTINEL`) via `fx bazel2gn`, and update `crate_srcs` in
    `verification/BUILD.bazel`.
  - When adding or removing Lean files under `verification/proof/`, update
    `proof_lean` in `verification/BUILD.bazel` (unlike `lakefile.lean`, it
    enumerates proof modules explicitly for CQ checks and Lake staging).
- **Run formal verification locally**: When touching `core/` or `verification/`,
  configure toolchains per
  [`//build/testing/formal_verification/TOOLCHAIN_SETUP.md`][fv-setup] and run
  `fx test --host //src/starnix/lib/ebpf/verification:ebpf_verification_test`.
  When toolchains are absent, CQ runs only static Lean construct checks and
  passes (`0`) without running Charon/Aeneas extraction or Lean proofs (unlike
  local `fx test`, which reports `SKIPPED` / exit `77`); do not treat a green
  CQ run as verified proofs.

[fv-readme]: ../../../../build/testing/formal_verification/README.md
[fv-setup]: ../../../../build/testing/formal_verification/TOOLCHAIN_SETUP.md
