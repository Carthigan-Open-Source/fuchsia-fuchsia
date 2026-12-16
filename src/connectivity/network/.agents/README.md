# Netstack agent configuration

This directory holds the netstack team's customizations for AI agents.

## AI code review

A review of networking code is performed by several reviewers in parallel,
each reading the same change through a unique perspective. To start a review,
invoke `/review` in a Fuchsia checkout, or add the Fuchsia Code Review Agent as
a reviewer on a Gerrit change.

| Role | Skill | Perspective |
| --- | --- | --- |
| Architecture | `netstack-review-architecture` | Guards the structure documented in the Netstack3 design docs. Looks for Fuchsia dependencies in core and locks taken outside the lock-ordering framework. |
| Security | `netstack-review-security` | Reads the change as an attacker on the wire, on the link, or in a local client would. Looks for panics reachable from untrusted input and per-peer state with no cap. |
| Performance | `netstack-review-performance` | Weighs runtime cost against how hot the code path is. Looks for new allocations, copies, locks, or logging on per-packet paths. |
| Rust | `netstack-review-rust` | Holds Rust code to netstack-specific rules beyond Fuchsia's `rust_best_practices` reviewer. Looks for exhaustive matching and destructuring, typed result discards, `netstack3_core::sync` locks, and netstack import, logging, and test conventions. |
| Linux conformance | `netstack-review-linux-conformance` | Compares application-visible behavior against the Linux kernel. Looks for errno, socket option, and netlink divergences that Starnix programs would notice. |
| Tests | `netstack-review-tests` | Judges whether the change has a handful of high-value, maintainable, non-flaky tests at the right tier, while avoiding duplicate coverage and overly complex tests. |

All roles apply to `//src/connectivity/network/` (excluding
`//src/connectivity/network/.agents/`), `//src/connectivity/lib/` (excluding
`//src/connectivity/lib/at-commands/`), and `//src/lib/network/`
(`netstack-review-rust` applies to `.rs` files in those directories). They are
hooked into the review framework by the `fuchsia-netstack-review-*` entries in
`//.agents/code-review/agent_configs.textproto`, which both local `/review` and
the Gerrit agent read. The repository-wide reviewers run alongside them.

Every role is read-only and emits findings only when an issue is present.

### Review execution constraints

Both local `/review` and the Gerrit review agent are strictly read-only:
reviewers never edit files and never run builds, tests, clippy, or benchmarks.
In addition, the Gerrit review agent has no Internet access and can run only a
short allowlist of read-only commands (Code Search's `cs` is allowed; `git`,
`curl`, and `fx` are not). Skill authors should make sure their skills produce
useful findings under these constraints: name an in-tree or Code Search
substitute for every external source, and never make a finding depend on a
build, test run, or network fetch.
