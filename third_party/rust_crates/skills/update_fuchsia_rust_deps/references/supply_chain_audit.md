# Pre-execution supply-chain, safety, and temporal-bug audit reference

Use this reference from Step 4 of [`update-fuchsia-rust-deps`](../SKILL.md)
**right after `cargo update` (Step 3) and before running `fx
update-rustc-third-party` (Step 5), `fx clippy`, or `fx build`**.

## 1. Why the audit runs before vendoring or building

- `fx update-rustc-third-party` builds and runs
  `//tools/cargo-gnaw:cargo-gnaw-bin`, compiling any updated crates in
  `cargo-gnaw`'s dependency closure (including procedural macros such as
  `serde_derive` and `argh_derive`), and invokes `cargo check`
  (`BuildScript::execute`) on host `build.rs` scripts whenever `[gn.package]` is
  not yet populated.
- Procedural macro crates (`proc-macro = true` / `rustc_macro`) execute
  arbitrary code on the host during `fx clippy` and `fx build`.
- Unlike GN (`cargo-gnaw`), Bazel's `crates_vendor` (`rules_rust`) generates
  `cargo_build_script` targets and **executes upstream `build.rs` on the host by
  default** during Bazel builds / `fx build` unless `gen_build_script = False`
  is explicitly set in
  `build/bazel/update-rustc-third-party/crate_annotation_overwrites.bzl`.

## 2. Fetch, diff, and scan for hidden Unicode

First inspect `git diff third_party/rust_crates/Cargo.lock` to list every added
or updated crate. Fetch the `.crate` archive(s) without compiling anything, diff
against the in-tree `vendor/` directory, and run a programmatic check for
invisible Unicode characters (which terminal `git diff` hides or visually
reorders):

```posix-terminal
prebuilt/third_party/rust/linux-x64/bin/cargo fetch \
  --manifest-path third_party/rust_crates/Cargo.toml

(
  set -euo pipefail
  CRATE="<crate>"
  OLD_VER="<old_version>"
  NEW_VER="<new_version>"
  TMP_NEW=$(mktemp -d)
  trap 'rm -rf "$TMP_NEW"' EXIT
  CRATE_TAR=$(ls -t "${CARGO_HOME:-$HOME/.cargo}"/registry/cache/*/"${CRATE}-${NEW_VER}.crate" | head -n 1)
  tar -xzf "$CRATE_TAR" -C "$TMP_NEW"
  OLD_DIR="third_party/rust_crates/vendor/${CRATE}-${OLD_VER/+/-}"
  # Skip Fuchsia-generated files in old_d only (so any upstream BUILD.bazel or
  # OWNERS in new_d stays visible), plus files stripped on vendor and noisy
  # Cargo.lock (git diff --no-index ignores pathspec exclusions).
  ./scripts/fuchsia-vendored-python -c '
import pathlib, subprocess, sys, unicodedata
old_d, new_d = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
if not old_d.is_dir(): sys.exit(f"Missing old directory: {old_d}")
if not new_d.is_dir(): sys.exit(f"Missing extracted directory: {new_d}")
SKIP_OLD = {"BUILD.bazel", ".cargo-checksum.json", "OWNERS"}
SKIP_COMMON = {"Cargo.lock", ".gitignore", ".gitattributes"}
of = {str(p.relative_to(old_d)) for p in old_d.rglob("*") if p.is_file() and p.name not in (SKIP_OLD | SKIP_COMMON)}
nf = {str(p.relative_to(new_d)) for p in new_d.rglob("*") if p.is_file() and p.name not in SKIP_COMMON}
print("Added:", sorted(nf - of), "\nRemoved:", sorted(of - nf), flush=True)
for rel in sorted(of & nf):
    if (old_d / rel).read_bytes() != (new_d / rel).read_bytes():
        subprocess.run(["git", "--no-pager", "diff", "--no-index", "--", str(old_d / rel), str(new_d / rel)])
for rel in sorted(nf - of):
    subprocess.run(["git", "--no-pager", "diff", "--no-index", "--", "/dev/null", str(new_d / rel)])
hits = [f"{p}:{i}: U+{ord(c):04X}" for p in sorted(new_d.rglob("*")) if p.is_file()
        for i, l in enumerate(p.read_bytes().decode("utf-8", "ignore").splitlines(), 1)
        for c in l if unicodedata.category(c) == "Cf" or 0xE0000 <= ord(c) <= 0xE007F]
if hits: sys.exit("Suspicious Unicode:\n" + "\n".join(hits))
' "$OLD_DIR" "$TMP_NEW/${CRATE}-${NEW_VER}"
)
```

Edge cases when running the diff above:

- **SemVer build metadata (`+`):** `update-rustc-third-party` replaces `+` with
  `-` in `vendor/` directory names (for example,
  `vendor/wasi-0.11.0-wasi-snapshot-preview1`), whereas `.crate` archives retain
  `+`.
- **Brand-new crates:** If no prior `vendor/<crate>-*` directory exists (a new
  transitive crate or OSRB-approved addition), inspect all files under
  `$TMP_NEW/${CRATE}-${NEW_VER}` directly instead of running `git diff`.
- **Patched or unforked crates (`forks/` or `ask2patch/`):** Point `OLD_DIR` at
  `third_party/rust_crates/forks/<dir>` or
  `third_party/rust_crates/ask2patch/<crate>` when auditing updates or unforks.
- **Auditing after `fx update-rustc-third-party` has already removed `<old>`:**
  Extract `JIRI_HEAD:third_party/rust_crates/vendor/<crate>-<old_dir_ver>` with
  `git archive` into a temporary directory and diff against
  `third_party/rust_crates/vendor/<crate>-<new_dir_ver>`.

