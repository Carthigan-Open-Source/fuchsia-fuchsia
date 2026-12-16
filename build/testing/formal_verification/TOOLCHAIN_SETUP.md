# Formal Verification Toolchain Setup

This guide documents the known-good versions of **Charon**, **Aeneas**,
**Lean 4**, **mathlib**, and **nightly Rust** used to run Fuchsia's Rust +
Lean 4 formal verification tests locally.

You may place the downloaded binaries and libraries in any directory on your
machine; the verification runner discovers them through four environment
variables (`LEAN_BIN_DIR`, `AENEAS_BIN_DIR`, `AENEAS_LEAN_DIR`, and
`CHARON_RUST_TOOLCHAIN_DIR`).

## Known-Good Pinned Versions

| Component | Version / Tag | Notes |
| :--- | :--- | :--- |
| **Aeneas + Charon** | `nightly-2026.11.09-5a392f4` | Bundles `aeneas`, `charon` (commit `454586e9`), `charon-driver`, and prebuilt `backends/lean/.lake/build`. |
| **Lean 4** | `v4.35.0` (commit `eb6cafb7`) | Ships `lean`, `lake`, and `leanchecker` (which supports `--fresh`). |
| **mathlib4** | `v4.35.0` | Prebuilt `.olean` cache fetched via `lake exe cache get`. |
| **Rust (for Charon)** | `nightly-2026-09-17` | Requires components `rustc-dev`, `llvm-tools`, and `rust-src`. |

## 1. Download Aeneas and Charon

