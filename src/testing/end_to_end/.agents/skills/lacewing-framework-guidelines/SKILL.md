---
name: lacewing-framework-guidelines
description: >
  Guides and reviews Lacewing framework changes in Honeydew, FuchsiaBaseTest,
  Mobly Driver, FuchsiaDevice Mobly controller, and python_mobly_test.gni/.bzl
  covering code placement (affordances, transports, device classes, auxiliary
  devices, and Mobly controllers), sync-by-default rules, and Honeydew
  conventions. Use when authoring or code-reviewing changes touching the
  Lacewing framework. Do NOT use for E2E test suites under tests/end_to_end/
  or functional_tests/ (use lacewing-e2e-guidelines), as a standalone review
  orchestrator (use /review instead), or for general Python style rules.
---

# Lacewing framework guidelines

Apply these rules when authoring or reviewing changes in the Lacewing framework:
Honeydew (`src/testing/end_to_end/honeydew/` and downstream
`testing/lacewing/ghoneydew/`), `FuchsiaBaseTest` (`mobly_base_tests/`),
`mobly_controller/`, `mobly_driver/`, `build/python/python_mobly_test.gni`, and
`build/bazel/rules/host_tests/python_mobly_test.bzl`. Defer general Python
style, typing, and mocking checks to the global Python best-practices skill.

## Scope and guardrails

- **Stay silent when clean:** Report nothing when no guideline in this skill
  applies.
- **Changed code only:** Review only code added or modified by the CL. Do not
  flag pre-existing legacy methods in `honeydew/utils/` (such as
  `utils/power.py` or `utils/inspect.py`), `FuchsiaDevice`, `AndroidDevice`, or
  `affordances_capable.py` when a CL merely fixes or refactors existing code.
- **No `mobly` in Honeydew libraries:** Flag any new `mobly` import in
  `honeydew/` or `ghoneydew/` library code, or unjustified additions to
  `_MOBLY_IMPORT_ALLOWLIST` in
  `src/testing/end_to_end/honeydew/tests/unit_tests/architecture_test.py`.

## Honeydew layering and placement

- **Host-target methods belong only in affordances or transports:** Every new
  host-target interaction method must live in an affordance
  (`honeydew/affordances/`) or a transport (`honeydew/transports/`).
- **No host-target methods in `utils/`:** Do not add new host-target methods
  under `honeydew/utils/` (or `ghoneydew/utils/`). Reserve `utils/` for pure
  host-side utilities (such as deadlines, decorators, shell or HTTP helpers, and
  pure data processing).
- **No new feature methods on device classes:** Do not add new host-target
  methods or properties directly to device classes (`FuchsiaDevice`,
  `AndroidDevice`, `Workbench`, `SmartDisplay`, or downstream subclasses).
  Expose new capabilities on device classes only via `@properties.Affordance`,
  `@properties.Transport`, or auxiliary device config wiring.
- **Keep transports thin:** `honeydew/transports/` must contain only low-level
  core transport mechanisms (such as FFX, Fuchsia-Controller, ADB, Fastboot, and
  Serial -- for example, `ffx` provides generic transport operations like
  running an `ffx` command or running a target shell command via `ffx target
  shell`). Place higher-level subsystem or domain host-target methods in
  `honeydew/affordances/`, even when they are implemented with an `ffx`
  subcommand (for example, `ffx component ...` belongs in the `component`
  affordance and `ffx trace ...` belongs in the `tracing` affordance, not on the
  `ffx` transport).

## Auxiliary devices and Mobly controllers

