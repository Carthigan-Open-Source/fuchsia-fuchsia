---
name: fidl-to-honeydew-affordance
description: >
  Guide for translating FIDL protocols and data types in sdk/fidl into
  Honeydew affordances following Fuchsia Controller architectural patterns.
  Use when authoring or updating FIDL-based Honeydew affordances. Do NOT use
  for FFX-based affordances (use ffx-to-honeydew-affordance) or automated CL
  review (use lacewing-framework-guidelines).
---

# Translating FIDLs into Honeydew Affordances

This skill provides a standardized methodology for translating Fuchsia FIDL
definitions (under `sdk/fidl/`) into robust, ergonomic, and asynchronous Python
affordances in Honeydew
(`src/testing/end_to_end/honeydew/honeydew/affordances/`). Follow
[`lacewing-framework-guidelines`](../lacewing-framework-guidelines/SKILL.md) and
`src/testing/end_to_end/honeydew/markdowns/contributing.md` for framework-wide
architecture, sync-by-default, and wiring rules.

It follows the modern Honeydew architectural conventions demonstrated in
`affordances/connectivity/wlan/` (such as `wlan_policy` and `wlan_core`) and
`affordances/drivers/battery/`.

---

## 1. Honeydew Affordance Architectural Pattern

A complete Honeydew affordance translating a FIDL protocol typically consists of
the following modular structure:

```
src/testing/end_to_end/honeydew/honeydew/affordances/<domain>/<affordance_name>/
├── __init__.py               # Empty (license header only)
├── <affordance_name>.py      # Main affordance class (Affordance + AsyncLazyReady)
├── errors.py                 # Custom exceptions mapping FIDL error enums/failures
├── types.py                  # Frozen dataclasses with from_fidl() and to_fidl()
└── tests/
    ├── unit_tests/
    │   ├── BUILD.gn                  # GN build targets for unit tests
    │   └── <affordance_name>_test.py # IsolatedAsyncioTestCase with mocked FuchsiaController
    └── functional_tests/
        ├── BUILD.gn                  # GN build targets for functional tests
        └── test_<affordance_name>.py # Mobly E2E tests against real/emulated hardware
```

In addition, the affordance is integrated into:

- `src/testing/end_to_end/honeydew/honeydew/fuchsia_device/fuchsia_device.py`:
  Expose the affordance via an `@properties.Affordance` property on
  `FuchsiaDevice`.
- `src/testing/end_to_end/honeydew/BUILD.bazel`: Add all source files to `srcs`
  and the FIDL Python dependencies (`<fidl_target>_python`) to `deps` of
  `py_library(name = "honeydew_no_testonly")`, then run `fx bazel2gn -d
  src/testing/end_to_end/honeydew` to sync `BUILD.gn`.
- `src/testing/end_to_end/honeydew/BUILD.gn`: Add the unit tests to
  `group("unit_tests")`.

### Single vs. Multiple Implementations & IDE Navigation

* **Single-Implementation Affordance (Default)**: Implement the concrete
  affordance class directly in `<affordance_name>.py` with an empty
  `__init__.py` marking the package, inheriting from `affordance.Affordance`
  (plus `AsyncLazyReady` as a mixin for stateful FIDL affordances needing lazy
  proxy lifecycle via `@ensure_ready`). Do **not** create an intermediate
  Abstract Base Class (ABC) or a separate `<affordance_name>_using_fc.py` file
  when only one implementation exists, as an unnecessary ABC causes IDE "Go to
  Definition" to jump to abstract method stubs instead of the implementation.
* **Multi-Implementation Affordance (2+ implementations)**: Only when an
  affordance has multiple concrete implementations (e.g.,
  `hello_fuchsia_using_fc.py` and `hello_fuchsia_using_ffx.py`), define an ABC
  named `<AffordanceName>` in `<affordance_name>.py` with `@abc.abstractmethod`
  methods (and an empty `__init__.py`) to enforce the public API contract across
  implementations, place each concrete implementation in
  `<affordance_name>_using_<impl>.py`, define `class
  Implementation(enum.StrEnum)` in `types.py` when the implementation is
  selected via `honeydew_config`, and annotate `@properties.Affordance` on
  `FuchsiaDevice` as returning `-> <affordance_name>.<AffordanceName>`.
