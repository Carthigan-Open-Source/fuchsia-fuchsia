# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Mobly test for Component affordance."""

import fuchsia_base_test
from honeydew.affordances.component import types as component_types
from mobly import asserts, test_runner


class ComponentAffordanceTests(fuchsia_base_test.FuchsiaBaseTest):
    """Component affordance tests."""

    async def test_find_capability_monikers(self) -> None:
        """Verifies Component.find_capability_monikers finds core/build-info."""
        monikers = self.dut.component.find_capability_monikers(
            "fuchsia.buildinfo.Provider"
        )
        asserts.assert_in("core/build-info", monikers)

    async def test_read_file(self) -> None:
        """Verifies Component.read_file reads /config/build-info/board."""
        board = self.dut.component.read_file(
            "core/build-info",
            "/config/build-info/board",
            dirtype=component_types.NamespaceDir.IN,
        )
        asserts.assert_equal(board.strip(), self.dut.board)


if __name__ == "__main__":
    test_runner.main()
