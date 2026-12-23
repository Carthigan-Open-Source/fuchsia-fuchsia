---
name: thread-emulation-tests
description: >
  Write, run, and debug Fuchsia's hermetic Thread integration tests (crate
  thread_testing_common in src/connectivity/lowpan/tests/thread-integration-
  tests) and edit the radio emulation under them (ot-rcp-fuchsia, rf-medium-
  dispatcher, and the test.lowpan.rfsim FIDL in
  src/connectivity/openthread/tests). Use when adding or changing a Thread
  integration test, suite, or fixture helper, debugging a failure or hang, or
  changing the emulated RCP or medium. Do not use for lowpan-ot-driver or
  OpenThread behavior itself, on-device Thread tests, or Netstack3 netemul
  tests (use netstack3-integration-tests).
---

# Thread emulation tests

Tests run real `lowpan-ot-driver` instances in netemul realms against an
emulated RCP (`ot-rcp-fuchsia`) and emulated IEEE 802.15.4 medium
(`rf-medium-dispatcher`). Tests use `thread_testing_common`, never the emulation
directly.

## Paths

Relative to the Fuchsia checkout root:

- `$TESTS` = `src/connectivity/lowpan/tests/thread-integration-tests`
- `$EMUL` = `src/connectivity/openthread/tests`

## Read first

- `$TESTS/AGENTS.md` (and the files it lists: `README.md` and
  `$TESTS/common/src/lib.rs`).
- `references/architecture.md` before changing `$EMUL` or debugging radio
  failures.
- `src/connectivity/network/.agents/skills/netstack3-integration-tests` for
  netemul patterns.
- `.agents/skills/` for language and build rules: `rust_best_practices`,
  `fuchsia-cpp-guidelines`, `fuchsia-bazel-guidelines`.

## Build files

These directories mix `BUILD.bazel` and hand-written `BUILD.gn`:

- `$TESTS/common` and everything under `$EMUL` are defined in `BUILD.bazel`.
  After editing a `BUILD.bazel`, run `fx bazel2gn` and revert any unrelated
  files shown by `git status`. Keep hand-written targets (such as
  `group("tests")`) above the `bazel2gn` sentinel in `BUILD.gn`.
- Other directories under `$TESTS` currently use hand-written `BUILD.gn` files.

## Write a test

1.  Place the test following "Directory layout" in `$TESTS/AGENTS.md`.
2.  Start from an existing test:
    - One node with medium evidence: `forms_network` in
      `$TESTS/baseline/src/formation.rs`.
    - Two nodes with acknowledged frames:
      `thread_node_joins_border_router_network` in
      `$TESTS/baseline/src/reachability.rs`.
3.  Follow the fixture rules:
    - Use `#[fuchsia::test]`, one `ThreadTestNetwork` per sandbox.
    - Call `wait_for_lowpan_device()` on a node before driving it.
    - End with `network.shutdown().await`.
    - Log an `info!` before each long wait so hangs are easy to locate.
    - Do not wrap steps in timeouts; helpers panic on failure and the test
      runner timeout catches hangs.
4.  Assert at the level of the claim:
    - For Thread behavior, assert through FIDL and IP (roles, addresses, routes,
      pings, UDP). When a needed control or observation is missing from FIDL,
      add a typed `@available(added=HEAD)` method to
      `fuchsia.lowpan.test.DeviceTest`
      (`sdk/fidl/fuchsia.lowpan.test/device_test.fidl`) instead of calling the
      OpenThread CLI (such as `send_mfg_command`).
    - Read the medium only when the claim is about the radio link itself.
5.  When reading the medium (`network.watch_transmissions()`):
    - Poll the stream concurrently with traffic (`futures::join!`), not after.
    - Drop the stream as soon as the evidence is in.
    - Check `destinations[].acked` on a `Transmission`; acknowledgment frames
      never cross the medium.
    - For negative evidence, bound capture tightly: start the watcher, run the
      traffic, then stop reading.
6.  Use `#[test_case]` when tests differ only in a parameter (such as node
    kind).
7.  Reuse shared values (channel, provisioning parameters) from
    `$TESTS/common/src/utilities.rs`.
8.  Follow "Names" in `$TESTS/AGENTS.md`, and name constants and helpers by
    their role rather than their value.

## Add a suite

Follow "Adding a suite" in `$TESTS/README.md`, using "Directory layout" and
"Names" in `$TESTS/AGENTS.md` (see `$TESTS/nat64/BUILD.gn` for the template):

- Do not write a test CML; the fixture's `expect_includes` merges its shard into
  the generated manifest.
