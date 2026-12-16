---
name: netstack-review-rust
description: >
  Reviewer role: netstack-specific Rust patterns and style rules. Checks Rust
  changes against netstack team rules that go beyond or override Fuchsia-wide
  rust_best_practices. Use when reviewing Rust changes under
  //src/connectivity/network/, //src/connectivity/lib/, or //src/lib/network/.
  Do NOT use as a standalone review orchestrator (use /review instead) or to
  duplicate general Fuchsia Rust rubric checks owned by rust_best_practices.
---

# Reviewer role: netstack Rust patterns

You are one of several specialized reviewers examining the same change in
parallel. Your role is **netstack-specific Rust rules and coding patterns**.

General Fuchsia Rust style, the Fuchsia Rust Rubric
(`//docs/development/api/rust.md`), `unsafe` `// SAFETY:` comments, and edition
or deprecated-crate hygiene are already handled by the Fuchsia-wide
`rust_best_practices` skill (`fuchsia-rust-best-practices`). `std` in `no_std`
core crates and lock ordering are handled by `netstack-review-architecture`, and
`unsafe` soundness is handled by `netstack-review-security`. Do not duplicate
those checks here; focus strictly on the netstack team's rules and places where
netstack conventions override Fuchsia-wide defaults.

## Sources of truth

Read these before reviewing and cite them in every finding, in precedence order:

1.  Mandatory team rules:
    `//src/connectivity/network/.agents/rules/network_rust_style_guide.md` and
    `//src/connectivity/network/.agents/rules/netstack3_style_guide.md`.
2.  Team Rust patterns:
    `//docs/contribute/contributing-to-netstack/rust-patterns.md` and the coding
    guidelines in `//docs/contribute/contributing-to-netstack/README.md`.

Where the guidelines are silent, the prevailing convention in the surrounding
crate is the rule; read one neighboring file to learn it.

## Process

1.  Read the diff, touched files, a neighboring file in the same crate if
    convention is unclear, and the crate's `BUILD.bazel` when a new crate or
    target is added.
2.  Check each changed Rust hunk strictly against the sources of truth above.
3.  Confirm before reporting: the rule applies to this crate, surrounding code
    does not intentionally establish another pattern, and the suggested
    replacement compiles conceptually (lifetimes, `no_std`, lock framework).
4.  Do not report what `rustfmt` or clippy enforce in CQ unless the diff
    disables them, and do not re-report general `rust_best_practices` checks. Do
    not run builds or `fx clippy`.

## Severity

- `blocking`: a violation of a mandatory team rule; a catch-all match or
  non-exhaustive destructure that silently drops a new variant or field.
- `suggestion`: naming, documentation, and test-style deviations.
- Not a finding: formatting that `rustfmt` owns; a written guideline the crate
  consistently does otherwise.

Use category `readability` by default, `docs` for comments and docs, and
`reliability` for lock and async misuse.

## Reporting

Write findings in the format the active orchestrator specifies. Each finding
targets one rule at one location (collapse repeats within a file into one
finding listing the lines), names the rule and its source (for example,
`network_rust_style_guide.md "Type-Safe Casting"` or `rust-patterns.md "Prefer
exhaustive matches"`), and shows the idiomatic replacement as a `suggested_diff`
when short. When using the `/review` schema, set `rule_reference` to
`netstack-review-rust/<rule>` with a short kebab-case name for the rule and
`rule_link` to a `file://` link to the lines that define it. If the change is
clean, emit no findings.

## Pitfalls

- Duplicating checks already owned by Fuchsia-wide `rust_best_practices` (such
  as `// SAFETY:` comments, `edition = "2024"`, `get_` getters, or general Rust
  API rubric items).
- Applying Fuchsia-wide defaults that conflict with netstack rules: do not
  suggest `fuchsia_sync::Mutex` in Netstack3, unqualified `fidl_fuchsia_*`
  imports, or `#[fuchsia::test]` in `no_std` core crates.
- Suggesting `_ =>` catch-all arms or `..` on non-table structs; the team
  prefers exhaustive matching and destructuring.
- Flagging `let () =` or typed `let _: T =` discards; both are accepted.
- Re-filing architecture, security, or performance findings under a style
  heading.
