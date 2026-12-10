# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Mobly test for BatteryManager affordance."""

import logging

import fuchsia_base_test
from honeydew import errors
from honeydew.affordances.drivers.charger import types as charger_types
from honeydew.affordances.power.battery_manager import errors as bm_errors
from honeydew.affordances.power.battery_manager import types as bm_types
from mobly import asserts, test_runner

_LOGGER: logging.Logger = logging.getLogger(__name__)


def _safe_override_options(
    options: charger_types.ControlOptions,
) -> charger_types.ControlOptions | None:
    """Picks a single field already present on `options`."""
    if options.charge_term_current_ua is not None:
        return charger_types.ControlOptions(
            charge_term_current_ua=options.charge_term_current_ua
        )
    if options.top_off_duration is not None:
        return charger_types.ControlOptions(
            top_off_duration=options.top_off_duration
        )
    if options.charge_current_limit_ua is not None:
        return charger_types.ControlOptions(
            charge_current_limit_ua=options.charge_current_limit_ua
        )
    if options.float_voltage_uv is not None:
        return charger_types.ControlOptions(
            float_voltage_uv=options.float_voltage_uv
        )
    if options.operating_mode is not None:
        return charger_types.ControlOptions(
            operating_mode=options.operating_mode
        )
    return None


class BatteryManagerAffordanceTests(fuchsia_base_test.FuchsiaBaseTest):
    """BatteryManager affordance functional tests."""

    _paused_governor: str | None = None
    _override_governor: str | None = None
    _global_override_active: bool = False

    async def teardown_test(self) -> None:
        if self._paused_governor is not None:
            try:
                await self.dut.battery_manager.resume(self._paused_governor)
            except errors.HoneydewError as err:
                _LOGGER.warning(
                    "Best-effort resume for governor %s in teardown_test failed: %s",
                    self._paused_governor,
                    err,
                )
            self._paused_governor = None
        if self._override_governor is not None:
            try:
                await self.dut.battery_manager.clear_governor_overrides(
                    self._override_governor
                )
            except errors.HoneydewError as err:
                _LOGGER.warning(
                    "Best-effort clear_governor_overrides for %s in teardown_test failed: %s",
                    self._override_governor,
                    err,
                )
            self._override_governor = None
        if self._global_override_active:
            try:
                await self.dut.battery_manager.clear_overrides()
            except errors.HoneydewError as err:
                _LOGGER.warning(
                    "Best-effort clear_overrides in teardown_test failed: %s",
                    err,
                )
            self._global_override_active = False
        await super().teardown_test()

    async def test_get_state(self) -> None:
        """Verifies `BatteryManager.get_state()` returns charge-control state."""
        state = await self.dut.battery_manager.get_state()
        asserts.assert_is_instance(state, bm_types.BatteryManagerState)
        asserts.assert_is_instance(
            state.overrides, charger_types.ControlOptions
        )
        asserts.assert_is_instance(
            state.effective, charger_types.ControlOptions
        )

    async def test_get_governor_state_and_not_found(self) -> None:
        """Verifies `get_governor_state()` reads configured governors and rejects unknown names."""
        with asserts.assert_raises(bm_errors.GovernorNotFoundError):
            await self.dut.battery_manager.get_governor_state(
                "__nonexistent_governor__"
            )

        state = await self.dut.battery_manager.get_state()
        if not state.governors:
            asserts.skip("No charge governors configured on battery-manager.")
        name = next(iter(state.governors))
        governor = await self.dut.battery_manager.get_governor_state(name)
        asserts.assert_is_instance(governor, bm_types.GovernorState)
        asserts.assert_equal(governor.name, name)

    async def test_pause_and_resume(self) -> None:
        """Verifies `pause()` withdraws votes and `resume()` restores the governor."""
        state = await self.dut.battery_manager.get_state()
        if not state.governors:
            asserts.skip("No charge governors configured on battery-manager.")
        running = next(
            (
                name
                for name, governor in state.governors.items()
                if governor.lifecycle == bm_types.GovernorLifecycle.RUNNING
            ),
            None,
        )
        if running is None:
            asserts.skip("No RUNNING charge governor available to pause.")
        assert running is not None

        self._paused_governor = running
        try:
            await self.dut.battery_manager.pause(running)
            paused = await self.dut.battery_manager.get_governor_state(running)
            asserts.assert_equal(
                paused.lifecycle, bm_types.GovernorLifecycle.PAUSED
            )
            asserts.assert_equal(paused.votes, charger_types.ControlOptions())
        finally:
            await self.dut.battery_manager.resume(running)
            self._paused_governor = None

        resumed = await self.dut.battery_manager.get_governor_state(running)
        asserts.assert_not_equal(
            resumed.lifecycle, bm_types.GovernorLifecycle.PAUSED
        )

    async def test_governor_and_global_overrides(self) -> None:
        """Verifies `set_*override*` and `clear_*overrides` on battery-manager."""
        await self.dut.battery_manager.clear_overrides()
        state = await self.dut.battery_manager.get_state()
        asserts.assert_equal(state.overrides, charger_types.ControlOptions())
        if not state.governors:
            asserts.skip("No charge governors configured on battery-manager.")

        name = next(iter(state.governors))
        await self.dut.battery_manager.clear_governor_overrides(name)
        cleared_gov = await self.dut.battery_manager.get_governor_state(name)
        asserts.assert_equal(
            cleared_gov.overrides, charger_types.ControlOptions()
        )

        gov_options = _safe_override_options(cleared_gov.votes)
        global_options = _safe_override_options(state.effective)
        if gov_options is None and global_options is None:
            asserts.skip(
                "Neither governor votes nor effective controls have a field "
                "for non-disruptive override testing."
            )

        if gov_options is not None:
            self._override_governor = name
            try:
                await self.dut.battery_manager.set_governor_override(
                    name, gov_options
                )
                overridden_gov = (
                    await self.dut.battery_manager.get_governor_state(name)
                )
                asserts.assert_equal(overridden_gov.overrides, gov_options)
            finally:
                await self.dut.battery_manager.clear_governor_overrides(
                    name, gov_options
                )
                self._override_governor = None

            after_gov_clear = await self.dut.battery_manager.get_governor_state(
                name
            )
            asserts.assert_equal(
                after_gov_clear.overrides, charger_types.ControlOptions()
            )

        if global_options is not None:
            self._global_override_active = True
            try:
                await self.dut.battery_manager.set_override(global_options)
                overridden_state = await self.dut.battery_manager.get_state()
                asserts.assert_equal(overridden_state.overrides, global_options)
            finally:
                await self.dut.battery_manager.clear_overrides(global_options)
                self._global_override_active = False

            after_global_clear = await self.dut.battery_manager.get_state()
            asserts.assert_equal(
                after_global_clear.overrides, charger_types.ControlOptions()
            )


if __name__ == "__main__":
    test_runner.main()