- Register the suite in `$TESTS/README.md`.
- Put helpers shared across suites or packages in a submodule of
  `$TESTS/common/` (`thread_testing_common`), not in a separate per-section
  helper crate.

## Change the fixture

The fixture lives in `$TESTS/common/`.

1.  Put each helper where its subject lives:
    - One Thread node: `Node` in `src/node.rs`.
    - Whole network or medium: `ThreadTestNetwork` in `src/lib.rs`.
    - Plain netstack realm: `src/realm.rs`.
    - Shared parameters: `src/utilities.rs`.
    - Section-specific helpers shared by multiple suites: a dedicated submodule
      under `src/` (not a separate crate).
2.  Keep the surface small:
    - Add an option only alongside a test that uses it.
    - Name builder methods `add_*`.
    - Expose a sub-object once (`node.test_services()`) instead of forwarding
      each method.
    - Model a finite set of valid combinations as an enum, not independent
      flags.
3.  Keep fakes honest and minimal:
    - Match the real server's documented contract, including protocol
      violations.
    - Add only the fidelity tests need.
    - Whenever a fake or the fixture skips or synthesizes behavior, or sets a
      specific configuration, document what, why, and any caller requirement at
      that spot.
4.  Helpers panic with context (such as the node name) at the failure site
    instead of returning `Result` for callers to unwrap.
5.  Fixture tests run in `thread-testing-common-test`. Before a fixture test
    launches a new component, add its subpackage to
    `thread-testing-common-test_package` in `$TESTS/common/BUILD.bazel`.

## Change the emulation

Read `references/architecture.md` and the doc comments of the files you are
changing: `$EMUL/rf_medium_dispatcher/fidl/test.lowpan.rfsim/`,
`$EMUL/rf_medium_dispatcher/src/lib.rs`, and
`$EMUL/ot-rcp-fuchsia/rcp/platform/radio.h`.

### Invariants

Preserve these invariants. If a change must alter one, update every side and its
documentation in the same change.

1.  Acknowledgments are synthesized, never transmitted. A receiving radio
    answers `NodeReceiver.Deliver` with whether it acknowledges the frame; the
    transmitting radio builds the acknowledgment from the `acks` count returned
    by `MediumTransmitter.Transmit`. Every node on the medium must match this.
2.  No early call is dropped or answered with a fabricated reply. If a call can
    arrive before its handler exists, leave the server end unbound until ready
    or hand out the object only once ready (`RfsimClient` and `main.cc` show
    both).
3.  The medium replies to `Transmit` only after every delivery of that frame has
    been answered. A node answers `Deliver` without waiting on anything else.
4.  `test.lowpan.rfsim` stays `closed` and `strict`.
5.  Tests observe the medium through watchers. The medium records nothing while
    no watcher exists and frees a watcher's queue when its channel closes.
6.  A hanging get closes its channel with `ZX_ERR_BAD_STATE` if called while a
    call is already outstanding.
7.  Every watcher queue is bounded with an overflow policy matching its data:
    drop the oldest and count them for a stream of records
    (`TransmissionWatcher`), or close the watcher with `ZX_ERR_NO_RESOURCES` for
    state changes (`NodeEventWatcher`).
8.  Only `Topology::hears` decides which nodes hear each other.
9.  Document every emulation shortcut inline: what is synthesized or skipped,
    why, and what the other side must do.

### Where to make a change

- Range, partitions, or channels: `Topology::hears` in the medium (the radio
  currently filters frames itself in `RadioMedium`, `radio.h`, so the medium
  would need the radio to report its channel or state).
- Signal strength, link quality, or loss: `Shared::transmit` in the medium.
- Acknowledgment rules or frame versions: `ShouldAck` and `Radio::OnMediumDone`
  in `$EMUL/ot-rcp-fuchsia/rcp/platform/radio.cc`.
- Spinel transport or flow control:
  `$EMUL/ot-rcp-fuchsia/rcp/spinel_device_server.cc`.
- FIDL changes must update all of:
  - `$EMUL/rf_medium_dispatcher/src/lib.rs` (medium)
  - `$EMUL/rf_medium_dispatcher/src/tests.rs` (medium test harness)
  - `$EMUL/ot-rcp-fuchsia/rcp/rfsim_client.cc` (RCP client)
  - `$EMUL/ot-rcp-fuchsia/rcp/spinel_device_server_unittest.cc` (`FakeMedium`)
  - `$TESTS/common/src/lib.rs`, `src/medium.rs`, and `src/test_services.rs`

### Where to test changes

