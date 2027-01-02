# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Switches the DUT through every USB peripheral config, including empty.

Starting from the config the DUT boots with, e.g. `cdc,adb,vsock`, the test
runs `usb-cli set-config` for every non-empty subset of those functions, in
every order. After each switch it checks that the DUT reports the new config,
that the host sees the right interfaces, that FFX and ADB carry traffic, and
that `usb-cli diag` shows no health errors or stuck DWC3 endpoints. It then
clears all functions via both `""` and `"none"`, checking host de-enumeration,
empty `get-config`, and serial `usb-cli diag`, and restores both a single
function and the starting config.

This guards against a bug where each DWC3 endpoint kept the TRB ring that it
got when first enabled after boot. An endpoint that was Interrupt then wedged
once it carried traffic as Bulk. Which endpoints each function gets depends on
which function starts first, and that can change from boot to boot. So the test
logs the endpoint types and traffic, and fails (or, without ADB, warns) if a
run never hit that case. For that, it assumes that the DUT hasn't switched
configs since boot.

`usb-cli` runs on the serial console, the only transport that survives a
switch, so the Mobly config must provide `serial_socket`.
"""

import contextlib
import logging
import time
import typing
from collections.abc import Iterator
from typing import Any

import fuchsia_base_test
from honeydew import errors as honeydew_errors
from honeydew.device_classes import android_device
from honeydew.typing import custom_types
from mobly import asserts, expects, records, signals, test_runner
from usb_lib import sysfs_usb
from usb_lib.sysfs_usb import find_host_device
from usb_lib.usb_cli_diag import (
    find_dut_diag_problems,
    find_dut_empty_diag_problems,
    get_endpoint_bytes,
    get_endpoint_types,
    parse_dwc3_endpoints,
)
from usb_lib.usb_config import (
    FUNCTION_INTERFACES,
    FUNCTION_PIDS,
    GOOGLE_USB_VID,
    build_config_matrix,
    get_usb_config,
    parse_get_config,
    set_usb_config,
)
from usb_lib.usb_traffic import (
    DEFAULT_TRANSFER_SIZE_BYTES,
    check_adb_traffic,
    check_cdc_traffic,
)

_LOGGER: logging.Logger = logging.getLogger(__name__)

# How long the host may take to see the DUT again after a switch.
_ENUMERATION_TIMEOUT_SEC = 30.0
# How long FFX and ADB may take to reconnect once the host sees the DUT.
_RECONNECT_TIMEOUT_SEC = 60
# How long to keep retrying `usb-cli get-config`. The serial console can drop
# output for a while, e.g. while Android boots and floods it with logs.
_GET_CONFIG_TIMEOUT_SEC = 60.0


@contextlib.contextmanager
def _expect_no_raises(message: str) -> Iterator[None]:
    """Records an exception as a test failure, and carries on.

    Does what `expects.expect_no_raises` does. Fuchsia's Mobly stub types
    that as a generator, so it can't be used in a `with` statement.
    """
    try:
        yield
    except (signals.TestAbortSignal, honeydew_errors.FatalDeviceError):
        raise
    except Exception as e:
        record = records.ExceptionRecord(e)
        record.details = f"{message}: {str(record.details)}"
        _LOGGER.exception(record.details)
        expects.recorder.add_error(record)


class UsbConfigSwitchTest(fuchsia_base_test.FuchsiaBaseTest):
    """Switches through every USB config and checks that each one works."""

    async def setup_test(self) -> None:
        # Set these first, because Mobly runs teardown_test even if
        # setup_test fails.
        self._initial: list[str] = []
        self._current: list[str] = []
        self._switched: bool = False
        self._android_dut: android_device.AndroidDevice | None = None
        self._ffx_function: str = "cdc"
        self._ffx_config: Any = None
        await super().setup_test()

        self._ffx_config = self.dut.ffx.config
        self._ffx_function = (
            "vsock"
            if isinstance(
                self.dut.ffx.get_target_address(), custom_types.UsbAddress
            )
            else "cdc"
        )
        serial = await self.dut.serial_number()
        if not serial:
            raise signals.TestError("The DUT has no serial number")
        self._serial: str = serial
        configurations = self._get_config()["configurations"]
        asserts.assert_equal(
            len(configurations), 1, "Expected exactly one USB configuration"
        )
        self._initial = self._current = list(configurations[0])
        unknown = set(self._initial) - set(FUNCTION_INTERFACES)
        asserts.assert_false(
            unknown, f"No expectations for USB functions {sorted(unknown)}"
        )
        if len(self._initial) < 2:
            asserts.skip(f"Need two or more USB functions, got {self._initial}")
        if "adb" in self._initial:
            asserts.assert_is_instance(self.dut, android_device.AndroidDevice)
            android_dut = typing.cast(android_device.AndroidDevice, self.dut)
            # Honeydew can only set up ADB while the DUT exposes it.
            _ = android_dut.adb
            self._android_dut = android_dut

    def test_usb_config_switch(self) -> None:
        """Switches to every config made from the starting functions."""
        # The type of each DWC3 endpoint when the test first saw it enabled,
        # the last byte count of each, and each endpoint that was Interrupt
        # when first seen and then carried a full transfer as Bulk, e.g.
        # "endpoint-0x05 in cdc". That is the case that caused endpoints to
        # wedge.
        self._first_types: dict[str, str] = {}
        self._endpoint_bytes: dict[str, int] = {}
        self._triggers: list[str] = []
        matrix = build_config_matrix(self._initial)
        _LOGGER.info(
            "Testing %d USB configs: %s",
            len(matrix),
            " ".join(",".join(config) for config in matrix),
        )
        # Check the starting config too. That also records the endpoint types
        # at boot, which decide where the bug can happen.
        self._check(self._initial)
        for config in matrix:
            self._switch_to(config)
            self._check(config)

        # Verify clearing all USB peripheral functions via both "" and "none",
        # checking host de-enumeration, empty get-config, and serial diag, and
        # restoring both a single function and the full starting configuration.
        self._switch_to_empty("")
        self._check_empty()
        self._switch_to([self._initial[0]])
        self._check([self._initial[0]])
        self._switch_to_empty("none")
        self._check_empty()
        self._switch_to(self._initial)
        errors_before = expects.recorder.error_count
        self._check(self._initial)
        if expects.recorder.error_count == errors_before:
            self._switched = False
        if self._triggers:
            _LOGGER.info(
                "DWC3 endpoints that were Interrupt when first seen and then "
                "carried a full transfer as Bulk: %s",
                ", ".join(self._triggers),
            )
        elif not expects.recorder.has_error:
            # Only if the run passed. In a failed run, a stuck endpoint may
            # never have completed a full transfer.
            msg = (
                "No DWC3 endpoint that was Interrupt when first seen carried "
                "a full transfer as Bulk"
            )
            if {"cdc", "adb"} <= set(self._initial):
                asserts.fail(msg)
            # Without ADB, e.g. on `cdc,vsock`, only VSOCK reuses `cdc`'s
            # Interrupt endpoint when `cdc` starts first at boot.
            _LOGGER.warning(msg)

    async def teardown_test(self) -> None:
        try:
            if self._switched:
                try:
                    self._switch_to(self._initial)
                except signals.TestFailure as e:
                    # If a function bind race put CDC or ADB on a wedged
                    # endpoint, a second switch can bind in a working order.
                    _LOGGER.warning("Restore failed, retrying once: %s", e)
                    self._switch_to(self._initial)
        finally:
            self.dut.ffx.set_available(True)
            self.dut.fuchsia_controller.set_available(True)
            if self._android_dut is not None:
                self._android_dut.adb.set_available(True)
            # Its health check needs FFX and ADB, so restore first.
            await super().teardown_test()

    def _set_transports_for_config(self, config: list[str]) -> None:
        """Updates Honeydew transport availability for `config`."""
        # FFX/FC target address resolution stays pinned to the startup address
        # family (UsbAddress for vsock, IpPort for cdc).
        ffx_available = self._ffx_function in config
        self.dut.ffx.set_available(ffx_available)
        self.dut.fuchsia_controller.set_available(ffx_available)
        if self._android_dut is not None:
            self._android_dut.adb.set_available("adb" in config)

    def _switch_to(self, config: list[str]) -> None:
        """Switches to `config`, and waits until the DUT is back.

        Raises:
            signals.TestFailure: The DUT didn't come back. The message also
                says what `usb-cli diag` over serial shows.
        """
        label = ",".join(config)
        _LOGGER.info(
            "Switching USB config from %s to %s", ",".join(self._current), label
        )
        start = time.monotonic()
        before = find_host_device(self._serial)
        self._current = config
        self._switched = True
        set_usb_config(self.dut, label)

        # Wait for a new enumeration and SET_CONFIGURATION (when sysfs adds
        # interface directories). The PID alone isn't enough, because e.g.
        # `cdc,adb` and `adb,cdc` have the same PID.
        pid = FUNCTION_PIDS[frozenset(config)]
        deadline = time.monotonic() + _ENUMERATION_TIMEOUT_SEC
        while True:
            device = find_host_device(self._serial)
            if (
                device
                and device.pid == pid
                and device.interfaces
                and (before is None or device.dev_path != before.dev_path)
            ):
                break
            if time.monotonic() > deadline:
                raise signals.TestFailure(
                    f"The host didn't see {GOOGLE_USB_VID:04x}:{pid:04x} "
                    f"within {_ENUMERATION_TIMEOUT_SEC}s of switching to "
                    f"{label}. {self._describe_diag(label)}. "
                    "Host devices: "
                    f"{sysfs_usb.describe_usb_devices(target_vid=GOOGLE_USB_VID)}"
                )
            time.sleep(0.5)

        self._set_transports_for_config(config)
        try:
            if "adb" in config:
                assert self._android_dut is not None
                # Wait up to _RECONNECT_TIMEOUT_SEC for adbd before
                # after_connect(), whose health_check() (called directly or
                # via resolve_device_address()) caps ADB at 30s.
                self._android_dut.adb.check_connection(
                    timeout=_RECONNECT_TIMEOUT_SEC, attempts=1
                )
            self.dut.usb.after_connect(timeout=_RECONNECT_TIMEOUT_SEC)
        except honeydew_errors.HoneydewError as e:
            # The diag result goes first, because FFX errors can be long.
            raise signals.TestFailure(
                f"The DUT didn't reconnect after switching to {label}. "
                f"{self._describe_diag(label)}. Error: {e}"
            ) from e
        _LOGGER.info("Switched to %s in %.1fs", label, time.monotonic() - start)

    def _switch_to_empty(self, config_arg: str = "") -> None:
        """Clears all USB functions via `set-config` and waits for host detach.

        Args:
            config_arg: Empty-config argument to pass to `usb-cli set-config`
                (e.g. `""` or `"none"`).

        Raises:
            signals.TestFailure: If the host still sees the USB device after
                `_ENUMERATION_TIMEOUT_SEC`.
        """
        prev_label = ",".join(self._current) or "<empty>"
        _LOGGER.info(
            "Switching USB config from %s to <empty> (arg=%r)",
            prev_label,
            config_arg,
        )
        start = time.monotonic()
        self._current = []
        self._switched = True
        set_usb_config(self.dut, config_arg)
        self._set_transports_for_config([])

        deadline = time.monotonic() + _ENUMERATION_TIMEOUT_SEC
        while True:
            device = find_host_device(self._serial)
            if device is None:
                break
            if time.monotonic() > deadline:
                raise signals.TestFailure(
                    f"The host still saw {self._serial} ({device}) "
                    f"{_ENUMERATION_TIMEOUT_SEC}s after switching to empty "
                    f"({config_arg!r}). "
                    f"{self._describe_diag('<empty>', empty=True)}. "
                    "Host devices: "
                    f"{sysfs_usb.describe_usb_devices(target_vid=GOOGLE_USB_VID)}"
                )
            time.sleep(0.5)
        _LOGGER.info(
            "Cleared USB config (%r) in %.1fs",
            config_arg,
            time.monotonic() - start,
        )

    def _check_empty(self) -> None:
        """Checks that the empty USB config is reported cleanly and detached."""
        with _expect_no_raises("[<empty>] usb-cli get-config"):
            reported = self._get_config()
            asserts.assert_equal(
                reported.get("configurations"), [], "configurations"
            )
            asserts.assert_equal(
                (reported.get("id_vendor"), reported.get("id_product")),
                (GOOGLE_USB_VID, 0),
                "VID, PID",
            )
        with _expect_no_raises("[<empty>] host de-enumerated"):
            asserts.assert_is_none(
                find_host_device(self._serial),
                "Expected host USB device to remain de-enumerated",
            )
        with _expect_no_raises("[<empty>] usb-cli diag"):
            self._check_empty_diag()

    def _check_empty_diag(self) -> None:
        """Checks `usb-cli diag` over serial when no USB functions are configured."""
        problems = self._run_diag("<empty>", over_ffx=False, empty=True)
        asserts.assert_false(problems, f"usb-cli diag: {problems}")

    def _check(self, config: list[str]) -> None:
        """Checks that `config` works. Records failures and carries on."""
        label = ",".join(config)
        with _expect_no_raises(f"[{label}] usb-cli get-config"):
            self._check_reported_config(config)
        with _expect_no_raises(f"[{label}] host interfaces"):
            self._check_host_interfaces(config)
        if "cdc" in config:
            with _expect_no_raises(f"[{label}] CDC traffic"):
                check_cdc_traffic(
                    self.dut,
                    serial=self._serial,
                    ffx_cfg=self._ffx_config,
                )
        if "adb" in config:
            with _expect_no_raises(f"[{label}] ADB traffic"):
                check_adb_traffic(self.dut)
        # Last, so the rings have just carried traffic.
        with _expect_no_raises(f"[{label}] usb-cli diag"):
            self._check_diag(config)

    def _get_config(self) -> dict[str, Any]:
        """Runs `usb-cli get-config` and returns the JSON it prints."""
        deadline = time.monotonic() + _GET_CONFIG_TIMEOUT_SEC
        while True:
            output = get_usb_config(self.dut)
            reported = parse_get_config(output)
            if reported is not None:
                return reported
            if time.monotonic() > deadline:
                raise signals.TestFailure(
                    "Couldn't parse `usb-cli get-config` output for "
                    f"{_GET_CONFIG_TIMEOUT_SEC:.0f}s. Last output: {output!r}"
                )
            time.sleep(1)

    def _check_reported_config(self, config: list[str]) -> None:
        reported = self._get_config()
        asserts.assert_equal(
            reported.get("configurations"), [config], "configurations"
        )
        asserts.assert_equal(
            (reported.get("id_vendor"), reported.get("id_product")),
            (GOOGLE_USB_VID, FUNCTION_PIDS[frozenset(config)]),
            "VID, PID",
        )

    def _check_host_interfaces(self, config: list[str]) -> None:
        expected = sorted(i for f in config for i in FUNCTION_INTERFACES[f])
        # The host can list the device before all of its interfaces.
        deadline = time.monotonic() + 5
        while True:
            device = find_host_device(self._serial)
            actual = device.interfaces if device else None
            if actual == expected or time.monotonic() > deadline:
                break
            time.sleep(0.5)
        asserts.assert_equal(actual, expected, "class/subclass/protocol")

    def _check_diag(self, config: list[str]) -> None:
        """Checks that `usb-cli diag` shows no errors or stuck endpoints."""
        problems = self._run_diag(
            ",".join(config),
            over_ffx=self._ffx_function in config,
        )
        asserts.assert_false(problems, f"usb-cli diag: {problems}")

    def _describe_diag(self, label: str, *, empty: bool = False) -> str:
        """Runs `usb-cli diag` over serial, and says what it shows.

        For when the DUT doesn't come back, so it skips FFX, and it doesn't
        raise if the serial command fails.
        """
        try:
            problems = self._run_diag(label, over_ffx=False, empty=empty)
        except honeydew_errors.HoneydewError as e:
            return f"usb-cli diag over serial failed too: {e}"
        if not problems:
            return "usb-cli diag over serial shows no problems"
        return f"usb-cli diag over serial: {problems}"

    def _run_diag(
        self, label: str, over_ffx: bool, *, empty: bool = False
    ) -> list[str]:
        """Runs `usb-cli diag`, and returns the problems that it shows.

        Also logs the DWC3 endpoint types.
        """
        if empty:
            problems, output = find_dut_empty_diag_problems(self.dut)
        else:
            problems, output = find_dut_diag_problems(
                self.dut, over_ffx=over_ffx
            )
        self._log_endpoint_types(label, output)
        return problems

    def _log_endpoint_types(self, label: str, output: str) -> None:
        """Logs the DWC3 endpoint types, and which could wedge.

        Those are the Bulk endpoints that were Interrupt when the test first
        saw them enabled. One only counts if it has carried a full transfer
        since the last check.
        """
        endpoints = parse_dwc3_endpoints(output)
        types = get_endpoint_types(endpoints)
        total_bytes = get_endpoint_bytes(endpoints)
        for name, kind in types.items():
            self._first_types.setdefault(name, kind)
        # Bulk endpoints that were Interrupt when first seen, with the bytes
        # that each carried since the last check. Serial can garble a count,
        # so never go below 0.
        exposed = {
            name: max(
                total_bytes.get(name, 0) - self._endpoint_bytes.get(name, 0), 0
            )
            for name, kind in types.items()
            if kind == "Bulk" and self._first_types[name] == "Interrupt"
        }
        self._endpoint_bytes.update(total_bytes)
        self._triggers += [
            f"{name} in {label}"
            for name, carried in exposed.items()
            if carried >= DEFAULT_TRANSFER_SIZE_BYTES
        ]
        _LOGGER.info(
            "[%s] DWC3 endpoint types: %s. Bulk, but Interrupt when first "
            "seen: %s",
            label,
            types,
            ", ".join(
                f"{name} carried {carried} bytes since the last check"
                for name, carried in exposed.items()
            )
            or "none",
        )


if __name__ == "__main__":
    test_runner.main()
