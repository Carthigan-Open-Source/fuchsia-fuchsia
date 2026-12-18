# End to end test framework

[TOC]

Lacewing is Fuchsia's python end-to-end multi-device testing framework.

Lacewing can be used for authoring host-driven E2E tests that interact
with 1 or more Fuchsia devices. Lacewing can be extended to work with
non-Fuchsia devices as well.

Lacewing provide a uniform test writing experience and exposes convenience
methods for Fuchsia device interactions that are ergonomic and robust, with the
ultimate goal of providing scriptable host-side FIDL access to a Fuchsia
device-under-test.

At a high level, the Lacewing test framework consists of three layers of
abstraction:
* Test framework - [Mobly](https://cs.opensource.google/fuchsia/fuchsia/+/main:third_party/mobly/)
* Device Controller - [Honeydew](honeydew/README.md)
* Host-Target Transport - [Fuchsia Controller](https://cs.opensource.google/fuchsia/fuchsia/+/main:src/developer/fuchsia-controller/) and [FFX](https://cs.opensource.google/fuchsia/fuchsia/+/main:src/developer/ffx/)

Why the name Lacewing? Lacewings are insects that keep the Fuchsia plant healthy
and free of harmful bugs - which is something that this framework aspires to be.

## Getting Started [30 mins]

Host tests development with the Lacewing framework is simple and fast.

* Leverages widely used Mobly test framework for standardized testbed definition
and multi-device support.
* Fuchsia device interaction logic is built into the Honeydew library.
* Fast edit-compile-test local development workflow via `fx test`.
* Fuchsia infra integration works out-of-the-box (provided a testbed exists in
lab and Swarming).

The following sections walk through the local development process for a basic
single-device Lacewing test case.

### Confirm device connection

Ensure that there's a Fuchsia device that's accessible from the host via:

```sh
$ cd $FUCHSIA_DIR
$ ffx target list
```

If you do not have a physical device handy, refer to the [Setup](./examples/README.md#setup) section of the example tests to start an emulator.

### Test directory

Start by creating a test directory:

```sh
$ cd $FUCHSIA_DIR/src/testing/end_to_end/examples
$ mkdir my_test_dir
$ cd my_test_dir
$ touch my_test.py
$ touch BUILD.gn
````

### Mobly Config YAML File

The Lacewing framework uses the open source Mobly test framework for handling
generic E2E test framework features such as testbed specification, device
initialization abstraction, assertions, and logging.

Every Mobly test requires a testbed configuration file to be provided to specify
the device(s) under test (DUTs) that the E2E test will need to interact with.

For local testing, Lacewing generates a default Mobly config based on the host
environment. This is a best-effort algorithm. This generated config file should
serve the majority of in-tree use cases where devices and emulators are
paved/flashed/built directly from Fuchsia.git).

If the default config generation does not fit your use-case, see the
[Local Manual Mobly Config section](#local-manual-mobly-config) to create a YAML
file from scratch and override the default behavior:

```sh
$ touch my_config.yaml
```

NOTE: For infra execution, Mobly config generation is entirely automated by
Lacewing so nothing is required from test authors (besides picking the correct
|environments| in the `BUILD.gn` for test targets to run against).

Multi-device testbeds follows a similar configuration but is out-of-scope of
this guide - Please direct to
[Multi-device setup and execution](https://cs.opensource.google/fuchsia/fuchsia/+/main:src/testing/end_to_end/examples/multi_device_test/README.md)

### Lacewing test module

Every Lacewing Mobly test follows the simple scaffolding below:

```py
import logging

import fuchsia_base_test
from mobly import test_runner

_LOGGER = logging.getLogger(__name__)


class MyFirstLacewingTest(fuchsia_base_test.FuchsiaBaseTest):
    async def test_an_async_testcase(self) -> None:
        _LOGGER.info("Running my first Lacewing test...")
        # Test logic goes here.
        # e.g. await self.dut.some_async_api(...)

    def test_an_all_sync_testcase(self) -> None:
        _LOGGER.info("Running my first Lacewing test...")
        # Test logic goes here.
        # e.g. self.dut.some_sync_api(...)

if __name__ == '__main__':
    test_runner.main()
```

The `self.dut` object contains convenient functions for common Fuchsia
device interactions. Fore more information see the
[Exploring the APIs section](#exploring-the-apis).

### Build definition

Now that you have a Lacewing test module you can integrate it with the build
system:

```gn
import("//build/python/python_mobly_test.gni")

python_mobly_test("my_test_target") {
    main_source = "my_test.py"
    libraries = [
      # Honeydew provides device interaction APIs.
      "//src/testing/end_to_end/honeydew",
      # Base class provides common Fuchsia testing setup and teardown logic.
      "//src/testing/end_to_end/mobly_base_tests/fuchsia_base_test",
    ]
}
```

### Local test execution

Once the Lacewing target has been defined, trigger the test to run locally via
`fx test`:

```sh
# Step 1 - Configure build
$ fx set workbench_eng.x64 \
    --with-host //src/testing/end_to_end/examples/my_test_dir:my_test_target

# Step 2 - Start the emulator, package server and monitor (in separate terminals)
$ fx serve
$ ffx emu stop ; ffx emu start -H --net tap
$ ffx monitor start

# Step 3 - Run the test
$ fx test //src/testing/end_to_end/examples/my_test_dir:my_test_target --e2e \
    --output
```

By default, test logs are deleted after the test run. Users may
override this by supplying `--artifact-output-directory <custom_path>` option
with `fx test` invocation.

You've just written and run your first Lacewing test!

#### Filtering test cases locally

<!-- TODO(https://fxbug.dev/581806427): Support glob patterns and parameterized pre_run in fx test --test-filter for Mobly tests. -->
While `fx test --test-filter` has known limitations with Python Mobly tests
(such as glob wildcards and dynamically parameterized test cases), you can pass
`--test_cases` (supporting exact names or `re:` regexes) directly to Mobly after
`--`:

```sh
$ fx test //src/testing/end_to_end/examples/my_test_dir:my_test_target --e2e \
    --output -- --test_cases test_an_async_testcase
```

#### Local target selection and SSH options

When generating a Mobly config from the local environment, `mobly_driver`
discovers targets via `ffx target list`:

* For single-device tests, if a default target is configured (`ffx target
  default set <nodename>`), only that target is used; otherwise, all discovered
  targets are used.
* For multi-device tests (`multi_fuchsia_device = true` or `--multi-device`),
  all discovered targets are used.

Additional flags can be passed after `--` to customize local target connection
settings:

* `--target-address-type {ip,usb}`: Address the Fuchsia target by IP or USB
  address when using FFX and Fuchsia-Controller transports.
* `--ssh-key <path>`: Path to the SSH private key for the Fuchsia device
  (passed to `ffx` via `-c ssh.priv` when running in strict mode).
* `--ssh-auth-sock <path>`: Path to the `SSH_AUTH_SOCK` socket to use for
  FFX/SSH.
* `--ssh-identities-only`: Instruct OpenSSH to only offer explicit identity
  keys (`-i`) and ignore other `ssh-agent` identities.

#### Running tests with an Access Point locally

For connectivity and WLAN tests that interact with an Access Point (see
[WLAN End-to-End Tests](../../connectivity/wlan/tests/README.md)), `mobly_driver`
can generate an `OpenWrtAP` controller configuration automatically from CLI
flags passed after `--`:

```sh
$ fx test --build --e2e --output //src/connectivity/wlan/tests/core:connect_to_ap_test -- \
    --ap-ip <IP address> --ap-ssh-port <port>
```

* `--ap-ip <ip>`: IP address of the Access Point.
* `--ap-ssh-port <port>`: SSH port of the Access Point (defaults to `22`).
* `--ap-ssh-key <path>`: Path to the SSH private key for the Access Point. If
  omitted, `mobly_driver` searches `~/.ssh/openwrt_testing_rsa` and
  `~/.ssh/testing_rsa`.

NOTE: Passing `--ap-ip` always generates an `OpenWrtAP` controller. To use the
legacy `AccessPoint` controller, provide a manual Mobly config YAML via
`--config-yaml-path` (see [Local Manual Mobly Config](#local-manual-mobly-config)).

#### Running tests over Cadmium

Lacewing supports running local E2E tests against physical targets bridged by
Cadmium (or other USB-VSOCK / TCP ADB remoting tools) without requiring a manual
Mobly config YAML.

1. **On the remote host** (where your Fuchsia checkout and `fx test` run):
   start the Cadmium daemon (which prints the Cadmium Web UI URL) and configure
   `ffx` to use Cadmium's `fdomain.sock` (for example via `cadmium setup-ffx`).

2. **On the local workstation/laptop** (where the physical Fuchsia device is
   connected over USB): plug in the device, open the Cadmium Web UI URL from
   step 1 in a Chromium-based browser (no local daemon install is required on
   the workstation), and bind the device via WebUSB.

3. **Back on the remote host**: verify that `ffx` is configured with
   `connectivity.usb_socket_path` and discovers the target with a `usb:cid:<N>`
   address:

   ```sh
   $ ffx config get connectivity.usb_socket_path
   "/run/user/<uid>/cadmium/fdomain.sock"

   $ ffx target list
   NAME                SERIAL            TYPE               STATE      ADDRS/IP       MANUAL    RCS
   fuchsia-xxxx-xxxx   1234567890ABCDEF  <product>.<board>  Product    [usb:cid:3]    N         Y
   ```

4. **On the remote host**: run your Lacewing test with `fx test`.

   For tests that only use FFX and Fuchsia Controller:

   ```sh
   $ fx test //src/testing/end_to_end/examples/fidl_hello_world_test --e2e --output
   ```

   For `AndroidDevice` / ADB tests over a TCP ADB bridge (such as Cadmium,
   Pontis, or `fx lease-infra-device adb`), check the target's bridged
   `127.0.0.1:<port>` address (for example via `adb devices` or
   `cadmium ctl --json status`) and pass Honeydew's generic runtime ADB
   environment overrides so Honeydew connects to that endpoint on the host's
   shared ADB server instead of spawning a competing isolated server:

   ```sh
   $ HONEYDEW_ADB_SERIAL=127.0.0.1:<port> HONEYDEW_ADB_USE_SHARED_SERVER=1 \
       fx test //src/testing/end_to_end/honeydew/honeydew/transports/adb/tests/functional_tests:adb_test \
       --e2e --output
   ```

   You can also pass these variables via `fx test -e HONEYDEW_ADB_SERIAL=... -e HONEYDEW_ADB_USE_SHARED_SERVER=1`.

How USB-VSOCK and ADB overrides work under `fx test`:

* `fx test` reads `connectivity.usb_socket_path` from your `ffx` config (or
  accepts `--ffx-usb-socket-path <path>`) and exports
  `FUCHSIA_TEST_FFX_USB_SOCKET_PATH`.
* `mobly_driver` propagates `FUCHSIA_TEST_FFX_USB_SOCKET_PATH` into
  `honeydew_config.transports.ffx.usb_socket_path`, which FFX and Fuchsia
  Controller use to communicate with the `usb:cid:<N>` target directly.
  * Note: `mobly_driver`'s `LocalDriver` currently constructs its own
    `FfxClient` without `usb_socket_path`, so `fx test --ffx-usb-socket-path`
    still fails target discovery unless `connectivity.usb_socket_path` is
    already set in `ffx` config.
* For `AndroidDevice`, `HONEYDEW_ADB_SERIAL` overrides ADB serial discovery (and
  `transports.adb.serial`), and `HONEYDEW_ADB_USE_SHARED_SERVER` (`1`/`true`/`yes`/`on`
  or `0`/`false`/`no`/`off`) overrides `transports.adb.run_isolated_server` at
  runtime without modifying build-time `honeydew_config`.

Notes on config overrides and standalone invocation:

* For quick local ADB overrides without editing a testbed YAML, prefer
  `HONEYDEW_ADB_SERIAL` and `HONEYDEW_ADB_USE_SHARED_SERVER`. You can also
  configure Honeydew settings directly under `FuchsiaDevice` in a manual Mobly
  config YAML (`--config-yaml-path`), which `mobly_driver` deep-merges with the
  target's `python_mobly_test` `honeydew_config` (see
  [Passing Honeydew Configuration](#passing-honeydew-configuration)). Note that
  passing `-- --honeydew-config-json-path` replaces the target's entire
  build-time `honeydew_config` rather than merging with it.
* For build-time or programmatic Honeydew configuration (such as in a
  `python_mobly_test()` target's `honeydew_config`), `transports.adb.serial` and
  `transports.adb.run_isolated_server` are also supported. On images without an
  ADB bridge, disable ADB with `{"transports": {"adb": {"enabled": false}}}`.
* If invoking `mobly_driver` directly outside `fx test`, export
  `FUCHSIA_TEST_FFX_USB_SOCKET_PATH=/path/to/cadmium/fdomain.sock` (while
  keeping `connectivity.usb_socket_path` configured in `ffx`) along with
  `HONEYDEW_ADB_SERIAL` and `HONEYDEW_ADB_USE_SHARED_SERVER=1` as needed.

Transport support over Cadmium:

* **Supported**: FFX, Fuchsia Controller, and ADB (over TCP via
  `HONEYDEW_ADB_SERIAL` and `HONEYDEW_ADB_USE_SHARED_SERVER=1`).
* **Not yet supported**: Fastboot and Serial transports.

### Infra test execution

To run a Lacewing test in infra, refer to
[Lacewing's user guide for infra test execution](https://fuchsia.googlesource.com/fuchsia/+/refs/heads/main/src/tests/end_to_end/#running-an-end_to_end-test-in-infra).

## Further Reading

### Test parameters

To pass parameters to the Lacewing test, you can do so by creating a Mobly Test
Param YAML file:

```sh
$ touch params.yaml
```

The YAML content can be in any organization structure and any common data types:

```yaml
bool_param: True
str_param: some_string
dict_param:
  fld_1: val_1
  fld_2: val_2
list_param:
  - 1
  - 2
  - 3
  - 4
```

After updating the content of this file, update BUILD.gn to include it in the
`python_mobly_test()` target:

```gn
python_mobly_test("my_test") {
    ...
    params_source = "params.yaml"
    ...
}
```

Inside your Lacewing test, access the parameters:

```py
# The params are accessible from any test methods with access to `self`as well,
# not just in setup related methods.
def setup_class(self):
    ...
    my_bool_param = self.user_params["bool_param"]
    my_list_param = self.user_params["list_param"]
    ...
```

### Test output

If your test generates artifacts, it is recommended that you do so under the
`self.log_path` directory.

Similar to `self.user_params`, this is a framework-provided variable that can be
accessed at any point during the test. Storing your output under this directory
ensures your test and its output integrates well if it's ever run in Fuchsia
infra.

```py
my_artifact_path = os.path.join(self.log_path, 'my_artifact')
with open(my_artifact_path, 'w+', encoding="utf8") as file_handle:
    file_handle.write('data')
```

### Exploring the APIs

After creating your first Lacewing test, it's time to add the test logic that
performs all of the interesting host-device-interactions.

The Lacewing framework comes with its built-in API for mediating interactions
with Fuchsia devices.

See the [Honeydew README.md](https://cs.opensource.google/fuchsia/fuchsia/+/main:src/testing/end_to_end/honeydew/README.md) to learn more.

### Existing test examples

See [examples](https://cs.opensource.google/fuchsia/fuchsia/+/main:src/testing/end_to_end/examples/) for working examples of existing Lacewing tests.

### Local Manual Mobly Config

Read on if the default generated Mobly config is insufficient.

```sh
$ touch local/my_config.yaml
````

For simplicity, this is an example of a single Fuchsia device testbed.

NOTE: Multi-device testbeds follows a similar configuration but is out-of-scope
of this guide - stay tuned for the "Multi-device testing" guide.
TODO(https://fxbug.dev/42075357)

```yaml
TestBeds:
  - Name: My_Simple_Testbed
    Controllers:
      FuchsiaDevice:
        - name: $FUCHSIA_NODENAME
```

Because the `--ap-ip` CLI flag always generates an `OpenWrtAP` controller, a
manual Mobly config YAML is required to use the legacy `AccessPoint` controller
(or to customize `OpenWrtAP` settings). Add it under `Controllers`:

```yaml
TestBeds:
  - Name: My_Wlan_Testbed
    Controllers:
      FuchsiaDevice:
        - name: $FUCHSIA_NODENAME
      AccessPoint:
        - wan_interface: eth0
          ssh_config:
            host: 192.168.42.11
            port: 22
            user: root
            identity_file: /path/to/ssh_key
```

`$FUCHSIA_NODENAME` need to be manually substituted to fit your
local development environment (More info on this field is in the section
below).

After updating the content of this file, you can pass the absolute path to that
file to your test via the `--config-yaml-path` flag:

```sh
$ fx test //src/testing/end_to_end/examples/my_test_dir:my_test_target \
    --e2e -- --config-yaml-path $FUCHSIA_DIR/local/my_config.yaml
```

You can also update `BUILD.gn` to include it in the `python_mobly_test()`
target:

```gn
python_mobly_test("my_test") {
    ...
    local_config_source = "//local/my_config.yaml"
    ...
}
```

#### $FUCHSIA_NODENAME

`name: $FUCHSIA_NODENAME` is the device-under-test that's accessible from the
host. A quick way to determine what this is in your local environment is to use
`ffx`:

```sh
$ ffx target list
NAME                SERIAL       TYPE             STATE      ADDRS/IP                           RCS
fuchsia-emulator*   <unknown>    core.x64    Product    [fe80::1a1c:ebd2:2db:6104%qemu]    Y
```

The `$FUCHSIA_NODENAME` in the above example would be `fuchsia-emulator`.

NOTE: This may be an emulator or a physical device. If there are multiple
accessible devices, choose only the one to target in the host test.

### Passing Honeydew Configuration

Lacewing supports passing Honeydew configuration (such as `transports`,
`affordances`, `auxiliary_devices`, or device-level keys like `screen_size` and
`configure_on_boot`) using the **exact same key-value structure** in two ways.
Choose where to place a setting based on whether it applies to both infra and
local runs or only to your local desk setup:

* **Use `honeydew_config` in `python_mobly_test()`** for configuration that
  applies to **both infra and local runs** (for example, `affordances`,
  `transports.adb.attempts`, or `transports.ffx.use_monitor_state`).
* **Use a local testbed YAML (directly under `FuchsiaDevice`)** for
  configuration that is **specific to local runs or a specific physical DUT**
  (for example, local `auxiliary_devices` like a PDU or USB power hub where
  infra uses DMC, per-device `transports.adb.serial`, or local host port
  settings). **Values set in a local testbed YAML do not apply to infra runs**,
  because infra generates its testbed from Botanist rather than a local YAML
  file.

1. **Build-time via `honeydew_config` in `python_mobly_test()`** (`BUILD.gn` or
   `BUILD.bazel`), which applies to all `FuchsiaDevice` controllers in the test:

   ```gn
   python_mobly_test("my_test") {
       ...
       honeydew_config = {
           affordances = {
               bluetooth = {
                   implementation = "fuchsia-controller"
               }
           }
           transports = {
               adb = {
                   attempts = 1
               }
               ffx = {
                   use_monitor_state = true
               }
           }
       }
   }
   ```

2. **Local testbed YAML** (`--config-yaml-path` or `local_config_source`),
   placed **directly under `FuchsiaDevice`** (do **not** wrap them inside a
   `honeydew_config:` key in a local YAML; `mobly_driver` rejects
   `honeydew_config:` inside local YAMLs with an error):

   ```yaml
   TestBeds:
     - Name: MyLocalTestbed
       Controllers:
         FuchsiaDevice:
           - name: fuchsia-1234-5678-9abc
             auxiliary_devices:
               power_switch:
                 hardware:
                   pdu_host: 192.168.42.48
                   outlet: 2
                 implementation:
                   module: honeydew.auxiliary_devices.power_switch.power_switch_using_pdu
                   class: PowerSwitchUsingPdu
             transports:
               adb:
                 serial: 127.0.0.1:5555
                 attempts: 5
             screen_size:
               width: 1080
               height: 2400
   ```

#### How `mobly_driver` merges configurations

When running locally with a manual testbed YAML, `mobly_driver` folds every
non-controller key under each `FuchsiaDevice` entry into `honeydew_config` and
recursively deep-merges it with `python_mobly_test`'s `honeydew_config` (plus
`mobly_driver`'s CLI-resolved `transports.ffx` settings) before printing and
passing the generated YAML to Mobly:

* **Disjoint keys are combined** at every nesting level. For example,
  `affordances`, `transports.ffx.use_monitor_state`, and `transports.adb.attempts`
  from `python_mobly_test` combine with `auxiliary_devices`, `screen_size`, and
  `transports.adb.serial` from the local testbed YAML.
* **Top-level Honeydew keys are popped into `honeydew_config`** so the YAML
  printed by `mobly_driver` shows one resolved `honeydew_config` block without
  unmerged or stale duplicate keys.
* **Each `FuchsiaDevice` merges independently** using a deep copy, so
  multi-device testbeds can specify per-device settings (such as distinct
  `transports.adb.serial` values or power switch outlets) while inheriting
  shared `python_mobly_test` configuration.

#### Precedence on conflicting keys and validation

Because `python_mobly_test` `honeydew_config` is test-wide (applies to all
`FuchsiaDevice` controllers) while a local testbed YAML configures each
`FuchsiaDevice` individually:

1. **Local testbed YAML under `FuchsiaDevice` (higher priority):** When the
   exact same leaf key is specified with different values in both places (for
   example, `transports.adb.attempts = 1` in `python_mobly_test` and
   `transports.adb.attempts: 5` under a specific `FuchsiaDevice` in the local
   YAML), the per-device local YAML value takes precedence. `mobly_driver` logs
   a `WARNING` naming the device, the conflicting key, both values, and that
   the local testbed YAML value is used.
2. **`python_mobly_test` `honeydew_config` (lower priority):** Provides
   test-wide defaults for all keys not overridden by a specific `FuchsiaDevice`
   entry in the local testbed YAML.
3. **Nested `honeydew_config:` in a local YAML is rejected:** If a
   `FuchsiaDevice` entry in a local testbed YAML contains a `honeydew_config:`
   key directly, `mobly_driver` raises an error instructing you to place those
   keys directly under `FuchsiaDevice`.

For the two inputs shown above (`python_mobly_test` setting
`transports.adb.attempts = 1` and the local YAML setting
`transports.adb.serial: 127.0.0.1:5555`, `transports.adb.attempts: 5`,
`auxiliary_devices`, and `screen_size`), `mobly_driver` logs a `WARNING` for
`transports.adb.attempts`, prints the merged YAML below, and passes that merged
`honeydew_config` dict directly to `honeydew.create_device()`:

```yaml
TestBeds:
- Controllers:
    FuchsiaDevice:
    - honeydew_config:
        affordances:
          bluetooth:
            implementation: fuchsia-controller
        auxiliary_devices:
          power_switch:
            hardware:
              outlet: 2
              pdu_host: 192.168.42.48
            implementation:
              class: PowerSwitchUsingPdu
              module: honeydew.auxiliary_devices.power_switch.power_switch_using_pdu
        screen_size:
          height: 2400
          width: 1080
        transports:
          adb:
            attempts: 5
            serial: 127.0.0.1:5555
          ffx:
            path: /path/to/ffx
            subtools_search_path: /path/to/host-tools
            use_monitor_state: true
      name: fuchsia-1234-5678-9abc
  Name: MyLocalTestbed
  TestParams:
    ffx-subtools-search-path: /path/to/host-tools
```
