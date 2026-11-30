# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import signal
import unittest


class DaemonTestCase(unittest.IsolatedAsyncioTestCase):
    """Base test case for daemon unit tests."""

    def run(
        self, result: unittest.TestResult | None = None
    ) -> unittest.TestResult | None:
        previous_handler = signal.getsignal(signal.SIGUSR1)
        try:
            return super().run(result)
        finally:
            signal.signal(signal.SIGUSR1, previous_handler)