- **Directly attached, DMC-mediated hardware belongs in
  `honeydew/auxiliary_devices/`:** Hardware directly attached to the Fuchsia
  device that tests cannot access directly in infra (mediated via DMC using the
  parent device's nodename, such as `PowerSwitch` and `UsbPowerHub`) must live
  under `honeydew/auxiliary_devices/<name>/` with a DMC implementation for infra
  and local hardware implementation(s).
  - Enforce 1:1 device ownership: pass per-device connection details (such as
    `outlet` or `port`) to `__init__()` via `hardware`, keeping operational
    methods (such as `power_on()` and `power_off()`) zero-argument.
  - Initialize strictly from config via `<Name>.from_config(device_config)`
    backed by `honeydew/auxiliary_devices/config.py`, with no implicit
    `DMC_PATH` environment fallbacks inside `from_config()`.
  - DMC implementations must raise `errors.NotSupportedError` (not custom DMC
    exceptions) in `__init__()` when `DMC_PATH` is unset.
- **Independent peer hardware belongs in `mobly_controller/`:** External peer
  devices not directly connected to the Fuchsia device that tests access
  directly in infra (such as `openwrt_access_point`, `nrf52840`, `attenuator`,
  and `iperf`) must be implemented under
  `src/testing/end_to_end/mobly_controller/`, not `honeydew/auxiliary_devices/`.

## Honeydew structure and sync conventions

- **Single versus multiple implementations:** Follow
  `src/testing/end_to_end/honeydew/markdowns/contributing.md` (verified by
  `architecture_test.py` and downstream `init_test.py`): keep
  `<name>/__init__.py` empty; implement a single concrete `class <Name>` in
  `<name>.py` when only 1 implementation exists (no domain ABC, no `_using_` or
  `_impl` suffix); define an ABC `class <Name>` in `<name>.py` with
  `<Name>Using<Impl>` in `<name>_using_<impl>.py` only when 2+ implementations
  exist (or cross-repo via `_CROSS_REPO_ABCS`).
- **Selecting among multiple implementations:** When an affordance or transport
  has multiple implementations, prefer automatic selection in Honeydew (for
  example, via device-class overrides or runtime capability detection) so
  callers do not need extra configuration. If Honeydew cannot decide
  automatically, accept a config entry under `honeydew_config` (passed via
  `python_mobly_test`), such as `{"transports": {"ffx": {"use_monitor_state":
  true}}}` or `{"affordances": {"hello_fuchsia": {"implementation": "ffx"}}}`,
  rather than adding duplicate properties on device classes, reading ad-hoc
  environment variables, or instantiating concrete implementations directly in
  tests.
- **Affordance and transport checklist:** Verify new or updated affordances and
  transports inherit from `Affordance` (plus `AsyncLazyReady` as a mixin when
  async setup or lazy `@ensure_ready` FIDL proxy lifecycle is needed) or
  `Transport`, implement and call `self.verify_supported()` in `__init__()`
  (raising `errors.NotSupportedError` when unsupported), define custom
  exceptions in `<name>/errors.py` following the Honeydew exceptions rules
  below, define `class Implementation(enum.StrEnum)` in `types.py` for
  multi-implementation affordances or transports selectable via
  `honeydew_config` (see `hello_fuchsia/types.py`), wire non-test `.py` files
  into `py_library(name = "honeydew_no_testonly")` in `honeydew/BUILD.bazel` and
  run `fx bazel2gn -d src/testing/end_to_end/honeydew` to sync `BUILD.gn` (or
  wire them into `ghoneydew` in `ghoneydew/BUILD.gn`), and wire tests into
  `unit_tests` / `functional_tests` in `BUILD.gn`.
- **Transport runtime availability:** `Transport.__init_subclass__`
  (`honeydew/transports/transport.py`) automatically wraps every public
  sync/async instance method and property (including `PersistentProperty` and
  `cached_property`) on `Transport` subclasses with
  `@transport.ensure_available` so unavailable transports fail fast with
  `errors.NotEnabledError` (see
  `src/testing/end_to_end/honeydew/markdowns/contributing.md` for full rules):
  - There is no need to explicitly decorate normal public transport methods with
    `@transport.ensure_available` or add manual `is_available` checks inside
    them; use `@transport.allow_when_unavailable` only for explicit lifecycle or
    metadata opt-outs (such as `close()` or `on_device_boot()`), and override
    `is_available` (`True`) / `set_available()` (`errors.NotSupportedError`) on
    always-available transports like `Serial`.
  - In `FuchsiaController`, access the context via `self.ctx` (never `self._ctx`
    outside `create_context()` and the `ctx` property) so stale contexts are
    refreshed automatically after availability or address changes.
  - Never branch on `is_available` to turn a single-transport Honeydew method
    (such as `wait_for_offline()`, `wait_for_online()`, or `reboot()`) into a
    silent no-op; let `errors.NotEnabledError` propagate. Only skip unavailable
    transports in multi-transport aggregators (`_check_connections()`), optional
    secondary legs (`AndroidDevice` ADB waits), or reconnect/boot callbacks, and
    do not gate availability checks on `"<name>" in self.__dict__` (which can
    obscure lazy transport initialization).
  - Honeydew library methods should not toggle `set_available()` unless they
    actually enable/disable the transport on the target; callers using
    `set_available()` must pair it with target-side commands (such as `usb-cli`)
    and restore availability in `try ... finally` / `teardown_test()`.
- **Sync by default in Honeydew:** Prefer synchronous (`def`) methods unless
  there is a genuine need for `async` (the method actually awaits an async FIDL
  call, async affordance, or async device lifecycle operation). Flag newly added
  `async def` methods in Honeydew or gHoneydew that never `await` anything, or
  purely synchronous affordances needlessly inheriting from `AsyncLazyReady`.

## Honeydew exceptions

Follow the exception hierarchy, placement, and naming rules in
`src/testing/end_to_end/honeydew/markdowns/contributing.md` (enforced for
Honeydew by `architecture_test.py`) across both Honeydew and gHoneydew:

- **Root and category bases:** All public Honeydew and gHoneydew exceptions
  inherit from `errors.HoneydewError` (internal control-flow markers
  `control_flows.RetriableError` and `control_flows.RetryAbortingError` are the
  only exception). Each transport, affordance, and auxiliary device defines
  exactly one base error `<Name>Error` inheriting only from its category base:
  `errors.TransportError`, `errors.AffordanceError`, or
  `errors.AuxiliaryDeviceError`.
- **Single root and subclasses:** Every other public exception in that domain
  inherits from `<Name>Error` (or a more specific subclass of `<Name>Error`).
  - Transports implementing `check_connection()` define
    `<Transport>ConnectionError(errors.TransportConnectionError,
    <Transport>Error)` and raise it (or a subclass) on `check_connection()`
    failures; do not define an unused `*ConnectionError` for transports without
    `check_connection()`.
  - Modules with timeout paths define `<Name>TimeoutError(<Name>Error,
    errors.HoneydewTimeoutError)` once a timeout path raises it.
  - Define subclasses in `<name>/errors.py` only for distinct, actionable
    failure categories callers handle differently (timeouts, connection errors,
    or specific state/protocol errors) -- do not create per-implementation
    subclasses mirroring `<Name>Using<Impl>` (for example,
    `PowerSwitchPduError`, `PowerSwitchSynaccessError`, or
    `PowerSwitchTimekeeperError` in Honeydew or gHoneydew); raise `<Name>Error`
    directly with backend details in the message.
- **Location, naming, and private internal exceptions:** Define public domain
  exceptions in `<category>/<name>/errors.py` (never in implementation/config
  files or nested `utils/errors.py`). Name the base class `<Name>Error` without
  redundant `Honeydew` or `Affordance` affixes (for example, `WlanError`, not
  `HoneydewWlanError` or `HelloWorldAffordanceError`).
  - Keep implementation-only helper exceptions inside their implementation
    module (never in `<name>/errors.py`), prefix them with `_` (for example,
    `_ParsePDUResponseError` or `_AbortingNotSupportedError`), inherit from
    `errors.HoneydewError` (or `control_flows.RetriableError` /
    `RetryAbortingError`, never `OSError` or `HostCmdError`), and catch and
    re-raise them as `<Name>Error` with `raise ... from err` so they never
    escape public methods.
- **Forbidden bases:** Never inherit Honeydew exceptions from built-in `OSError`
  (including `TimeoutError` and `ConnectionError`) or from `errors.HostCmdError`
  (catch `HostCmdError` from `host_shell.run()` and translate it into a domain
  error with `raise ... from err`).

## Base test, controller, and driver boundaries

- **FuchsiaBaseTest:** Do not add auxiliary device `_lookup_*` helpers, raw
  testbed YAML parsing for auxiliary devices, or dynamic `importlib` loading of
  auxiliary devices to `FuchsiaBaseTest`. Auxiliary device initialization
  belongs in Honeydew via `<AuxDevice>.from_config()`.
- **FuchsiaDevice Mobly controller:** Keep `mobly_controller/fuchsia_device.py`
  a thin config-translation and lifecycle adapter between Mobly and
  `honeydew.create_device()`. Do not add host-target operations or affordance
  logic there.
- **Mobly Driver:** Populate infra DMC auxiliary device configs in
  `InfraDriver.generate_test_config()`
  (`mobly_driver/mobly_driver/driver/infra.py`) when `DMC_PATH` is set rather
  than adding hidden environment fallbacks in Honeydew.

## Functional tests and infra staging (suggestions)

Report findings in this section as non-blocking `suggestion`s:

- **Functional test coverage for new host-target methods:** When adding a new
  affordance or transport, or adding a new host-target method to an existing
  one, add functional test coverage exercising every public host-target method.
  Skip functional tests only when the method cannot be tested in isolation and
  requires a complex E2E CUJ test already written for that affordance or
  transport (for example, WLAN affordances tested via WLAN E2E CUJ suites).
- **Tests for multi-implementation domains:** Each concrete implementation of a
  multi-implementation affordance, transport, or auxiliary device must have its
  own unit test file (`<name>_using_<impl>_test.py`), because unit tests mock
  implementation-specific internals. For functional tests, keep **one** shared
  `test_<name>.py` that exercises the shared ABC contract, define a separate
  `python_mobly_test` target per implementation in `functional_tests/BUILD.gn`
  passing `honeydew_config` (for example, `hello_fuchsia_fc_test` and
  `hello_fuchsia_ffx_test` in `hello_fuchsia/tests/functional_tests/BUILD.gn`),
  and run every infra-supported target in infra.
- **Stage new self-tests before promoting to CQ:** In
  `src/testing/end_to_end/BUILD.gn`, do not add a brand-new functional test
  directly to `*_stable_tests`. Land it in `*_unstable_tests` (which
  `*_staging_tests` aggregates) first and promote it to `*_stable_tests` in a
  later CL once proven stable in infra.

## Do not flag

- `mobly` imports inside `unit_tests/` (or `unit_tests.py`), `functional_tests/`
  (or `functional_tests.py`), `examples/`, `mobly_controller/`,
  `mobly_base_tests/`, or `mobly_driver/`.
- Pre-existing methods in `honeydew/utils/`, `FuchsiaDevice`, `AndroidDevice`,
  or `affordances_capable.py` that a CL edits without adding new host-target
  methods, or new `*CapableDevice` ABCs in `honeydew/affordances_capable.py`
  that only group existing device-class methods so they can be passed to
  affordances or transports.
- Auxiliary devices omitting `verify_supported()` (they represent external
  host-side lab hardware, not target capabilities) or keeping `set_<aux>()`
  strictly for runtime overrides or fallback injection.
- `async def` methods that genuinely `await` async FIDL, affordance, or
  lifecycle calls, or that override an existing `async def` method on an ABC or
  base class.
- Private `_`-prefixed internal helper exceptions inside an implementation
  module (such as `_ParsePDUResponseError` or `_AbortingNotSupportedError`) when
  they inherit `errors.HoneydewError` (or `RetriableError` /
  `RetryAbortingError`) and are caught and re-raised as `<Name>Error` before
  escaping public methods, or intentional `control_flows.RetryAbortingError`
  mixins alongside `<Name>Error`.
