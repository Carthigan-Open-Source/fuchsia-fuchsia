# Fuchsia Rust Formal Verification Infrastructure

This directory contains the shared Bazel/GN build rules, ownership configuration,
and Python verification runner for formally verifying pure-safe-Rust core crates
in Fuchsia using **Charon**, **Aeneas**, and **Lean 4**.

## Standard Directory Layout

A formally verified Rust component in Fuchsia is organized around a pure,
`#![forbid(unsafe_code)]` Rust `<crate>-core` crate paired with a sibling
`verification/` directory:

```text
<component>/
├── core/                         # Pure-safe-Rust core crate
│   ├── BUILD.bazel
│   └── src/
│       └── lib.rs
└── verification/
    ├── BUILD.bazel               # Invokes rust_lean_verification_test(...)
    ├── OWNERS                    # Includes /build/testing/formal_verification/VERIFICATION_OWNERS
    ├── REVIEW.md                 # Agentic & human code review rules for spec/ and proof/
    ├── README.md                 # Crate-specific overview (references this README)
    ├── lakefile.lean             # Lake package wiring
    ├── spec/                     # 🔒 SECURITY-CRITICAL (High risk)
    │   ├── RISK.md               # Sets min_risk: high and explains specification risks
    │   ├── Assumptions.lean      # Assumptions on external traits, callers & host ABI
    │   ├── Spec.lean             # Safety & functional specification of the crate
    │   └── Contract.lean         # Top-level theorem statements + `#print axioms`
    └── proof/                    # 🔧 ENGINEER-EDITABLE (Low risk)
        ├── RISK.md               # Explains why machine-checked proof edits are low risk
        └── Proof.lean            # Auxiliary invariants, lemmas, and proof bodies
```

## Key Design Principles

### 1. Governance via `VERIFICATION_OWNERS`, `RISK.md`, and `REVIEW.md`

- Every `verification/OWNERS` file includes
  [`VERIFICATION_OWNERS`](./VERIFICATION_OWNERS) via
  `include /build/testing/formal_verification/VERIFICATION_OWNERS` so
  maintainers of the formal verification infrastructure can update verification
  packages across the source tree alongside local subsystem `OWNERS`.
- `spec/RISK.md` sets `min_risk: high` and classifies all changes to `spec/` as
  **High risk** requiring expert human review.
- `proof/RISK.md` explains why proof-only changes under `proof/` are **Low risk**
  (because the Lean 4 kernel, `#print axioms`, and `lean4checker` mechanically
  verify the proof against the unchanged specification in `spec/`).
- `verification/REVIEW.md` instructs the code review agent to verify that every
  formal statement in `spec/` matches its paired `**Informal**:` English
  docstring and preserves strict layering between `Assumptions.lean`,
  `Spec.lean`, `Contract.lean`, and `Proof.lean`.

### 2. Separation of Trusted Computing Base (`spec/`) vs. Proofs (`proof/`)

| File | Risk Tier | Role & Import Rules |
| :--- | :--- | :--- |
| `spec/Assumptions.lean` | **High risk** | Formalizes assumptions about external dependencies (traits implemented outside `core/`, caller preconditions, host ABI layout). May import `Extracted` and `Aeneas`; **must never** import `Spec`, `Proof`, or `Contract`. |
| `spec/Spec.lean` | **High risk** | Formalizes the intrinsic safety and functional specification of the core crate. May import `Assumptions`, `Extracted`, and `Aeneas`; **must never** import `Proof` or `Contract`. |
| `spec/Contract.lean` | **High risk** | States the top-level theorems linking `Extracted` functions to `Assumptions` and `Spec`, delegates proof bodies (`:= by exact ...`) to `Proof.lean`, and emits `#print axioms` for every theorem. |
| `proof/Proof.lean` | **Low risk** | Contains engineer-editable inductive invariants, helper lemmas, and tactic scripts. Even an untrusted edit to `proof/Proof.lean` cannot weaken a theorem in `spec/Contract.lean`. |

