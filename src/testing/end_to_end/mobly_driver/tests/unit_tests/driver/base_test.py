# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for mobly_driver/driver/base.py."""

import os
import unittest
from typing import Any
from unittest.mock import patch

from mobly_driver.driver import base
from parameterized import parameterized


class _FakeDriver(base.BaseDriver):
    """Concrete BaseDriver subclass for unit testing."""

    def generate_test_config(self) -> str:
        return ""

    def teardown(self, *args: Any, **kwargs: Any) -> None:
        pass


class BaseMoblyDriverTest(unittest.TestCase):
    """Base Mobly Driver tests"""

    @parameterized.expand(
        [
            (
                "output_path specified",
                "/user/path",
                {
                    base.TEST_OUTDIR_ENV: "/env/path",
                },
                "/user/path",
            ),
            (
                "output_path not specified",
                None,
                {
                    base.TEST_OUTDIR_ENV: "/env/path",
                },
                "/env/path",
            ),
        ]
    )
    def test_init_success(
        self,
        unused_name: str,
        output_path: str | None,
        test_env: dict[str, str],
        expected_output_path: str,
    ) -> None:
        """Test case for initialization success"""
        with patch.dict(os.environ, test_env, clear=True):
            d = _FakeDriver(
                honeydew_config={},
                output_path=output_path,
            )
            self.assertEqual(d._output_path, expected_output_path)

    def test_init_invalid_environment_raises_exception(self) -> None:
        """Test case for initialization failure"""
        with patch.dict(os.environ, {}, clear=True):
            with self.assertRaises(KeyError):
                _FakeDriver(honeydew_config={})