* **Transitioning (1 ↔ 2 implementations)**:
  * **1 → 2**: Move the existing implementation from `<affordance_name>.py` to
    `<affordance_name>_using_<impl1>.py`, add
    `<affordance_name>_using_<impl2>.py`, replace `<affordance_name>.py` with
    the ABC `class <AffordanceName>` (keeping `__init__.py` empty), and if
    selectable via `honeydew_config`, add `class Implementation(enum.StrEnum)`
    in `types.py` and update `FuchsiaDevice.<affordance_name>` to read
    `config["affordances"]["<affordance_name>"]["implementation"]`. If the 1st
    implementation is in `honeydew` and the 2nd is in `ghoneydew`, also add
    `<affordance_name>.<AffordanceName>` to `_CROSS_REPO_ABCS` in `honeydew`'s
    `architecture_test.py`.
  * **2 → 1**: Delete the removed implementation file and its unit test, and
    consolidate the remaining concrete class `<AffordanceName>Using<Impl>` back
    into `<affordance_name>.py` as `class <AffordanceName>`.

---

## 2. Step-by-Step Translation Workflow

### Step 1: Analyze the FIDL Specification
Inspect `sdk/fidl/<library>/<file>.fidl` to identify:

1.  **Types (`struct`, `table`, `enum`, `union`)**: Note optional vs required
    fields, nested types, Zircon primitives (e.g., `zx.Duration`, `zx.Time`),
    and byte vectors.
2.  **Errors (`error <ErrorEnum>`)**: Note all error enum variants returned by
    methods.
3.  **Protocols & Methods**: Identify request-response calls, hanging-get
    watchers, event streams, and channel closures.
4.  **Discoverability & Transport**: Moniker/capability routing (e.g.
    `@discoverable`, devfs node path, or component expose/use).

---

### Step 2: Define data types in types.py

Honeydew decouples test code from raw FIDL bindings by wrapping FIDL tables and
structs in immutable Python dataclasses:

- Use `@dataclass(frozen=True)` for data structures.
- Provide `@classmethod def from_fidl(cls, fidl: ...) -> Self` to parse FIDL
  structures into Python types.
- Provide `def to_fidl(self) -> ...` if the affordance sends data back to the
  device.
- Convert raw FIDL types into idiomatic Python types:
  - Byte vectors (`vector<uint8>` / `string`) → `str` or `bytes`.
  - `zx.Duration` (nanoseconds) → `datetime.timedelta`.
  - FIDL flexible/strict enums → Python `enum.IntEnum` or validated attributes.
  - Nested tables → nested dataclasses with `None` defaults for unset fields.

#### Generic Pattern:

```python
import enum
from dataclasses import dataclass
from datetime import timedelta
import fidl_fuchsia_example_foo as f_foo

class FooState(enum.IntEnum):
    UNKNOWN = 0
    ACTIVE = 1
    SUSPENDED = 2

@dataclass(frozen=True)
class FooStatus:
    state: FooState | None = None
    duration: timedelta | None = None
    name: str | None = None

    @classmethod
    def from_fidl(cls, fidl: f_foo.Status) -> FooStatus:
        duration = (
            timedelta(microseconds=fidl.duration // 1000)
            if fidl.duration is not None
            else None
        )
        state = FooState(fidl.state) if fidl.state is not None else None
        return cls(state=state, duration=duration, name=fidl.name)

    def to_fidl(self) -> f_foo.Status:
        duration_ns = (
            int(self.duration.total_seconds() * 1_000_000_000)
            if self.duration is not None
            else None
        )
        state = f_foo.FooState(self.state.value) if self.state is not None else None
        return f_foo.Status(state=state, duration=duration_ns, name=self.name)
```

