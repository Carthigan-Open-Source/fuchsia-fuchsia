# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for honeydew.affordances.component.component."""

import json
import unittest
from pathlib import Path
from unittest import mock

from honeydew.affordances.component import component
from honeydew.affordances.component import errors as component_errors
from honeydew.affordances.component import types as component_types
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx as ffx_transport
from honeydew.transports.ffx import types as ffx_types
from parameterized import parameterized

_DEVICE_NAME: str = "fuchsia-emulator"
_CHARGER_SERVICE: str = "fuchsia.hardware.power.charger.Service"


class ComponentTests(unittest.TestCase):
    """Unit tests for the Component affordance."""

    def setUp(self) -> None:
        super().setUp()
        self.ffx_obj = mock.MagicMock(spec=ffx_transport.FFX)
        self.component_obj = component.Component(
            device_name=_DEVICE_NAME,
            ffx=self.ffx_obj,
        )

    def test_find_capability_monikers(self) -> None:
        """Verifies find_capability_monikers extracts declaring and self-exposing monikers."""
        self.ffx_obj.run.return_value = json.dumps(
            [
                "non-dict-entry",
                {
                    "capability": "other.Service",
                    "type": "declare_by",
                    "moniker": "core/other",
                },
                {
                    "capability": _CHARGER_SERVICE,
                    "type": "offer_by",
                    "source": "parent",
                    "target": "#child",
                    "moniker": "bootstrap",
                },
                {
                    "capability": _CHARGER_SERVICE,
                    "type": "use_by",
                    "source": "parent",
                    "moniker": "core/consumer",
                },
                {
                    "capability": _CHARGER_SERVICE,
                    "type": "expose_by",
                    "source": "#child",
                    "target": "parent",
                    "moniker": "bootstrap/boot-drivers",
                },
                {
                    "capability": _CHARGER_SERVICE,
                    "type": "declare_by",
                    "moniker": "",
                },
                {
                    "capability": _CHARGER_SERVICE,
                    "type": "declare_by",
                    "moniker": "   ",
                },
                {
                    "capability": _CHARGER_SERVICE,
                    "type": "declare_by",
                    "moniker": 123,
                },
                {
                    "capability": _CHARGER_SERVICE,
                    "type": "declare_by",
                    "moniker": "bootstrap/boot-drivers:devfs_driver",
                },
                {
                    "capability": _CHARGER_SERVICE,
                    "type": "expose_by",
                    "source": "self",
                    "target": "parent",
                    "moniker": "bootstrap/boot-drivers:charger",
                },
                {
                    "capability": _CHARGER_SERVICE,
                    "type": "declare_by",
                    "moniker": "bootstrap/boot-drivers:charger",
                },
                {
                    "capability": _CHARGER_SERVICE,
                    "type": "declare_by",
                    "moniker": "core/alt_charger",
                },
            ]
        )

        monikers = self.component_obj.find_capability_monikers(_CHARGER_SERVICE)

        self.assertIsInstance(monikers, tuple)
        self.assertEqual(
            monikers,
            (
                "bootstrap/boot-drivers:devfs_driver",
                "bootstrap/boot-drivers:charger",
                "core/alt_charger",
            ),
        )
        self.ffx_obj.run.assert_called_once_with(
            cmd=["component", "capability", _CHARGER_SERVICE],
            machine=ffx_types.MachineFormat.JSON,
        )

    @parameterized.expand(
        [
            ("empty_string", ""),
            ("whitespace", "  \n"),
            ("invalid_json", "{not-json"),
            ("non_list_json", '{"capability": "x"}'),
        ]
    )
    def test_find_capability_monikers_handles_empty_or_malformed_json(
        self, _: str, raw_output: str
    ) -> None:
        """Verifies find_capability_monikers logs debug and returns `()` on blank or invalid JSON."""
        self.ffx_obj.run.return_value = raw_output

        with self.assertLogs(component.__name__, level="DEBUG") as logs:
            monikers = self.component_obj.find_capability_monikers(
                _CHARGER_SERVICE
            )

        self.assertEqual(monikers, ())
        self.assertTrue(logs.output)

    def test_find_capability_monikers_raises_component_error_on_ffx_error(
        self,
    ) -> None:
        """Verifies find_capability_monikers wraps FfxCommandError in ComponentError."""
        self.ffx_obj.run.side_effect = ffx_errors.FfxCommandError("boom")

        with self.assertRaises(component_errors.ComponentError):
            self.component_obj.find_capability_monikers(_CHARGER_SERVICE)

    def test_read_file_default_dirtype(self) -> None:
        """Verifies read_file copies from `in` namespace by default and decodes UTF-8."""

        def fake_copy(
            cmd: list[str],
            *,
            machine: ffx_types.MachineFormat,
        ) -> str:
            self.assertEqual(machine, ffx_types.MachineFormat.RAW)
            self.assertEqual(
                cmd[:3], ["component", "copy", "core/bm::in::/a/b"]
            )
            Path(cmd[3]).write_text("config-body", encoding="utf-8")
            return ""

        self.ffx_obj.run.side_effect = fake_copy

        self.assertEqual(
            self.component_obj.read_file("core/bm", "/a/b"),
            "config-body",
        )

    def test_read_file_custom_dirtype(self) -> None:
        """Verifies read_file forwards custom NamespaceDir to ffx component copy."""

        def fake_copy(
            cmd: list[str],
            *,
            machine: ffx_types.MachineFormat,
        ) -> str:
            self.assertEqual(machine, ffx_types.MachineFormat.RAW)
            self.assertEqual(
                cmd[:3], ["component", "copy", "core/bm::out::/cfg.json"]
            )
            Path(cmd[3]).write_text("{}", encoding="utf-8")
            return ""

        self.ffx_obj.run.side_effect = fake_copy

        self.assertEqual(
            self.component_obj.read_file(
                "core/bm",
                "/cfg.json",
                dirtype=component_types.NamespaceDir.OUT,
            ),
            "{}",
        )

    @parameterized.expand(
        [
            ("empty", ""),
            ("whitespace", "   "),
        ]
    )
    def test_read_file_empty_moniker_raises(self, _: str, moniker: str) -> None:
        """Verifies read_file rejects an empty or whitespace-only moniker."""
        with self.assertRaises(component_errors.ComponentError):
            self.component_obj.read_file(moniker, "/a/b")
        self.ffx_obj.run.assert_not_called()

    def test_read_file_missing_dest_raises_component_error(self) -> None:
        """Verifies read_file raises ComponentError when ffx copy does not create a file."""
        self.ffx_obj.run.return_value = ""

        with self.assertRaises(component_errors.ComponentError):
            self.component_obj.read_file("core/bm", "/a/b")

    def test_read_file_directory_dest_raises_component_error(self) -> None:
        """Verifies read_file raises ComponentError when copied destination is a directory."""

        def make_dir(
            cmd: list[str],
            *,
            machine: ffx_types.MachineFormat,
        ) -> str:
            del machine
            Path(cmd[3]).mkdir()
            return ""

        self.ffx_obj.run.side_effect = make_dir

        with self.assertRaises(component_errors.ComponentError):
            self.component_obj.read_file("core/bm", "/a")

    def test_read_file_ffx_error_raises_component_error(self) -> None:
        """Verifies read_file wraps FfxCommandError in ComponentError."""
        self.ffx_obj.run.side_effect = ffx_errors.FfxCommandError("copy failed")

        with self.assertRaises(component_errors.ComponentError):
            self.component_obj.read_file("core/bm", "/a/b")

    def test_read_file_invalid_utf8_raises_component_error(self) -> None:
        """Verifies read_file wraps UnicodeDecodeError in ComponentError."""

        def write_bad_bytes(
            cmd: list[str],
            *,
            machine: ffx_types.MachineFormat,
        ) -> str:
            del machine
            Path(cmd[3]).write_bytes(b"\xff\xfe\xfd")
            return ""

        self.ffx_obj.run.side_effect = write_bad_bytes

        with self.assertRaises(component_errors.ComponentError):
            self.component_obj.read_file("core/bm", "/bin")


if __name__ == "__main__":
    unittest.main()
