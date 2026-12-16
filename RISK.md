# Risk Classification for Fuchsia

This file configures project-wide changelist (CL) risk classification for
`fuchsia.git` under [RFC-0289: Updated code review policy][rfc-0289].

Every CL is classified into one of three risk tiers (`Low`, `Medium`, or
`High`) using deterministic rules, directory `RISK.md` policies, and
model-based analysis:

- **High risk:** Requires `Code-Review=+2` from at least **two** human
  reviewers, including `OWNERS` approval covering all modified files. Any CL
  with a blocking `Agent-Code-Review=-1` vote also requires two human
  approvers.
- **Medium risk:** Requires `Agent-Code-Review=+1` and `Code-Review=+2` from at
  least **one** human `OWNER` covering all modified files (including
  self-approval by an `OWNER`), or `Code-Review=+2` from at least **two** human
  Committers with `OWNERS` coverage satisfied.
- **Low risk:** Identifies mechanical, non-behavioral changes unlikely to cause
  regressions. Zero-human submission for `Low` risk changes is currently not
  enabled; `Low` classifications are recorded for telemetry while following
  `Medium` human review requirements.

This root file intentionally omits a `min_risk` frontmatter floor so the
classifier continues to record `Low` telemetry alongside `Medium` and `High`
classifications. When multiple `RISK.md` files apply to a CL, or when a human
sets the Gerrit `Risk` label, the highest risk tier governs. `API-Review`,
`xReview`, `Commit-Queue`, and license compliance requirements are unchanged
and remain enforced by humans.

## High Risk Criteria

Classify a CL as **High** risk when any of the following apply:

### Governance, Review Policy, and Agent Configuration

Changes that create, modify, or delete repository governance or review/agent
configuration files are deterministically **High** risk and evaluated against
the base revision:

- `{**/,}RISK.md`, `{**/,}REVIEW.md`, and `{**/,}REVIEW.*.md`
- `{**/,}OWNERS`
- `{**/,}SKILL.md`, `{**/,}AGENTS.md`, `CIDER_AGENT.md`, and `{**/,}.agents/**`
  (including `.agents/code-review/agent_configs.textproto`,
  `.agents/skills.json`, `.agents/workflows.json`, and `.agents/workflows/**`)
- `docs/contribute/governance/**`
- Repository-wide static analysis and presubmit policy (`shac.star`,
  `shac.textproto`, `scripts/shac/**`)

### Security Policy, Capability Routing, and Scrutiny Goldens

- Security subsystem and policy definitions under `src/security/**` (including
  `src/security/policy/**`), `src/lib/security/**`,
  `src/lib/webpki-roots-fuchsia/**`, and `sdk/fidl/fuchsia.security.keymint/**`
- Product security verification and golden allowlists under
  `bundles/assembly/scrutiny/**` (including
  `bundles/assembly/scrutiny/kernel_goldens/**`),
  `build/bazel_sdk/bazel_rules_fuchsia/fuchsia/private/assembly/goldens/**`,
  `tools/cmc/build/restricted_features/security_owned/**`,
  `src/session/bin/session_manager/meta/session_manager.cml.golden`, and
  `tools/botanist/targets/emu_net_allowlist/**`
- Any change that broadens privileged capability routing, weakens component
  sandboxing, disables security checks, or exposes `eng`-only capabilities on
  `user` or `userdebug` builds

### Cryptography, Verified Boot, Firmware, and Trusted Execution

- Kernel and userspace cryptographic primitives, entropy/PRNG sources, key
  management, TLS/PKI trust anchors, verified boot, bootloaders, and TEE
  interfaces, including:
  - `zircon/kernel/lib/crypto/**` and `src/tests/kernel_cprng/**`
  - `src/firmware/**` (including `src/firmware/avb_keys/**`, `gigaboot/**`, and
    `paver/**`) and `src/tee/**`
  - `third_party/boringssl/**`, `third_party/tink-cc/**`,
    `third_party/openssl-ecjpake/**`, and security-owned cryptographic crates
    under `third_party/rust_crates/vendor/**`

### Kernel, Syscall ABI, and Core System Isolation Boundaries

- Zircon kernel core (`zircon/kernel/**`), including virtual memory, address
  spaces, scheduler/synchronization primitives, handle/dispatcher lifetimes,
  exception handling, and architecture or `phys` boot code