### 3. Mandatory `**Informal**:` English Docstrings in `spec/`

Every top-level `structure`, `inductive`, `class`, `def`, `abbrev`, `theorem`,
and `lemma` in `spec/Assumptions.lean`, `spec/Spec.lean`, and
`spec/Contract.lean` must be immediately preceded by a `/-- ... -/` doc comment
containing an explicit `**Informal**:` section written in clear, precise English.

- **Human reviewers** read the `**Informal**:` English statements to judge
  whether external assumptions are realistic and whether the safety specification
  is complete.
- **Coding agents** check that each formal Lean statement faithfully matches the
  intent of its `**Informal**:` English statement.

## Running Verification Tests

See [`TOOLCHAIN_SETUP.md`](./TOOLCHAIN_SETUP.md) for the exact pinned versions
of Charon, Aeneas, Lean 4, mathlib, and nightly Rust, and instructions for
downloading them into any directory of your choice.

Once the toolchains are installed, export the four toolchain environment
variables (`scripts/hermetic-env` forwards them automatically without `-e`) and
run any verification target using its full Bazel label (which works in any
build directory without `fx add-host-test`):

```bash
export LEAN_BIN_DIR="<LEAN_DIR>/bin"
export AENEAS_BIN_DIR="<AENEAS_DIR>"
export AENEAS_LEAN_DIR="<AENEAS_DIR>/backends/lean"
export CHARON_RUST_TOOLCHAIN_DIR="<CHARON_RUST_TOOLCHAIN_DIR>"

fx test --host //src/starnix/lib/ebpf/verification:ebpf_verification_test
fx test --host //src/sys/pkg/lib/fuchsia-merkle/verification:fuchsia_merkle_verification_test
```

When toolchains are configured, the runner extracts `Extracted.lean` on the fly
via Charon + Aeneas, builds the Lake package, audits `#print axioms`, and
replays `Contract` with `leanchecker --fresh` (or `lean4checker --fresh`). When
toolchains are not configured locally, `fx test --host` runs static Lean
construct checks and reports `SKIPPED` (exit code `77`), never `PASSED`.

## Anneal Verification (Migration)

[Anneal](https://github.com/google/anneal) verifies the same
pure-Rust core crates without Charon/Aeneas extraction: `cargo-anneal` captures
the crate's MIR with a pinned `rustc` and checks a Lean 4 proof against the
reviewed specification under Anneal's trusted MIR semantics. Verification
packages migrate to it one unit at a time, alongside their Charon/Aeneas tests,
so proof coverage never drops.

`anneal_verification_test.bzl` defines `anneal_verification_test(...)`. Its
specification files live under package-local `spec/` and its proof files under
package-local `proof/`; Anneal derives Lean module names from those paths and
enforces at verification time that specifications never depend on proofs.
Anneal also runs Lean elaboration inside an OS sandbox (`linux_bwrap` or
`linux_landlock_seccomp`), checks that the proof's type is exactly the
generated claim, and rejects `sorry` and axioms beyond `propext`,
`Classical.choice`, and `Quot.sound`.

For staged Lean specifications and proofs not yet wired to
`anneal_verification_test`, `lean_source_audit_test.bzl` defines
`lean_source_audit_test(...)`, which runs `lean_source_audit_cli.py`
unconditionally whenever reached by CQ or `fx test --host` (never
skipping) to reject forbidden Lean constructs in package-local
`spec/` and `proof/` files.

Like the Charon/Aeneas runner, `anneal_verify.py` uses developer-installed
toolchains. When none is configured, or the host cannot run Anneal (only
linux-x64 with `bwrap` or Landlock is supported), it runs static Lean construct
checks and exits with code `77` locally (`SKIPPED` under `fx test`) or `0` on
CQ. See the Anneal section of [`TOOLCHAIN_SETUP.md`](./TOOLCHAIN_SETUP.md).