---

### Step 3: Define custom exceptions in errors.py

Create a domain-specific exception hierarchy inheriting from
`honeydew.errors.AffordanceError`:

- Define a single base exception for the affordance named `<Affordance>Error`
  (omitting redundant `Honeydew` or `Affordance` affixes) inheriting only from
  `errors.AffordanceError`.
- Define specific exceptions inheriting from `<Affordance>Error` for
  protocol-level errors, state mismatches, or device not found (and
  `<Affordance>TimeoutError(<Affordance>Error, errors.HoneydewTimeoutError)` if
  the affordance has timeout paths).

#### Generic Pattern:

```python
from honeydew import errors
import fidl_fuchsia_example_foo as f_foo

class FooError(errors.AffordanceError):
    """Base exception for Foo affordance operations."""

class FooRequestError(FooError):
    """Raised when the Foo service returns an error code."""
    def __init__(self, method: str, error: f_foo.Error) -> None:
        super().__init__(f"{method} failed with error {error.name} ({error.value})")
        self.error = error

class FooDeviceNotFoundError(FooError):
    """Raised when the target Foo hardware or capability cannot be found."""
```

---

### Step 4: Implement Affordance Class (`<affordance_name>.py`)

The main class should:

1.  Inherit from `affordance.Affordance` (plus `AsyncLazyReady` as a mixin to
    enable lazy FIDL proxy initialization and reboot reconnection via
    `@ensure_ready`).
2.  Accept standard dependencies in `__init__`: `device_name`, `ffx`,
    `fuchsia_controller`, `reboot_affordance`, `fuchsia_device_close`.
3.  Call `self.verify_supported()` in `__init__` (checking capabilities via `ffx
    component capability` or devfs).
4.  Register reboot and close hooks:
    - `reboot_affordance.register_for_on_device_boot(self.make_ready)`
    - `fuchsia_device_close.register_for_on_device_close(self._close)`
5.  Implement `make_ready(self)` to connect to the FIDL proxy using
    `self._fc_transport.connect_device_proxy(...)` or devfs channel.
6.  Decorate public async FIDL methods with `@ensure_ready`. Use `async def` for
    methods that await FIDL calls, and synchronous `def` for methods that do not
    need `async` (such as synchronous capability checks or a `_close()` hook
    that does not await any tasks).
7.  Handle FIDL transport errors (`FcTransportStatus`, `ZxStatus`) and unwrap
    result unions.

#### Generic Pattern:

```python
import logging

import fidl_fuchsia_example_foo as f_foo
import fuchsia_controller_py as fcp
from honeydew import affordances_capable, errors
from honeydew.affordances import affordance
from honeydew.affordances.<domain>.foo import errors as foo_errors
from honeydew.affordances.<domain>.foo import types as foo_types
from honeydew.transports.ffx import ffx as ffx_transport
from honeydew.transports.ffx import types as ffx_types
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing import custom_types

_LOGGER = logging.getLogger(__name__)
_FOO_MONIKER = "bootstrap/foo-service"
_FOO_CAPABILITY = "fuchsia.example.foo.Device"
_REQUIRED_CAPABILITIES = (_FOO_CAPABILITY,)

class Foo(affordance.Affordance, affordance.AsyncLazyReady):
    """Foo affordance implementation using Fuchsia Controller."""

    def __init__(
        self,
        device_name: str,
        ffx: ffx_transport.FFX,
        fuchsia_controller: fc_transport.FuchsiaController,
        reboot_affordance: affordances_capable.RebootCapableDevice,
        fuchsia_device_close: affordances_capable.FuchsiaDeviceClose,
    ) -> None:
        super().__init__()
        self._device_name = device_name
        self._ffx = ffx
        self._fc_transport = fuchsia_controller
        self._reboot_affordance = reboot_affordance
        self._fuchsia_device_close = fuchsia_device_close
        self._proxy: f_foo.DeviceClient | None = None

        self.verify_supported()
        self._reboot_affordance.register_for_on_device_boot(self.make_ready)
        self._fuchsia_device_close.register_for_on_device_close(self._close)

    def verify_supported(self) -> None:
        """Verifies device support."""
        for capability in _REQUIRED_CAPABILITIES:
            output = self._ffx.run(
                ["component", "capability", capability],
                machine=ffx_types.MachineFormat.RAW,
            )
            if capability not in output:
                raise errors.NotSupportedError(
                    f"Capability '{capability}' not supported on {self._device_name}"
                )

    async def make_ready(self) -> None:
        """Establishes connection to the FIDL service."""
        await super().make_ready()
        try:
            endpoint = custom_types.FidlEndpoint(_FOO_MONIKER, _FOO_CAPABILITY)
            channel = self._fc_transport.connect_device_proxy(endpoint)
            self._proxy = f_foo.DeviceClient(channel)
        except Exception as err:
            raise foo_errors.FooDeviceNotFoundError(
                f"Failed to connect to {_FOO_MONIKER}"
            ) from err

    def _close(self) -> None:
        """Clean up proxy connection on device close/suspend.

        Make this `async def` if `make_ready()` spawns background event-stream
        `asyncio.Task`s that need to be cancelled and awaited here.
        """
        self._ready = False
        self._proxy = None

    @affordance.ensure_ready
    async def get_status(self) -> foo_types.FooStatus:
        """Retrieves dynamic status."""
        assert self._proxy is not None
        try:
            res = await self._proxy.get_status()
            if res.err is not None:
                raise foo_errors.FooRequestError("get_status", res.err)
            assert res.response is not None
            return foo_types.FooStatus.from_fidl(res.response.status)
        except (fcp.FcTransportStatus, fcp.ZxStatus) as err:
            raise foo_errors.FooError(
                "Transport error during get_status"
            ) from err
```

---

### Step 5: Implement Unit Tests (`tests/unit_tests/<affordance_name>_test.py`) & GN (`tests/unit_tests/BUILD.gn`)

Unit tests verify conversion logic, state management, and error handling in
isolation:

- Inherit from `unittest.IsolatedAsyncioTestCase`.
- Reset `GlobalHandleWaker()._reset_for_testing()` in `asyncSetUp()`.
- Mock `FuchsiaController`, `FFX`, and the FIDL proxy.

#### Example `tests/unit_tests/BUILD.gn`:

```gn
import("//build/python/python_host_test.gni")

if (is_host) {
  python_host_test("<affordance_name>_test") {
    main_source = "<affordance_name>_test.py"
    libraries = [ "//src/testing/end_to_end/honeydew" ]
    main_callable = "unittest.main"
    extra_args = [ "-v" ]
  }
}

group("tests") {
  testonly = true
  public_deps = [ ":<affordance_name>_test($host_toolchain)" ]
}
```

---

### Step 6: Update Honeydew Wiring

1.  **`src/testing/end_to_end/honeydew/BUILD.bazel`**:
    - Add new source files to `srcs` under `py_library(name =
      "honeydew_no_testonly")`.
    - Add FIDL Python bindings to `deps` of the same target:

     ```bzl
     "//sdk/fidl/<library>:<library>_python",
     ```

      > [!NOTE]
      > Add FIDL dependencies to `honeydew_no_testonly`, not to the `honeydew`
      > alias, so that non-test targets that depend on `honeydew_no_testonly`
      > receive the bindings at runtime.
      > If the FIDL library is unstable (`stable = false` or not in partner
      > SDK), add it to `host_test_allowlist.gni` and
      > `src/developer/ffx/build/ffx_subtool_allowlist.gni`
      > (`ffx_subtool_fidl_partner_unstable_allowlist`) to satisfy IDK
      > compatibility checks.

    - Run `fx bazel2gn -d src/testing/end_to_end/honeydew` to sync the GN copy
      of these targets in `BUILD.gn`, then build the Bazel target, which `fx
      build` does not build: `fx bazel build --config=host
      //src/testing/end_to_end/honeydew:honeydew_no_testonly`.