- Zircon syscall ABI and vDSO surface (`zircon/vdso/**`,
  `zircon/system/public/zircon/**`, `sdk/rust/zx-types/**`)
- Core userspace isolation, verified delivery, and storage integrity
  boundaries:
  - `src/sys/component_manager/**` capability enforcement and namespace/sandbox
    construction
  - `src/starnix/**` security and kernel boundary logic (`lib/selinux/**`,
    `modules/selinuxfs/**`, `lib/ebpf/**`, user-memory accessors, Linux UAPI
    ABI contracts, and lock-ordering invariants)
  - `src/sys/pkg/**` verified package delivery and Merkle verification
    (`fuchsia-merkle`)
  - `src/storage/fxfs/**` encryption, key wrapping, and on-disk format
    migrations

### Cross-OWNERS, Public SDK/API, Toolchain, and Compliance Changes

- Changes spanning disjoint subsystem `OWNERS` boundaries whose interaction
  benefits from independent domain review
- Breaking or non-trivial public SDK, partner FIDL ABI/API, or compatibility
  history changes (`sdk/fidl/**`, `sdk/history/**`, `sdk/manifests/**`,
  `sdk/ctf/**`, `build/sdk/**`)
- Global build, compiler, sanitizer, or linker configuration changes under
  `build/config/**`
- New third-party dependency intake, repository manifest updates, or open-source
  license compliance policy/metadata changes (`manifests/**`, `.gitmodules`,
  `build/licenses/**`, `tools/check-licenses/**`, `{**/,}README.fuchsia`,
  `{**/,}*LICENSE*`, `{**/,}*LICENCE*`, `{**/,}*NOTICE*`, `{**/,}*COPYRIGHT*`,
  `{**/,}*COPYING*`)
- Non-trivial `unsafe` Rust or low-level C/C++ pointer/lifetime/concurrency
  changes across IPC, DMA, or FFI trust boundaries

## Medium Risk Criteria

Classify a CL as **Medium** risk when it requires human engineering judgement
by a domain `OWNER`, does not trigger any **High** risk criterion above or in a
subdirectory `RISK.md`, and a second human reviewer is unlikely to catch
substantive defects beyond `Agent-Code-Review=+1` and one `OWNER`:

- Self-contained feature additions, bug fixes, and refactors within a single
  subsystem's `OWNERS` boundary
- Localized driver, component, library, developer tool (`ffx`, `fx`), or
  diagnostic updates paired with unit or integration tests
- Target-scoped `BUILD.gn`, `BUILD.bazel`, `.cml`, or internal FIDL updates
  that preserve existing security and compatibility invariants
- Adding, updating, or deflaking unit, integration, or end-to-end tests

## Low Risk Criteria

Classify a CL as **Low** risk only when it is mechanical or non-behavioral and
cannot alter runtime semantics, build outputs, ABI, or governance policy:

- Documentation prose, code comments, and typo or formatting fixes outside
  governance and security policy files
- Removing dead comments or unused local symbols in non-critical leaf targets
  with no behavioral impact, or clean reverts that do not touch governance or
  security policy files
- Machine-checked formal proof scripts explicitly scoped as low risk by a
  subdirectory `RISK.md` (such as `verification/proof/RISK.md` when
  `verification/spec/` is untouched)

## Directory Overrides and Human Escalation

- **Subdirectory `RISK.md` files:** Directory `OWNERS` can place a `RISK.md`
  file in any subdirectory to set a deterministic floor in YAML frontmatter
  (for example, `min_risk: high`) and document subsystem-specific risk signals
  in prose. When a CL touches multiple directories, the highest applicable risk
  tier wins.
- **Human escalation:** Any reviewer or author can set the `Risk` label on a
  Gerrit CL to escalate its risk tier. Submission rules enforce the maximum of
  the human vote and the classifier assessment. Under Gerrit's current `Risk`
  label `copyCondition`, human `Risk` votes copy across no-code-change and
  trivial-rebase uploads but reset on code-changing patchsets, so escalations
  must be re-applied after code changes unless `All-Projects` `copyCondition`
  is updated or the classifier carries them forward.

[rfc-0289]: /docs/contribute/governance/rfcs/0289_code_review_policy.md
