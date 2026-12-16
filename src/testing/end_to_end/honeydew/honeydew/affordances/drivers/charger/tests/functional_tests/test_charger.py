# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Mobly test for Charger affordance."""

import logging

import fuchsia_base_test
from honeydew import errors
from honeydew.affordances.drivers.charger import charger
from honeydew.affordances.drivers.charger import types as charger_types
from mobly import asserts, test_runner

_LOGGER: logging.Logger = logging.getLogger(__name__)


def _safe_override_options(
    status: charger_types.ChargerStatus,
) -> charger_types.ControlOptions | None:
    """Picks a non-power-path ControlOptions field already reported on the device."""
    if status.charge_term_current_ua is not None:
        return charger_types.ControlOptions(
            charge_term_current_ua=status.charge_term_current_ua
        )
    if status.top_off_duration is not None:
        return charger_types.ControlOptions(
            top_off_duration=status.top_off_duration
        )
    if status.charge_current_limit_ua is not None:
        return charger_types.ControlOptions(
            charge_current_limit_ua=status.charge_current_limit_ua
        )
    return None


class ChargerAffordanceTests(fuchsia_base_test.FuchsiaBaseTest):
    """Charger affordance functional tests."""

    _override_active: bool = False

    async def setup_class(self) -> None:
        await super().setup_class()
        self._override_active = False
        if self.dut.charger.is_debug_supported():
            try:
                await self.dut.charger.clear_overrides()
            except errors.HoneydewError as err:
                _LOGGER.warning(
                    "Best-effort clear_overrides in setup_class failed: %s",
                    err,
                )

    async def teardown_test(self) -> None:
        if self._override_active:
            try:
                await self.dut.charger.clear_overrides()
            except errors.HoneydewError as err:
                _LOGGER.warning(
                    "Best-effort clear_overrides in teardown_test failed: %s",
                    err,
                )
            self._override_active = False
        await super().teardown_test()

    async def test_get_spec(self) -> None:
        """Verifies Charger.get_spec() returns static charger metadata."""
        spec = await self.dut.charger.get_spec()
        asserts.assert_is_instance(spec, charger_types.ChargerSpec)
        asserts.assert_is_not_none(spec.supported_options)

    async def test_get_status(self) -> None:
        """Verifies Charger.get_status() returns live charger telemetry."""
        status = await self.dut.charger.get_status()
        asserts.assert_is_instance(status, charger_types.ChargerStatus)
        asserts.assert_is_not_none(status.online)

    async def test_configure_watch_and_watch(self) -> None:
        """Verifies Charger.configure_watch() and Charger.watch()."""
        spec = await self.dut.charger.get_spec()
        if (
            spec.supported_options is None
            or spec.supported_options.interest is None
        ):
            asserts.skip(
                "Charger driver does not advertise watch interest options."
            )
        assert spec.supported_options is not None
        assert spec.supported_options.interest is not None

        effective = await self.dut.charger.configure_watch(
            interest=spec.supported_options.interest
        )
        asserts.assert_is_instance(effective, charger_types.WatchOptions)
        asserts.assert_is_not_none(effective.interest)

        watched = await self.dut.charger.watch()
        asserts.assert_is_instance(watched, charger_types.ChargerStatus)

    async def test_debug_overrides(self) -> None:
        """Verifies Charger.set_override() and Charger.clear_overrides()."""
        if not self.dut.charger.is_debug_supported():
            asserts.skip(
                f"{charger.CHARGER_DEBUG_SERVICE} is not available on "
                f"{self.dut.device_name}."
            )

        status = await self.dut.charger.get_status()
        options = _safe_override_options(status)
        if options is not None:
            self._override_active = True
            try:
                await self.dut.charger.set_override(options)
            finally:
                await self.dut.charger.clear_overrides(options)
                self._override_active = False

        await self.dut.charger.clear_overrides()


if __name__ == "__main__":
    test_runner.main()