This skill covers `$EMUL` as well, so add coverage at the lowest layer that
exercises the change. The `$EMUL` packages below are defined in the
`BUILD.bazel` files of `$EMUL/rf_medium_dispatcher`, `$EMUL/ot-rcp-fuchsia`, and
`$EMUL/ot-rcp-fuchsia/tests/mock-spinel-host`.

- Medium behavior (in-process, fake receivers): `rf-medium-dispatcher-unittests`
  (`$EMUL/rf_medium_dispatcher/src/tests.rs`).
- Medium manifest and routing: `rf-medium-dispatcher-component-test`
  (`$EMUL/rf_medium_dispatcher/tests/component.rs`).
- Platform and radio (without OpenThread core):
  `ot-rcp-fuchsia-platform-unittests` (`$EMUL/ot-rcp-fuchsia/rcp/platform/`).
- Spinel contract against a fake medium (with real OpenThread RCP core):
  `ot-rcp-fuchsia-spinel-device-server-unittests`
  (`$EMUL/ot-rcp-fuchsia/rcp/spinel_device_server_unittest.cc`).
- Mock Spinel host codec and shared RCP test helpers (`MockSpinelHost`,
  `MockSpinelHostFixture`): `ot-rcp-fuchsia-mock-spinel-host-unittests`
  (`$EMUL/ot-rcp-fuchsia/tests/mock-spinel-host/`).
- End-to-end driver, RCP, and medium integration: the suites under `$TESTS`.

## Debug a test

1.  Read the stdout and stderr log paths printed by `fx test`. Start from the
    first failure and the last `info!` logged before it.
2.  Distinguish components in logs: `lowpan-ot-driver` (driver and OpenThread
    host), `rcp-<node_id>` (RCP), and the medium (`Node <id> attached` /
    `detached`).
3.  Match common failures:
    - Panic `TransmissionWatcher dropped ... transmissions`: the stream was not
      drained concurrently with traffic. Poll it while traffic runs and drop it
      when done.
    - Panic `ThreadTestNetwork dropped without calling shutdown()`: returned or
      panicked before `network.shutdown().await`. Fix any earlier panic first;
      otherwise add `shutdown()`.
    - RCP crash `test.lowpan.rfsim.Medium/Attach(node ...`: medium refused the
      attach (node ID already attached, or medium full; check the medium log).
      Do not reuse an attached node ID; wait for the medium to detach it first.
    - RCP FATAL `MediumTransmitter channel closed`: channel outside the modeled
      band (check medium warning) or medium exited before the node at teardown.
    - ERROR log from `lowpan-ot-driver` or `mdns` at exit: interface vanished
      while running; end with `network.shutdown().await`.
    - Panic `realm rf-medium found unclean component stops`:
      `rf-medium-dispatcher` exited uncleanly; check its log for a panic.
    - `wait_for_lowpan_device` hangs: verify, in order, that the medium logged
      the node attached, the RCP did not crash, and the driver started.
    - Unicast frames unacknowledged or intermittent ping timeouts: check for
      IEEE 802.15.4-2015 frames (unacknowledged; see `$TESTS/README.md`) or
      something tuning the radio off-channel, such as an energy scan (the
      fixture disables the driver's channel monitor for this reason).

## Verify

Run from the checkout root (`fx test` starts an emulator if needed; see
`src/testing/skills/fx-test/SKILL.md`):

```sh
fx format-code --files=<changed files, comma-separated>
fx clippy --files <changed .rs files>
fx bazel2gn                      # only if a BUILD.bazel changed
fx test <packages>
fx test --count 5 <packages>     # check for flakes
```

- If `fx test` cannot find a package, add its `tests` group to the build (for
  example, `//src/connectivity:tests`).
- Run every affected package: edited suites, `thread-testing-common-test` when
  touching `$TESTS/common`, and relevant `$EMUL` unit tests when touching
  `$EMUL`.
- In the commit message, add a `Multiply: <package>` line for each new or
  changed test package. CQ then runs that package multiple times, to expose
  flakes before the change lands. These tests run several nodes on real timers,
  so one pass does not show that they are stable. See "Multiply" in
  `docs/development/source_code/commit_message_options.md`.

## Updating this skill

- Keep this file procedural, `references/architecture.md` structural,
  `$TESTS/AGENTS.md` about layout and naming, and code facts in doc comments
  next to the code.
- Name files and symbols instead of duplicating code, constants, counts, or
  lists.
- Update the matching section when changing the fixture API, FIDL, or panic /
  fatal messages (do not list suites here; `README.md` owns that list).
- Keep every named path and symbol valid at the commit where it appears.
- Keep lines within 80 columns and ASCII only.
