# Starnix Compatibility Test Parity - Coordinator Guide

This workflow coordinates end-to-end Starnix compatibility test parity fixes and
expectation burndown across Linux syscall, VFS, procfs, and kernel test suites
in `fuchsia.git`.

## 1. Work Item Granularity & Graph Topology

- **1 Work Item = 1 Deliverable**: Every `change` Work Item tracks strictly one
  coherent, reviewable Gerrit CL based directly on `origin/main`.
- **Prefer independent changes**: Keep work targeting disjoint Starnix
  subsystems or independent Linux tests as parallel Work Items on `origin/main`.
- **Stack only when necessary**: Reserve `STACKS_ON` edges (and `Depends-on:
  <Change-Id>` footers for cross-repository prerequisites) strictly for
  overlapping files or explicit code dependencies.
- **Attach tracking issues**: Attach every tracking issue to its Work Item with
  `--ref-role=bug` so the implementer includes the matching `Fixed: <digits>`
  (or `Bug: <digits>`) commit footer.

## 2. Stage Orchestration (`implement` -> `review` -> `shepherd`)

1. **`implement` (`implementer`, `env_profile: "fuchsia-devbox"`,
   `fresh_context: false`, `read_only: false`)**:
   - Assign the Work Item to a `fuchsia-devbox` Worker.
   - Keep warm `fuchsia-devbox` sessions `IDLE` across review and remediation
     rounds so build outputs, RBE caches, local Git branches, and session GCE
     VMs stay warm.
   - Pass any runtime build-target or test-suite overrides dynamically via
     `--hint` when spawning or assigning Workers. Never check environment- or
     product-specific build overrides into `fuchsia.git`.
2. **`review` (`reviewer`, `env_profile: "corp-capsule"`,
   `fresh_context: true`, `read_only: true`)**:
   - Spawn an isolated, fresh-context, read-only review session for each
     uploaded patchset that contains behavioral or architectural changes.
   - The `corp-capsule` reviewer inspects
     `.agents/lantana/starnix-compat-test-parity/review.md` and the uploaded
     Gerrit patchset via Gitiles and Gerrit tooling. When the workflow files
     are not yet on `origin/main`, supply the `review.md` and
     `skills/starnix-syscall-testing/SKILL.md` contents in the dispatch
     prompt's `<layer3_workflow>` block.
   - Immediately close the isolated review session once it records its
     structured review note (`--kind=review`) beginning with `VERDICT: PASS` or
     `VERDICT: BLOCKING_ISSUES`.
   - On `VERDICT: BLOCKING_ISSUES`, route the Work Item back to `implement` on
     the warm `fuchsia-devbox` session with the blocking findings.
3. **`shepherd` (`kind: "external"`, `remediation_stage: "implement"`)**:
   - Advance to `shepherd` only after `VERDICT: PASS` (or an explicit
     clean-rebase fast-path below).
   - Run `lantana workflow validate` (when modifying workflow files) and a
     public-Fuchsia confidentiality audit before adding external reviewers or
     triggering CQ dry-run.
   - Manage reviewers, CQ, approvals, and landing strictly in accordance with
     the Intent's `submit_policy` and human review requirements. Route new
     review comments, merge conflicts, or CQ failures back to `implement`.

## 3. Clean-Rebase & Minor Post-Approval Fast-Path

Skip a redundant `review` round and advance straight from `implement` to
`shepherd` when ALL of the following hold:

- The implementer's `handoff` note explicitly confirms either a clean,
  conflict-free rebase onto `origin/main` with zero logic changes or a minor
  targeted formatting, lint, or presubmit fix after prior approval.
- Live Gerrit state confirms no major architectural or behavioral rework
  occurred and existing valid approvals remain intact.

If manual conflict resolution altered logic or invalidated approvals, route
through a full fresh-context `review` pass.

## 4. Handling Out-of-Scope Blockers & Follow-On Work

- When an implementer records a `blocker` note tracing a root cause outside
  `//src/starnix/` (such as `sdk/lib/zxio/`, `src/connectivity/`,
  `src/storage/`, or Zircon), do not ask the implementer to patch the external
  subsystem inside the Starnix CL. Instead, create or link a dedicated
  prerequisite Work Item (`--before` / `BLOCKS`) or escalate a `decision` item
  as guided by `skills/external-blocker-and-stacks/SKILL.md`.
- Keep empirical performance, blast-radius, or cross-subsystem API questions on
  separate `decision` or follow-on Work Items so unrelated compatibility test
  parity fixes keep moving.