2.  **`src/testing/end_to_end/honeydew/BUILD.gn`**:
    - Add unit test targets to `group("unit_tests")`:

     ```gn
     "honeydew/affordances/<domain>/<name>/tests/unit_tests:tests",
     ```

3.  **`src/testing/end_to_end/honeydew/honeydew/fuchsia_device/fuchsia_device.py`**:
    - Import the affordance module.
    - Expose via `@properties.Affordance` annotated with `->
      <name>_affordance.<Name>`:
      * For a **single-implementation** affordance, instantiate and return the
        concrete `<name>_affordance.<Name>` directly.
      * For a **multi-implementation** affordance selectable via
        `honeydew_config`:
        1.  Define `class Implementation(enum.StrEnum)` in `<name>/types.py`
            (with `FUCHSIA_CONTROLLER = "fuchsia-controller"` and `FFX =
            "ffx"`).
        2.  Add a `_get_<name>_affordance_implementation()` helper on
            `FuchsiaDevice` that reads `common.read_from_dict(self._config,
            key_path=("affordances", "<name>", "implementation"),
            should_exist=should_exist)` and parses `<name>_types.Implementation`
            (raising `errors.ConfigError` on invalid values).
        3.  Annotate `def <name>(self) -> <name>_affordance.<Name>:` with the
            ABC and branch on `self._get_<name>_affordance_implementation()` to
            return `<Name>UsingFc` or `<Name>UsingFfx`.
        4.  In `tests/functional_tests/BUILD.gn`, define a `python_mobly_test`
            target per implementation passing `honeydew_config = { affordances =
            { <name> = { implementation = "<impl>" } } }`.
        5.  In `fuchsia_device_test.py`, add unit tests for the default
            implementation, `test_<name>_implementation_selection`, and
            `test_<name>_invalid_config`.

### Step 7: Build, lint, and test before committing

Run the full build, format, lint, and host unit test loop (ensure
`//src/testing/end_to_end/honeydew:unit_tests` is in `fx set --with-host`):

```posix-terminal
fx build --host //src/testing/end_to_end/honeydew:unit_tests
fx bazel build --config=host //src/testing/end_to_end/honeydew:honeydew_no_testonly
fx format-code
fx lint
fx test //src/testing/end_to_end/honeydew --host --output
```

---

## 3. In-Tree Reference Implementations

Refer to the following in-tree implementations for complete, production-grade
examples:

* **WLAN Affordances (Single-Implementation Async FIDL)**:
  [`src/testing/end_to_end/honeydew/honeydew/affordances/connectivity/wlan/`](//src/testing/end_to_end/honeydew/honeydew/affordances/connectivity/wlan/)
* **Driver Battery Affordance (Single-Implementation Async FIDL)**:
  [`src/testing/end_to_end/honeydew/honeydew/affordances/drivers/battery/`](//src/testing/end_to_end/honeydew/honeydew/affordances/drivers/battery/)
  * `types.py`: Mapping `fuchsia.hardware.power.battery` &
    `fuchsia.hardware.power.source` tables.
  * `errors.py`: Mapping FIDL `fuchsia.hardware.power.battery/Error` enums.
  * `battery.py`: Async battery affordance with `get_spec()`, `get_status()`,
    and hanging `watch()`.
  * `tests/unit_tests/battery_test.py`: Mocked unit test suite.
* **Minimal `HelloFuchsia` Affordance (Multi-Implementation `Fuchsia-Controller`
  + `FFX`)**:
  * [`src/testing/end_to_end/honeydew/honeydew/affordances/hello_fuchsia/`](//src/testing/end_to_end/honeydew/honeydew/affordances/hello_fuchsia/)
