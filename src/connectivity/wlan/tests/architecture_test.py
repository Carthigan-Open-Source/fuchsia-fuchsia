# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests verifying WLAN Python test skip and setup_class abort rules."""

import textwrap
import unittest

from wlan_architecture_check import architecture_check

_SELF_REL_PATH = "src/connectivity/wlan/tests/architecture_test.py"
_BUILD_GN_PATH = "src/connectivity/wlan/tests/BUILD.gn"

_SCANNED_DIRECTORIES = frozenset(
    {
        "src/connectivity/wlan/tests",
        "src/testing/end_to_end/mobly_base_tests/fuchsia_wlan_base_test",
        "src/testing/end_to_end/honeydew/honeydew/affordances/connectivity/wlan/wlan_policy/tests",
        "src/testing/end_to_end/honeydew/honeydew/affordances/connectivity/wlan/wlan_policy_ap/tests",
    }
)

# Pre-existing runtime skips (file path, enclosing qualname).
# New WLAN tests must manage testbed exclusions in GN instead.
_RUNTIME_SKIP_ALLOWLIST = frozenset(
    {
        (
            "src/connectivity/wlan/tests/wlancfg/RebootTest.py",
            "RebootTest.run_reboot_test",
        ),
        (
            "src/connectivity/wlan/tests/wlancfg/WmmTest.py",
            "WmmTest.test_wfa_ac_param_degrade_VI",
        ),
        (
            "src/connectivity/wlan/tests/wlancfg/WmmTest.py",
            "WmmTest.test_wfa_acm_bit_on_VI",
        ),
        (
            "src/connectivity/wlan/tests/wlancfg/WmmTest.py",
            "WmmTest.test_wfa_traffic_diff_two_stations_staut_BE_secondary_VI_BE",
        ),
        (
            "src/connectivity/wlan/tests/wlancfg/WmmTest.py",
            "WmmTest.test_wfa_traffic_diff_two_stations_staut_BK_secondary_BE_BK",
        ),
        (
            "src/connectivity/wlan/tests/wlancfg/WmmTest.py",
            "WmmTest.test_wfa_traffic_diff_two_stations_staut_VI_secondary_BE",
        ),
        (
            "src/connectivity/wlan/tests/wlancfg/WmmTest.py",
            "WmmTest.test_wfa_traffic_diff_two_stations_staut_VI_secondary_VO_VI",
        ),
        (
            "src/testing/end_to_end/honeydew/honeydew/affordances/connectivity/wlan/wlan_policy/tests/functional_tests.py",
            "WlanPolicyTests.test_ap_auto_connect",
        ),
    }
)


class ArchitectureTests(unittest.TestCase):
    """Verifies WLAN Python test skip and setup_class abort rules via AST."""

    def test_tracked_wlan_python_files_complete(self) -> None:
        architecture_check.verify_tracked_files_complete(
            self,
            scanned_directories=_SCANNED_DIRECTORIES,
            self_rel_path=_SELF_REL_PATH,
            build_gn_path=_BUILD_GN_PATH,
        )

    def test_no_banned_skips_or_setup_class_aborts(self) -> None:
        architecture_check.verify_no_banned_skips_or_aborts(
            self,
            runtime_skip_allowlist=_RUNTIME_SKIP_ALLOWLIST,
        )

    def test_find_violations(self) -> None:
        sample = textwrap.dedent(
            '''\
            """asserts.skip("ignored in docstring")"""
            from mobly import asserts, signals
            from mobly.asserts import abort_all, skip_if

            class SampleTest:
                async def setup_class(self) -> None:
                    raise signals.TestError("allowed in setup_class")
                    raise signals.TestAbortClass("banned")
                    asserts.abort_class_if(True, "banned")
                    abort_all("banned")

                def test_case(self) -> None:
                    # signals.TestSkip("ignored in comment")
                    asserts.abort_class("allowed outside setup_class")
                    asserts.skip("banned")
                    raise signals.TestSkip("banned")
                    skip_if(True, "banned")
            '''
        )
        self.assertEqual(
            architecture_check.find_violations(
                "src/connectivity/wlan/tests/wlanix/SampleTest.py", sample
            ),
            (
                (
                    (8, "SampleTest.setup_class"),
                    (9, "SampleTest.setup_class"),
                    (10, "SampleTest.setup_class"),
                ),
                (
                    (15, "SampleTest.test_case"),
                    (16, "SampleTest.test_case"),
                    (17, "SampleTest.test_case"),
                ),
            ),
        )
        self.assertEqual(
            architecture_check.find_violations(
                "src/connectivity/wlan/tests/core/PhyCompliance11ACTest.py",
                sample,
            ),
            (
                (
                    (8, "SampleTest.setup_class"),
                    (9, "SampleTest.setup_class"),
                    (10, "SampleTest.setup_class"),
                ),
                (),
            ),
        )


if __name__ == "__main__":
    unittest.main()