Fetch the archive for your host platform from the
[`AeneasVerif/aeneas` `nightly-2026.11.09-5a392f4` release](https://github.com/AeneasVerif/aeneas/releases/tag/nightly-2026.11.09-5a392f4)
and unpack it into a directory of your choice (`<AENEAS_DIR>`):

- Linux x86\_64: `aeneas-linux-x86_64.tar.gz`
- Linux arm64: `aeneas-linux-aarch64.tar.gz`
- macOS arm64: `aeneas-macos-aarch64.tar.gz`

For example, on Linux x86\_64:

```bash
mkdir -p "<AENEAS_DIR>"
curl -fL -o /tmp/aeneas.tar.gz \
  https://github.com/AeneasVerif/aeneas/releases/download/nightly-2026.11.09-5a392f4/aeneas-linux-x86_64.tar.gz
tar -xzf /tmp/aeneas.tar.gz -C "<AENEAS_DIR>"
rm -f /tmp/aeneas.tar.gz
```

The unpacked directory contains `aeneas`, `charon`, `charon-driver`, and
`backends/lean/` (with prebuilt `backends/lean/.lake/build/`).

## 2. Download Lean 4 (`v4.35.0`)

Fetch the archive for your host platform from the
[`leanprover/lean4` `v4.35.0` release](https://github.com/leanprover/lean4/releases/tag/v4.35.0)
(commit `eb6cafb7`) and unpack it into a directory of your choice (`<LEAN_DIR>`):

- Linux x86\_64: `lean-4.35.0-linux.tar.zst`
- Linux arm64: `lean-4.35.0-linux_aarch64.tar.zst`
- macOS arm64: `lean-4.35.0-darwin_aarch64.tar.zst`
- macOS x86\_64: `lean-4.35.0-darwin.tar.zst`

For example, on Linux x86\_64:

```bash
mkdir -p "<LEAN_DIR>"
curl -fL -o /tmp/lean4.tar.zst \
  https://github.com/leanprover/lean4/releases/download/v4.35.0/lean-4.35.0-linux.tar.zst
tar --zstd -xf /tmp/lean4.tar.zst -C "<LEAN_DIR>" --strip-components=1
rm -f /tmp/lean4.tar.zst
```

Verify that `<LEAN_DIR>/bin` contains `lean`, `lake`, and `leanchecker`:

```bash
"<LEAN_DIR>/bin/lean" --version
# Expected: Lean (version 4.35.0, ..., commit eb6cafb7..., Release)
```

## 3. Fetch Prebuilt mathlib `v4.35.0` `.olean` Cache

Run `lake exe cache get` once inside `<AENEAS_DIR>/backends/lean` with Lean
`v4.35.0` on `PATH` so Lake downloads prebuilt mathlib `v4.35.0` `.olean` files
rather than building mathlib from source:

```bash
(cd "<AENEAS_DIR>/backends/lean" && PATH="<LEAN_DIR>/bin:$PATH" lake exe cache get)
```

## 4. Install the Charon Nightly Rust Toolchain

Install `nightly-2026-09-17` with `rustc-dev`, `llvm-tools`, and `rust-src`
using `rustup`:

```bash
rustup toolchain install nightly-2026-09-17 --component rustc-dev,llvm-tools,rust-src
```

Locate the installed toolchain root directory (`<CHARON_RUST_TOOLCHAIN_DIR>`),
which is the parent of `bin/rustc`:

```bash
dirname "$(dirname "$(rustup which --toolchain nightly-2026-09-17 rustc)")"
```

## 5. Export Environment Variables and Run Verification Tests

Export the four toolchain directory variables pointing to your chosen
locations:

```bash
export LEAN_BIN_DIR="<LEAN_DIR>/bin"
export AENEAS_BIN_DIR="<AENEAS_DIR>"
export AENEAS_LEAN_DIR="<AENEAS_DIR>/backends/lean"
export CHARON_RUST_TOOLCHAIN_DIR="<CHARON_RUST_TOOLCHAIN_DIR>"
```

`scripts/hermetic-env` forwards these four variables automatically, so you do
not need to pass `-e` to `fx`. Run verification tests with their full Bazel
labels (this works in any build directory without `fx add-host-test`):

```bash
fx test --host //src/starnix/lib/ebpf/verification:ebpf_verification_test
fx test --host //src/sys/pkg/lib/fuchsia-merkle/verification:fuchsia_merkle_verification_test
```

Pass `-o` to stream extraction, Lake build, `#print axioms`, and
`leanchecker --fresh` progress live (expect ~6 minutes for
`fuchsia_merkle_verification_test` and ~20-25 minutes for
`ebpf_verification_test`).

### Toolchain Resolution Precedence & Skip Behavior

`build/testing/formal_verification/extraction.py` resolves toolchains in the
following order:

1. Explicit CLI flags (`--lean-bin-dir`, `--aeneas-bin-dir`,
   `--aeneas-lean-dir`, `--charon-rust-toolchain-dir`).
2. Environment variables (`LEAN_BIN_DIR`, `AENEAS_BIN_DIR`, `AENEAS_LEAN_DIR`,
   `CHARON_RUST_TOOLCHAIN_DIR`).
3. In-tree prebuilts under `$FUCHSIA_DIR/prebuilt/third_party/`, if present.

If only a subset of explicit flags or environment variables is set, or if any
configured binary or directory is missing, the runner fails immediately instead
of silently skipping.

When no toolchains are configured locally, running a verification test via
`fx test --host` runs static Lean construct checks, prints setup instructions,
and exits with code `77`, which `fx test` reports as `SKIPPED` (never `PASSED`).

## Anneal

`anneal_verification_test` targets need four components. Anneal pins Lean `v4.35.0` and deliberately ignores ambient `LEAN_BIN_DIR` in
favor of `ANNEAL_LEAN_BIN_DIR` or elan so it stays decoupled from the legacy
harness.

| Component | Version | Default location |
| :--- | :--- | :--- |
| **`cargo-anneal`** | A release with Profile v2 support for structs, `Vec`/`Box` allocation contracts, intra-crate calls, fixed arrays, and the `core` scalar, `Range`, and `Option` contracts | `cargo-anneal` on `PATH` |
| **`anneal-rustc-capture`** | Built from the same revision as `cargo-anneal` | Next to `cargo-anneal` |
| **Rust sysroot** | `nightly-2026-05-31` (`rustc` commit `f8a08b688`) | The Anneal package root if `cargo-anneal` is in its `bin/`, else `~/.rustup/toolchains/nightly-2026-05-31-x86_64-unknown-linux-gnu` |
| **Lean 4** | `v4.35.0` | `~/.elan/toolchains/leanprover--lean4---v4.35.0/bin/lean` |

Anneal runs only on linux-x64, and needs `bwrap` (with unprivileged user
namespaces) or a Landlock LSM for its elaboration sandbox.

The Anneal CIPD package pinned in `//manifests/prebuilts` (fetched with
`jiri init -fetch-optional=formal_verification`) bundles `cargo-anneal`,
`anneal-rustc-capture`, and its sysroot, but it predates Profile v2, Lean `v4.35.0`, and `--olean-cache-dir` support. Until
it is re-rolled, build Anneal from a `google/anneal` revision that includes
that support:

```bash
rustup toolchain install nightly-2026-05-31 --component rustc-dev,llvm-tools,rust-src
elan toolchain install leanprover/lean4:v4.35.0
cd "<ANNEAL_DIR>"  # Root of the google/anneal checkout.
cargo build --release --locked -p cargo-anneal --bin cargo-anneal --no-default-features
SYSROOT="$(rustup run nightly-2026-05-31 rustc --print sysroot)"
RUSTFLAGS="-Clink-arg=-Wl,-rpath,$SYSROOT/lib" \
  cargo +nightly-2026-05-31 build --release --locked -p anneal-rustc-capture --bins
```

Put the directory containing both binaries on your `PATH`; the defaults above
then find the sysroot and Lean. Run Anneal targets with their full Bazel labels:

```bash
export PATH="<ANNEAL_DIR>/target/release:$PATH"
fx test --host //<package>/verification/...  # once Anneal targets are added
```

To override a default, set `CARGO_ANNEAL_BIN` (alias
`ANNEAL_CARGO_ANNEAL_BIN`), `ANNEAL_CAPTURE_BIN`, `ANNEAL_RUST_SYSROOT`,
`ANNEAL_LEAN_BIN_DIR`, or `ANNEAL_OLEAN_CACHE_DIR` (when unset under Bazel,
`anneal_verify.py` passes `--olean-cache-dir $TEST_TMPDIR/anneal-olean-cache`
so sandboxes with a read-only `$HOME` do not fail). These variables reach the test
through `fx bazel test --test_env=...` or when the runner is invoked directly;
`scripts/hermetic-env` does not forward them through `fx test`, which forwards
only `PATH` and `HOME` from this list. If Anneal is configured only partially,
or a configured binary is missing, the runner fails instead of skipping.

Receipts from the pinned Lean are untainted. To use any other Lean build, set
`ANNEAL_ALLOW_UNPINNED_LEAN=1`; the runner then passes `--allow-unpinned-lean`
and expects a receipt tainted with `unpinned_lean`.
