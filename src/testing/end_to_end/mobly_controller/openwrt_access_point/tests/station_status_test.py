# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import unittest
from unittest import mock

import openwrt_access_point
from honeydew.typing import custom_types
from openwrt_access_point.lib import access_point_config


class StationStatusParserTest(unittest.TestCase):
    def test_prefers_signal_avg_per_chain(self) -> None:
        iw_output = (
            "Station aa:bb:cc:dd:ee:ff (on phy1-ap0)\n"
            "\tsignal:  \t-50 [-52, -55] dBm\n"
            "\tsignal avg:\t-53 [-56, -54] dBm\n"
        )
        rssi_per_chain = openwrt_access_point._parse_iw_station_rssi_per_chain(
            iw_output
        )
        assert rssi_per_chain is not None
        self.assertSequenceEqual(rssi_per_chain, (-56, -54))

    def test_falls_back_to_signal_line(self) -> None:
        iw_output = (
            "Station aa:bb:cc:dd:ee:ff (on phy1-ap0)\n"
            "\tsignal:  \t-50 [-52, -55, -60] dBm\n"
            "\tsignal avg:\t-53 dBm\n"
        )
        rssi_per_chain = openwrt_access_point._parse_iw_station_rssi_per_chain(
            iw_output
        )
        assert rssi_per_chain is not None
        self.assertSequenceEqual(rssi_per_chain, (-52, -55, -60))

    def test_returns_none_when_brackets_missing(self) -> None:
        iw_output = (
            "Station aa:bb:cc:dd:ee:ff (on phy1-ap0)\n"
            "\tsignal:  \t-50 dBm\n"
            "\tsignal avg:\t-53 dBm\n"
        )
        self.assertIsNone(
            openwrt_access_point._parse_iw_station_rssi_per_chain(iw_output)
        )

    def test_raises_value_error_on_malformed_values(self) -> None:
        iw_output = "\tsignal avg:\t-53 [-56, bad] dBm\n"
        with self.assertRaises(ValueError):
            openwrt_access_point._parse_iw_station_rssi_per_chain(iw_output)

    def test_traffic_counters_reject_partial_fields(self) -> None:
        iw_output = (
            "Station aa:bb:cc:dd:ee:ff (on phy1-ap0)\n"
            "\trx bytes:\t1234\n"
            "\trx packets:\t12\n"
            "\ttx retries:\t5\n"
        )
        with self.assertRaises(ValueError):
            openwrt_access_point._parse_iw_station_traffic_counters(iw_output)

    def test_traffic_counters_ignore_cross_line_empty_values(self) -> None:
        iw_output = (
            "Station aa:bb:cc:dd:ee:ff (on phy1-ap0)\n"
            "\trx bytes:\n"
            "1234\n"
            "\trx drop misc:\t4\n"
        )
        self.assertIsNone(
            openwrt_access_point._parse_iw_station_traffic_counters(iw_output)
        )

    def test_traffic_counters_and_connected_time_preserve_zero_values(
        self,
    ) -> None:
        iw_output = (
            "Station aa:bb:cc:dd:ee:ff (on phy1-ap0)\n"
            "\trx bytes:\t0\n"
            "\trx packets:\t0\n"
            "\ttx bytes:\t0\n"
            "\ttx packets:\t0\n"
            "\tconnected time:\t0 seconds\n"
        )
        self.assertEqual(
            openwrt_access_point._parse_iw_station_traffic_counters(iw_output),
            openwrt_access_point.StationTrafficCounters(
                rx_bytes=0,
                rx_packets=0,
                tx_bytes=0,
                tx_packets=0,
            ),
        )
        self.assertEqual(
            openwrt_access_point._parse_iw_station_connected_time_sec(
                iw_output
            ),
            0,
        )

    def test_get_sta_status_splits_combined_ubus_and_iw_output(self) -> None:
        mac = custom_types.MacAddress("aa:bb:cc:dd:ee:ff")
        ap = openwrt_access_point.OpenWrtAP.__new__(
            openwrt_access_point.OpenWrtAP
        )
        ap.ssh = mock.MagicMock()

        assoclist_json = json.dumps(
            {
                "results": [
                    {
                        "mac": str(mac),
                        "signal": -53,
                        "noise": -92,
                        "tx": {"rate": 1200900, "he": True, "nss": 2},
                        "rx": {"rate": 960700, "he": True, "nss": 2},
                    }
                ]
            }
        )
        iw_output = (
            "Station aa:bb:cc:dd:ee:ff (on phy1-ap0)\n"
            "\trx bytes:\t12345\n"
            "\trx packets:\t67\n"
            "\ttx bytes:\t8901\n"
            "\ttx packets:\t23\n"
            "\ttx retries:\t0\n"
            "\trx drop misc:\t4\n"
            "\tsignal avg:\t-53 [-56, -54] dBm\n"
            "\tconnected time:\t18 seconds\n"
        )
        ap.ssh.run.side_effect = [
            mock.MagicMock(stdout=b"hostapd.phy1-ap0\n"),
            mock.MagicMock(
                stdout=json.dumps(
                    {
                        "clients": {
                            str(mac): {
                                "auth": True,
                                "assoc": True,
                                "authorized": True,
                            }
                        }
                    }
                ).encode("utf-8")
            ),
            mock.MagicMock(
                stdout=f"{assoclist_json}\n---IW_STATION---\n{iw_output}".encode(
                    "utf-8"
                )
            ),
        ]

        status = ap.get_sta_status(mac, access_point_config.Band.BAND_5G)
        self.assertTrue(status.authorized)
        self.assertEqual(status.rssi, -53)
        self.assertEqual(status.snr, 39)
        self.assertEqual(status.tx_rate_mbps, 1200.9)
        self.assertEqual(status.rx_rate_mbps, 960.7)
        assert status.rssi_per_chain is not None
        self.assertSequenceEqual(status.rssi_per_chain, (-56, -54))
        self.assertEqual(
            status.traffic_counters,
            openwrt_access_point.StationTrafficCounters(
                rx_bytes=12345,
                rx_packets=67,
                tx_bytes=8901,
                tx_packets=23,
            ),
        )
        self.assertEqual(status.connected_time_sec, 18)

    def test_get_sta_status_handles_missing_iw_output(self) -> None:
        mac = custom_types.MacAddress("aa:bb:cc:dd:ee:ff")
        ap = openwrt_access_point.OpenWrtAP.__new__(
            openwrt_access_point.OpenWrtAP
        )
        ap.ssh = mock.MagicMock()
        ap.ssh.run.side_effect = [
            mock.MagicMock(stdout=b"hostapd.phy1-ap0\n"),
            mock.MagicMock(
                stdout=json.dumps(
                    {
                        "clients": {
                            str(mac): {
                                "auth": True,
                                "assoc": False,
                                "authorized": False,
                            }
                        }
                    }
                ).encode("utf-8")
            ),
            mock.MagicMock(stdout=b'{"results": []}\n---IW_STATION---\n'),
        ]

        status = ap.get_sta_status(mac, access_point_config.Band.BAND_5G)
        self.assertTrue(status.auth)
        self.assertFalse(status.assoc)
        self.assertIsNone(status.rssi)
        self.assertIsNone(status.rssi_per_chain)
        self.assertIsNone(status.traffic_counters)
        self.assertIsNone(status.connected_time_sec)


if __name__ == "__main__":
    unittest.main()
