# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for OpenWrtAP.stop_wifi()."""

import json
import unittest
from unittest import mock

import openwrt_access_point


def _make_ap() -> tuple[openwrt_access_point.OpenWrtAP, mock.MagicMock]:
    ap = openwrt_access_point.OpenWrtAP.__new__(openwrt_access_point.OpenWrtAP)
    ssh = mock.MagicMock()
    ap.ssh = ssh
    return ap, ssh


def _wireless_status(
    radio0: tuple[bool, bool], radio1: tuple[bool, bool]
) -> mock.MagicMock:
    payload = {
        "radio0": {"up": radio0[0], "pending": radio0[1]},
        "radio1": {"up": radio1[0], "pending": radio1[1]},
    }
    return mock.MagicMock(stdout=json.dumps(payload).encode("utf-8"))


class StopWifiTest(unittest.TestCase):
    @mock.patch.object(openwrt_access_point, "time", autospec=True)
    def test_stop_wifi_returns_when_all_radios_are_down(
        self, mock_time: mock.MagicMock
    ) -> None:
        mock_time.monotonic.return_value = 100.0
        ap, ssh = _make_ap()
        ssh.run.side_effect = [
            mock.MagicMock(stdout=b""),
            _wireless_status((False, False), (False, False)),
        ]

        ap.stop_wifi()

        self.assertSequenceEqual(
            ssh.run.call_args_list,
            (
                mock.call("wifi down"),
                mock.call("ubus call network.wireless status"),
            ),
        )
        mock_time.sleep.assert_not_called()

    @mock.patch.object(openwrt_access_point, "time", autospec=True)
    def test_stop_wifi_polls_until_radios_are_down_and_not_pending(
        self, mock_time: mock.MagicMock
    ) -> None:
        mock_time.monotonic.side_effect = [100.0, 100.5, 101.0]
        ap, ssh = _make_ap()
        ssh.run.side_effect = [
            mock.MagicMock(stdout=b""),
            _wireless_status((True, False), (False, True)),
            _wireless_status((False, False), (False, True)),
            _wireless_status((False, False), (False, False)),
        ]

        ap.stop_wifi(timeout_sec=15)

        self.assertEqual(mock_time.sleep.call_count, 2)
        self.assertEqual(ssh.run.call_count, 4)

    @mock.patch.object(openwrt_access_point, "time", autospec=True)
    def test_stop_wifi_raises_on_timeout(
        self, mock_time: mock.MagicMock
    ) -> None:
        mock_time.monotonic.side_effect = [100.0, 100.5, 115.0]
        ap, ssh = _make_ap()
        ssh.run.side_effect = [
            mock.MagicMock(stdout=b""),
            _wireless_status((False, False), (False, True)),
            _wireless_status((False, False), (False, True)),
        ]

        with self.assertRaisesRegex(
            RuntimeError, r"Wi-Fi failed to stop within 15s.*radio1"
        ):
            ap.stop_wifi(timeout_sec=15)

        self.assertEqual(mock_time.sleep.call_count, 1)


if __name__ == "__main__":
    unittest.main()
