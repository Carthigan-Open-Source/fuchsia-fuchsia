---
name: external-blocker-and-stacks
description: >
  Handling out-of-scope Fuchsia subsystem blockers, splitting stacked or
  parallel Work Items, posting honest Gerrit review replies, and escalating
  open design questions during Starnix compatibility test parity work. Use
  when a Starnix compatibility test parity bug traces outside //src/starnix or
  requires cross-CL sequencing or human decisions. Don't use for routine
  single-CL edits confined strictly to //src/starnix.
---

# Out-of-Scope Blockers, Work Item Splits & Review Hygiene

Keep every Starnix compatibility test parity CL tightly scoped to
`//src/starnix/` and escalate cross-subsystem dependencies cleanly through the
Lantana Work Item graph.

## 1. Single-Pass Trace for Out-of-Scope Fuchsia Subsystems

When root-cause analysis crosses from `//src/starnix/` into an external Fuchsia
subsystem (`sdk/lib/zxio/`, `src/connectivity/`, `src/storage/`, or Zircon):

1.  Perform **one** focused read-only trace across the boundary to identify:
    - The exact Starnix call site and Linux UAPI contract expected.
    - The exact FIDL method, Zircon syscall, or crate path/symbol returning the
      unexpected status or missing capability.
    - A minimal reproducer (failing kselftest, LTP, gVisor, or syscall test).
2.  **Stop before editing external subsystems**: Do not patch `sdk/lib/zxio/`,
    `src/connectivity/`, `src/storage/`, or Zircon inside a Starnix
    compatibility test parity Work Item, and do not add fake workarounds in
    Starnix to mask the missing contract.
3.  Record a structured `blocker` note on the Work Item:

    ```bash
    lantana item note --kind=blocker --body=- <<'EOF'
    Out-of-scope subsystem blocker: <subsystem path>
    Starnix entry point: <path:line> (<Linux syscall / behavior>)
    External boundary: <path:symbol> (<FIDL/Zircon behavior observed>)
    Reproducer: <test target and filter>
    Proposed prerequisite: <concise contract change needed>
    EOF
    ```

4.  Either split out a prerequisite Work Item (`--before`) or release/yield so
    the Coordinator can schedule the prerequisite in the right scope.

## 2. Splitting Multi-Subsystem Work & Stacking CLs

- **Default to parallel independent items**: Whenever parts touch disjoint
  subsystems or independent files, split with `--topology=PARALLEL` so each CL
  bases cleanly on `origin/main` and lands independently.
- **Reserve stacking strictly for overlapping files or code dependencies**:

  ```bash
  lantana item split <item-id> \
    --into="Prefactor: <prerequisite change>" \
    --into="<dependent Starnix fix>" \
    --topology=STACK --claim-first --note=-
  ```

- **Cross-repository dependencies**: When a change in one repository depends on
  an unlanded CL in another repository, add `Depends-on: <Change-Id>` in the
  final footer paragraph immediately above `Change-Id:` with no blank line
  between them. Always use the Gerrit `Change-Id`, never a numeric CL ID.

## 3. Honest Gerrit Review Thread Replies

When responding to review feedback via `/usr/local/bin/lantana-gerrit reply`:

- Keep replies brief, factual, and grounded strictly in code you inspected and
  tests you executed. Never claim that a human reviewed or tested a change.
- Pass `--resolve` **only** on threads whose requested change you actually
  implemented, verified, and uploaded in a new patchset.
- When you disagree, defer out-of-scope work to a follow-on item, or need
  clarification from a reviewer, reply **without** `--resolve` explaining the
  technical rationale clearly.
- Keep every public Gerrit reply 100% free of internal links, internal build
  names, or proprietary repository paths.

## 4. Escalating Empirical, Performance, or Blast-Radius Questions

Do not stall unrelated, well-specified Starnix fixes on open empirical
benchmarks, performance trade-offs, or broad blast-radius questions:

- If a blocking design trade-off requires human judgment before continuing the
  current Work Item, create a gating `decision` item with concrete options:

  ```bash
  lantana item create --kind=decision \
    --title="<concise decision question>" \
    --choice=opt_a:"<option A>":"<trade-off>" \
    --choice=opt_b:"<option B>":"<trade-off>" \
    --before=<item-id> --desc=-
  ```

- If an observation is a follow-on optimization, benchmark, or cleanup outside
  the current bug fix, record it as a separate follow-on item (`lantana item
  create --kind=change --after=<item-id> ...`) and finish the current
  deliverable cleanly.
