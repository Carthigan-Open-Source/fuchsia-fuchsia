# Thread integration tests: agent guide

Hermetic multi-node Thread tests running real `lowpan-ot-driver` instances in
netemul realms over an emulated radio co-processor (`ot-rcp-fuchsia`) and an
emulated IEEE 802.15.4 medium (`rf-medium-dispatcher`), using the
`thread_testing_common` fixture in `common/`.

## Files to read

- `README.md`: suites, how to add one, and known limitations.
- `common/src/lib.rs` crate docs: fixture topology and usage rules.
- `.agents/skills/thread-emulation-tests/SKILL.md`: workflows for writing,
  debugging, and verifying tests and changing the fixture or emulation. Read it
  before editing anything in this directory.
- `.agents/skills/thread-emulation-tests/references/architecture.md`: how the
  driver, emulated RCP, and emulated medium fit together.
- `//src/connectivity/openthread/tests/`: `ot-rcp-fuchsia/` and
  `rf_medium_dispatcher/` (with `test.lowpan.rfsim` FIDL in
  `rf_medium_dispatcher/fidl/`).
- go/thread1.3tests-fuchsia (Google-internal): the Thread test plan and `TC`
  IDs. Read a case's steps before porting it, and note any omitted or altered
  steps in the test's doc comment.

## Directory layout

```text
thread-integration-tests/
  README.md
  AGENTS.md
  common/                 fixture crate, shared helpers, and fixture tests
  baseline/               Thread smoke tests outside the test plan
  <feature>/              one directory per test plan section or feature suite
    <setup>/              optional: one per fixture setup
      src/<scenario>.rs   one crate root per test package
```

1. Name each directory by a short, lowercase feature name (using an established
   acronym where applicable, as in `nat64/`), never by a test plan section
   number. Put the section number in `README.md` and module docs.
2. Tests outside the test plan:
   - Fixture tests (no Thread node) go in `#[cfg(test)] mod tests` of the
     `common/src/` module they exercise, and run in
     `thread-testing-common-test`.
   - Thread smoke tests go in `baseline/`.
   - Feature suites not tied to a plan section get a top-level `<feature>/`
     directory (such as `nat64/`).
3. Add a `<setup>/` subdirectory only for a fixture setup axis (such as AP IPv6
   or Border Router count) and only when a feature has more than two packages.
   With two or fewer, keep it flat and put the axis in the file name.
4. Give each test package one crate root file named by its scenario. Use
   `lib.rs` only in a directory that builds a single package.
5. Keep helpers shared across suites or packages in a submodule of `common/`
   (`thread_testing_common`), not in separate per-section helper crates.

## Names

### Test packages

`thread-<feature>-<setup...>-<scenario>-integration-test`, using underscores for
the Rust `output_name`.

- `<feature>` matches the feature directory name verbatim (for example,
  `baseline` or `nat64`).
- `<setup...>` lists each setup axis the package fixes, including `single-br`
  when a suite fixes topology (omit when no setup axis is fixed):
  - Access point: `wifi-ap-ipv6-enabled`, `wifi-ap-ipv6-disabled`.
  - Topology: `single-br` (one Border Router, one Thread network), `multi-br`
    (several Border Routers, one Thread network), `multi-thread-network`
    (several Thread networks, each with its own Border Router, on one WLAN;
    implies multiple Border Routers, so omit `multi-br`).
  - Use underscores in file names (for example, `multi_thread_network.rs`).
- `<scenario>` is the crate root's stem; omit it when the directory builds a
  single package.
- Exception: the fixture's own test package is `thread-testing-common-test`.

### Test functions

1. Name a test by its observed behavior, present tense, subject first (for
   example, `border_router_adopts_prefix_and_exchanges_unicast`). Never include
   a test plan case ID or a `test_` prefix.
2. Spell out `border_router` in function names; `br` is fine in file and
   package names.
3. Name `#[test_case]` variants in snake_case (`power_cycle`,
   `in_process_reset`), and omit the variant from the function name.

### Test plan case IDs

1. Start each ported test's doc comment with the case IDs it covers, followed
   by one sentence on the behavior (for example, `/// TC1.1.1.1: ...` or
   `/// TC2.1.5.2, TC2.1.5.3: ...`).
2. When splitting one case into separate tests, append letter suffixes (for
   example, `TC1.1.1.2a`, `TC1.1.1.2b`).
3. Start tests without a case ID with `Not in the test plan:` and state why
   they exist.
4. Put case IDs on each test, not only in module docs. Module docs name the
   section (for example, `test plan section 1.1.1`).
5. Do not maintain a separate index of ported cases; query the doc comments:

```sh
git grep -n '/// TC' -- src/connectivity/lowpan/tests/thread-integration-tests
```

## Before you finish

Follow "Verify" in `.agents/skills/thread-emulation-tests/SKILL.md`.
