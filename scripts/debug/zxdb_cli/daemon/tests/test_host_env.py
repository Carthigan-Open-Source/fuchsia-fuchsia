# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import importlib
import json
import os
import pathlib
import shutil
import sys
import tempfile
import types
import unittest
from typing import Any
from unittest import mock

from daemon import fc_loader, host_env


class HostEnvAndFcLoaderTests(unittest.TestCase):
    def test_get_build_dir_uses_fx_and_falls_back_to_env(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            fx_dir = root / "out" / "fx"
            env_dir = root / "out" / "env"
            fx_dir.mkdir(parents=True)
            env_dir.mkdir(parents=True)

            with mock.patch.dict(
                os.environ,
                {
                    "FUCHSIA_BUILD_DIR_FROM_FX": str(fx_dir),
                    "FUCHSIA_BUILD_DIR": str(env_dir),
                },
            ):
                self.assertEqual(host_env.get_build_dir(), fx_dir.resolve())

            with mock.patch.dict(
                os.environ,
                {
                    "FUCHSIA_BUILD_DIR_FROM_FX": "   ",
                    "FUCHSIA_BUILD_DIR": str(env_dir),
                },
            ):
                self.assertEqual(host_env.get_build_dir(), env_dir.resolve())

            with mock.patch.dict(
                os.environ,
                {
                    "FUCHSIA_BUILD_DIR_FROM_FX": "",
                    "FUCHSIA_BUILD_DIR": "",
                },
            ):
                self.assertIsNone(host_env.get_build_dir())

    def test_resolve_zxdb_path_precedence_and_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            tool_zxdb = root / "custom" / "zxdb"
            tool_zxdb.parent.mkdir(parents=True)
            tool_zxdb.write_text("#!/bin/sh\n", encoding="utf-8")
            tool_zxdb.chmod(0o755)
            (root / "tool_paths.json").write_text(
                json.dumps(
                    [
                        {
                            "name": "zxdb",
                            "path": "custom/zxdb",
                            "os": host_env.host_os(),
                            "cpu": host_env.host_cpu(),
                        }
                    ]
                ),
                encoding="utf-8",
            )
            with mock.patch.dict(
                os.environ, {"FUCHSIA_BUILD_DIR_FROM_FX": str(root)}
            ):
                self.assertEqual(
                    host_env.resolve_zxdb_path(), tool_zxdb.resolve()
                )

            # Wrong-arch / wrong-OS tool_paths.json entries must be skipped in
            # favor of host_<cpu>/zxdb.
            wrong_arch_root = root / "wrong_arch"
            wrong_zxdb = wrong_arch_root / "wrong" / "zxdb"
            wrong_zxdb.parent.mkdir(parents=True)
            wrong_zxdb.write_text("#!/bin/sh\n", encoding="utf-8")
            wrong_zxdb.chmod(0o755)
            cpu = host_env.host_cpu()
            assert cpu is not None
            host_zxdb = wrong_arch_root / f"host_{cpu}" / "zxdb"
            host_zxdb.parent.mkdir(parents=True)
            host_zxdb.write_text("#!/bin/sh\n", encoding="utf-8")
            host_zxdb.chmod(0o755)
            other_cpu = "arm64" if cpu == "x64" else "x64"
            (wrong_arch_root / "tool_paths.json").write_text(
                json.dumps(
                    [
                        {
                            "name": "zxdb",
                            "path": "wrong/zxdb",
                            "os": host_env.host_os(),
                            "cpu": other_cpu,
                        }
                    ]
                ),
                encoding="utf-8",
            )
            with mock.patch.dict(
                os.environ, {"FUCHSIA_BUILD_DIR_FROM_FX": str(wrong_arch_root)}
            ):
                self.assertEqual(
                    host_env.resolve_zxdb_path(), host_zxdb.resolve()
                )

            missing_root = root / "empty"
            missing_root.mkdir()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "FUCHSIA_BUILD_DIR_FROM_FX": str(missing_root),
                        "FUCHSIA_BUILD_DIR": "",
                    },
                ),
                mock.patch.object(
                    sys,
                    "argv",
                    [str(missing_root / "zxdb-daemon")],
                ),
                mock.patch.object(
                    shutil,
                    "which",
                    autospec=True,
                    return_value=None,
                ),
            ):
                with self.assertRaisesRegex(
                    FileNotFoundError,
                    "fx build //src/developer/debug/zxdb:zxdb",
                ):
                    host_env.resolve_zxdb_path()

    def test_ensure_symbol_index_registered(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            build_dir = root / "out" / "default"
            global_index = (
                root / "home" / ".fuchsia" / "debug" / "symbol-index.json"
            )
            expected_entry = str(build_dir.resolve() / ".symbol-index.json")

            # Creates missing global symbol index.
            host_env.ensure_symbol_index_registered(
                build_dir=build_dir, global_index_path=global_index
            )
            created = json.loads(global_index.read_text(encoding="utf-8"))
            self.assertSequenceEqual(created["includes"], (expected_entry,))

            # Preserves existing keys/entries and avoids duplicates.
            created["custom_key"] = "keep-me"
            created["includes"].insert(0, "/other/.symbol-index.json")
            global_index.write_text(json.dumps(created), encoding="utf-8")
            host_env.ensure_symbol_index_registered(
                build_dir=build_dir, global_index_path=global_index
            )
            updated = json.loads(global_index.read_text(encoding="utf-8"))
            self.assertEqual(updated["custom_key"], "keep-me")
            self.assertSequenceEqual(
                updated["includes"],
                ("/other/.symbol-index.json", expected_entry),
            )

            # Relative build_dir anchors against FUCHSIA_DIR.
            rel_index = root / "home" / ".fuchsia" / "debug" / "rel.json"
            with mock.patch.dict(os.environ, {"FUCHSIA_DIR": str(root)}):
                host_env.ensure_symbol_index_registered(
                    build_dir=pathlib.Path("out/default"),
                    global_index_path=rel_index,
                )
            rel_data = json.loads(rel_index.read_text(encoding="utf-8"))
            self.assertSequenceEqual(
                rel_data["includes"],
                (expected_entry,),
            )

            # Unreadable existing symbol-index.json must not be overwritten.
            preserved_text = global_index.read_text(encoding="utf-8")
            with mock.patch.object(
                pathlib.Path,
                "read_text",
                side_effect=PermissionError("denied"),
            ):
                host_env.ensure_symbol_index_registered(
                    build_dir=root / "out" / "other",
                    global_index_path=global_index,
                )
            self.assertEqual(
                global_index.read_text(encoding="utf-8"), preserved_text
            )

    def test_import_fc_modules_invokes_callback_even_on_partial_failure(
        self,
    ) -> None:
        called: list[bool] = []

        def fake_import(name: str) -> Any:
            if name == "fuchsia_controller_py":
                sys.modules["fuchsia_controller_internal"] = types.ModuleType(
                    "fuchsia_controller_internal"
                )
                sys.modules["fuchsia_controller_py"] = types.ModuleType(
                    "fuchsia_controller_py"
                )
                return sys.modules[name]
            raise ImportError(f"missing {name}")

        with (
            mock.patch.dict(sys.modules, {}, clear=True),
            mock.patch.object(
                importlib, "import_module", side_effect=fake_import
            ),
        ):
            with self.assertRaises(ImportError):
                fc_loader.import_fc_modules(lambda: called.append(True))
        self.assertSequenceEqual(called, (True,))

    def test_ensure_fc_shlib_on_sys_path_from_host_tools(self) -> None:
        cpu = host_env.host_cpu()
        assert cpu is not None
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            host_tools_dir = root / "host-tools"
            host_tools_dir.mkdir()
            shlib_dir = root / f"host_{cpu}"
            shlib_dir.mkdir()
            (shlib_dir / "libfuchsia_controller_internal.so").write_bytes(b"")
            fake_sys_path: list[str] = []
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "FUCHSIA_BUILD_DIR_FROM_FX": "",
                        "FUCHSIA_BUILD_DIR": "",
                    },
                ),
                mock.patch.object(
                    sys,
                    "argv",
                    [str(host_tools_dir / "zxdb-daemon")],
                ),
                mock.patch.object(sys, "path", fake_sys_path),
            ):
                fc_loader._ensure_fc_shlib_on_sys_path()
            self.assertSequenceEqual(fake_sys_path, (str(shlib_dir.resolve()),))


if __name__ == "__main__":
    unittest.main()