## 3. Audit checklist

Audit **all** changed and added crates in the update against this checklist:

1.  **Provenance & manifest metadata (`.cargo_vcs_info.json`, `Cargo.toml`):**
    Verify `.cargo_vcs_info.json` contains a clean upstream commit `sha1` (flag
    missing VCS info or `"dirty": true` tarballs). Inspect `Cargo.toml` for
    unexpected changes to `authors`, `repository`, `links`, `proc-macro = true`,
    custom target paths (`[lib] path`, `[[bin]] path`, `build = "..."`), default
    features, `[dependencies]`, `[build-dependencies]`, or target-specific
    dependencies. If `repository` or the upstream org changed, verify crates.io
    `/owners` and `trustpub_data` (OIDC Trusted Publishing provenance).
2.  **Host execution surface (`proc-macro` & `build.rs`):** Read 100% of changed
    lines in procedural macro crates (`rustc_macro`) and in any added or
    modified `build.rs`, `build/`, or custom `build = "..."` scripts before
    running `fx update-rustc-third-party` or building. Even when
    `gen_build_script = False` disables Bazel host execution, tampered build
    scripts remain a primary indicator of a compromised crates.io release.
3.  **Full crate source & red-flag scan (all `.rs` and build-script files):**
    Review all production source changes (including added files listed by the
    script) across the entire crate (not only `src/`, as crates may place entry
    points at the crate root or custom paths, and never rely solely on
    `CHANGELOG.md` or `--stat`; if a release applies sweeping `rustfmt`
    reformatting, format temporary copies of both trees with `rustfmt` before
    diffing to isolate semantic changes) for:
    - **Trojan Source / hidden Unicode:** Bidirectional control, zero-width, and
      other Unicode format (`Cf`) characters (including `U+200B`..`U+200F`,
      `U+202A`..`U+202E`, `U+2066`..`U+2069`, `U+FEFF`) plus Unicode Tag
      characters (`U+E0000`..`U+E007F`), verified via the Python scan above.
    - **Unexplained capabilities or payloads:** Unexpected network, process,
      environment, or filesystem calls (`std::net`, `std::process::Command`,
      `std::env`, `std::fs`, dynamic library loading), obfuscated string/byte
      literals, or binary blobs via `include_bytes!` / `include_str!`.
    - **Memory-safety changes:** New or expanded `unsafe` blocks, inline
      assembly (`asm!`, `global_asm!`), `mem::transmute`, or raw pointer
      arithmetic, confirming safety invariants remain sound.
    - **Temporal, concurrency, and state-machine bugs:** Review modified
      synchronization, locking, atomic, filesystem, and async state-machine
      code for newly introduced regressions, including:
      - *Deadlocks and livelocks:* changed lock-acquisition ordering, holding
        locks across `.await` points or re-entrant callbacks/destructors,
        busy-wait or CAS loops without guaranteed progress, and missed wakeups
        or lost notifications (for example, `Waker` registration racing with
        state checks or `Condvar`/event waits).
      - *TOCTOU and atomicity/ordering races:* check-then-act sequences on
        filesystem paths, descriptors, or shared state across lock releases;
        weakened atomic `Ordering` (`SeqCst`/`AcqRel`/`Acquire`/`Release`
        relaxed to `Relaxed`); or split read-modify-write transitions that can
        drop concurrent updates.
      - *Async polling, termination, and cancellation regressions:*
        `Future::poll` or `Stream::poll_next` returning `Poll::Ready(None)`
        prematurely while a sibling stream is still `Poll::Pending`, polling
        inner futures/streams after completion, dropping or failing to register
        wakers when returning `Poll::Pending`, non-cancel-safe state
        transitions across `.await`, or unwind/panic cleanup paths that leak or
        double-drop task state.
4.  **Default reporting, stop-on-suspicion, and hold-off on regressions:**
    Always include a concise per-crate audit summary (covering provenance,
    security/safety, and any concurrency or temporal review) when reporting
    update results to the user.
    - **Supply-chain red flags:** If anything suspicious, obfuscated, or
      unexplainable appears, **stop immediately** (do **not** run `fx
      update-rustc-third-party`, `fx clippy`, `fx build`, or upload to Gerrit)
      and report the exact file and lines to the user.
    - **Non-malicious temporal, concurrency, or soundness regressions:** If the
      diff introduces a concrete deadlock, livelock, TOCTOU/ordering race,
      async/state-machine regression, or unsound `unsafe` / memory-safety
      regression, **stop immediately before Step 5** (do **not** run `fx
      update-rustc-third-party`, `fx clippy`, or `fx build`). Check whether
      upstream already tracks a fix and assess exposure **statically** (via
      `Cargo.toml`, `Cargo.lock`, and `git grep` across `//` and
      `//vendor/google`, without vendoring or building). Whenever the affected
      code is compiled under Fuchsia's enabled features or target platforms
      (even if no current in-tree caller invokes the broken API yet), **hold
      off by default** unless the user explicitly chooses to proceed: reset the
      checkout with `git reset --hard JIRI_HEAD` (plus `git clean -fd` if any
      untracked files or `vendor/<crate>-<new_version>/` directories were
      created) rather than vendoring a known-broken release or adding an
      unnecessary `forks/` patch, document the finding on the tracking bug, and
      report the exact lines and impact to the user. If the regression is
      strictly isolated to code excluded from Fuchsia's build (for example,
      disabled Cargo features or unused platforms), document it in the audit
      summary before proceeding.
