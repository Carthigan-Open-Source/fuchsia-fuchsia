# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import os
import unittest
from collections.abc import Sequence
from typing import Any
from unittest import mock

from daemon import ffx_utils, target_discovery


class TargetDiscoveryTests(unittest.IsolatedAsyncioTestCase):
    @mock.patch.object(
        ffx_utils,
        "run_ffx_json",
        autospec=True,
        spec_set=True,
    )
    async def test_resolve_target_prefers_env_vars(
        self, mock_run_ffx: mock.AsyncMock
    ) -> None:
        with mock.patch.dict(
            os.environ,
            {
                "FUCHSIA_DEVICE_ADDR": "192.0.2.10:8022",
                "FUCHSIA_NODENAME": "node-a",
            },
            clear=False,
        ):
            self.assertEqual(
                await target_discovery.resolve_target_specifier(),
                "192.0.2.10:8022",
            )
        mock_run_ffx.assert_not_awaited()

        with mock.patch.dict(
            os.environ,
            {"FUCHSIA_DEVICE_ADDR": "", "FUCHSIA_NODENAME": "node-b"},
            clear=False,
        ):
            self.assertEqual(
                await target_discovery.resolve_target_specifier(),
                "node-b",
            )
        mock_run_ffx.assert_not_awaited()

    @mock.patch.object(
        ffx_utils,
        "run_ffx_json",
        autospec=True,
        spec_set=True,
    )
    async def test_resolve_target_ffx_fallback_cases(
        self, mock_run_ffx: mock.AsyncMock
    ) -> None:
        cases: Sequence[tuple[str, list[dict[str, Any]], str]] = (
            (
                "single_nodename",
                [{"nodename": "emu-1", "is_default": False}],
                "emu-1",
            ),
            (
                "default_among_multiple",
                [
                    {"nodename": "emu-1", "is_default": False},
                    {"nodename": "emu-2", "is_default": True},
                ],
                "emu-2",
            ),
            (
                "unknown_nodename_falls_back_to_ipv6_address",
                [
                    {
                        "nodename": "<unknown>",
                        "is_default": False,
                        "addresses": [{"ip": "fe80::1", "ssh_port": 8022}],
                    }
                ],
                "[fe80::1]:8022",
            ),
        )
        with mock.patch.dict(
            os.environ,
            {"FUCHSIA_DEVICE_ADDR": "", "FUCHSIA_NODENAME": ""},
            clear=False,
        ):
            for name, payload, expected in cases:
                with self.subTest(case=name):
                    mock_run_ffx.return_value = payload
                    self.assertEqual(
                        await target_discovery.resolve_target_specifier(),
                        expected,
                    )

            with self.subTest(case="no_targets"):
                empty_targets: list[dict[str, Any]] = []
                mock_run_ffx.return_value = empty_targets
                with self.assertRaisesRegex(
                    target_discovery.TargetDiscoveryError,
                    "No Fuchsia targets found",
                ):
                    await target_discovery.resolve_target_specifier()

            with self.subTest(case="ambiguous_targets"):
                mock_run_ffx.return_value = [
                    {"nodename": "emu-1", "is_default": False},
                    {"nodename": "emu-2", "is_default": False},
                ]
                with self.assertRaisesRegex(
                    target_discovery.TargetDiscoveryError,
                    "Multiple Fuchsia targets found",
                ):
                    await target_discovery.resolve_target_specifier()

    def test_format_target_address_variants(self) -> None:
        self.assertEqual(
            target_discovery.format_target_address({"type": "Usb", "cid": 3}),
            "usb:cid:3",
        )
        self.assertEqual(
            target_discovery.format_target_address(
                {"type": "VSock", "cid": 42}
            ),
            "vsock:cid:42",
        )
        self.assertEqual(
            target_discovery.format_target_address(
                {"type": "Uart", "endpoint": "/dev/ttyUSB0"}
            ),
            "uart:/dev/ttyUSB0",
        )
        self.assertIsNone(
            target_discovery.format_target_address({"type": "Usb", "cid": True})
        )
        self.assertEqual(
            target_discovery.format_target_address(
                {
                    "type": "Ip",
                    "ip": "fe80::1",
                    "scope_id": True,
                    "ssh_port": True,
                }
            ),
            "[fe80::1]",
        )


if __name__ == "__main__":
    unittest.main()
