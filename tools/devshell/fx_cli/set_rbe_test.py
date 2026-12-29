#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for tools/devshell/fx_cli/set_rbe.py."""

import dataclasses
import errno
import io
import pathlib
import subprocess
import tempfile
import unittest
from unittest import mock

import set_rbe
from tools.integration.fint.proto import static_pb2


def _write_file(path: pathlib.Path, content: str, mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(mode)


@dataclasses.dataclass
class _FakeRbeArgs:
    checkout_dir: str = ""
    build_dir: str = ""
    rbe_mode: str = "off"
    enable_cxx_rbe: bool = False
    enable_rust_rbe: bool = False
    enable_link_rbe: bool = False
    enable_bazel_rbe: bool = False
    use_ccache: bool = False
    no_ccache: bool = False
    ccache_dir: str = ""


class SetRbeTest(unittest.TestCase):
    """Tests for RBE settings, xattr probing, git remote checks, and host class."""

    def test_rbe_is_supported(self) -> None:
        cases = [
            ("linux", "x86_64", True),
            ("linux", "AMD64", True),
            ("linux", "aarch64", False),
            ("darwin", "x86_64", False),
        ]
        for plat, machine, expected in cases:
            with (
                self.subTest(plat=plat, machine=machine),
                mock.patch.object(set_rbe.sys, "platform", plat),
                mock.patch.object(
                    set_rbe.platform,
                    "machine",
                    return_value=machine,
                    autospec=True,
                ),
            ):
                self.assertEqual(set_rbe.rbe_is_supported(), expected)

    def test_xattr_error_does_not_disable_xattr(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            spec = static_pb2.Static()
            args = _FakeRbeArgs(
                checkout_dir=td, build_dir="out/x", rbe_mode="off"
            )

            def fail_probe(_d: pathlib.Path) -> bool:
                raise OSError(errno.EACCES, "denied")

            with (
                mock.patch.object(
                    set_rbe,
                    "probe_xattr_support",
                    side_effect=fail_probe,
                    autospec=True,
                ),
                mock.patch.object(
                    set_rbe,
                    "rbe_is_supported",
                    return_value=True,
                    autospec=True,
                ),
            ):
                set_rbe.apply_rbe_settings(spec, args, can_use_rbe=False)
            self.assertFalse(spec.disable_xattr_for_rbe)

    def test_apply_rbe_settings_modes_host_support_and_notes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            # auto resolves to detected host type when supported + RBE-capable.
            with (
                mock.patch.object(
                    set_rbe,
                    "rbe_is_supported",
                    return_value=True,
                    autospec=True,
                ),
                mock.patch.object(
                    set_rbe,
                    "rbe_host_type",
                    return_value="cloudtop",
                    autospec=True,
                ),
                mock.patch.object(
                    set_rbe,
                    "probe_xattr_support",
                    return_value=False,
                    autospec=True,
                ),
            ):
                out = io.StringIO()
                spec = set_rbe.apply_rbe_settings(
                    static_pb2.Static(),
                    _FakeRbeArgs(
                        checkout_dir=td,
                        build_dir="out/x",
                        rbe_mode="auto",
                        enable_cxx_rbe=True,
                    ),
                    can_use_rbe=True,
                    stdout=out,
                )
            self.assertIn('rbe_mode="cloudtop"', list(spec.gn_args))
            self.assertTrue(spec.cxx_rbe_enable)
            self.assertTrue(spec.disable_xattr_for_rbe)
            self.assertEqual(out.getvalue(), "")

            # auto resolves to "off" when RBE access is unavailable.
            with (
                mock.patch.object(
                    set_rbe,
                    "rbe_is_supported",
                    return_value=True,
                    autospec=True,
                ),
                mock.patch.object(
                    set_rbe,
                    "probe_xattr_support",
                    return_value=True,
                    autospec=True,
                ),
            ):
                spec_no_access = set_rbe.apply_rbe_settings(
                    static_pb2.Static(),
                    _FakeRbeArgs(
                        checkout_dir=td, build_dir="out/x", rbe_mode="auto"
                    ),
                    can_use_rbe=False,
                    stdout=io.StringIO(),
                )
            self.assertIn('rbe_mode="off"', list(spec_no_access.gn_args))
            self.assertFalse(spec_no_access.disable_xattr_for_rbe)

            # Explicitly requesting RBE without access prints non-public note.
            with (
                mock.patch.object(
                    set_rbe,
                    "rbe_is_supported",
                    return_value=True,
                    autospec=True,
                ),
                mock.patch.object(
                    set_rbe,
                    "probe_xattr_support",
                    return_value=True,
                    autospec=True,
                ),
            ):
                out_note = io.StringIO()
                spec_req = set_rbe.apply_rbe_settings(
                    static_pb2.Static(),
                    _FakeRbeArgs(
                        checkout_dir=td,
                        build_dir="out/x",
                        rbe_mode="cloudtop",
                    ),
                    can_use_rbe=False,
                    stdout=out_note,
                )
            self.assertIn('rbe_mode="cloudtop"', list(spec_req.gn_args))
            self.assertIn(
                "Note: RBE is not publicly accessible at this time.",
                out_note.getvalue(),
            )

            # Unsupported host resolves auto to "off" and rejects requested RBE.
            with (
                mock.patch.object(
                    set_rbe,
                    "rbe_is_supported",
                    return_value=False,
                    autospec=True,
                ),
                mock.patch.object(
                    set_rbe,
                    "probe_xattr_support",
                    return_value=True,
                    autospec=True,
                ),
            ):
                spec_unsup_auto = set_rbe.apply_rbe_settings(
                    static_pb2.Static(),
                    _FakeRbeArgs(
                        checkout_dir=td, build_dir="out/x", rbe_mode="auto"
                    ),
                    can_use_rbe=True,
                    stdout=io.StringIO(),
                )
                self.assertIn('rbe_mode="off"', list(spec_unsup_auto.gn_args))

                for bad_args in (
                    _FakeRbeArgs(
                        checkout_dir=td, build_dir="out/x", rbe_mode="cloudtop"
                    ),
                    _FakeRbeArgs(
                        checkout_dir=td,
                        build_dir="out/x",
                        rbe_mode="off",
                        enable_rust_rbe=True,
                    ),
                ):
                    with (
                        self.subTest(bad_args=bad_args),
                        self.assertRaisesRegex(
                            ValueError, "only supported on linux-x64"
                        ),
                    ):
                        set_rbe.apply_rbe_settings(
                            static_pb2.Static(),
                            bad_args,
                            can_use_rbe=True,
                            stdout=io.StringIO(),
                        )

    def test_apply_rbe_settings_ccache(self) -> None:
        with (
            tempfile.TemporaryDirectory() as td,
            mock.patch.object(
                set_rbe, "rbe_is_supported", return_value=True, autospec=True
            ),
            mock.patch.object(
                set_rbe, "probe_xattr_support", return_value=True, autospec=True
            ),
        ):
            root = pathlib.Path(td)
            ccache_dir = root / "ccache"
            ccache_dir.mkdir()
            ccache_file = root / "ccache_file"
            _write_file(ccache_file, "")

            # Existing CCACHE_DIR auto-enables use_ccache=true.
            spec_auto = set_rbe.apply_rbe_settings(
                static_pb2.Static(),
                _FakeRbeArgs(
                    checkout_dir=td,
                    build_dir="out/x",
                    ccache_dir=str(ccache_dir),
                ),
                can_use_rbe=False,
            )
            self.assertIn("use_ccache=true", list(spec_auto.gn_args))

            # Missing path or regular file raises ValueError.
            for bad_path in (str(root / "missing"), str(ccache_file)):
                with (
                    self.subTest(bad_path=bad_path),
                    self.assertRaisesRegex(
                        ValueError, "does not exist or is a regular file"
                    ),
                ):
                    set_rbe.apply_rbe_settings(
                        static_pb2.Static(),
                        _FakeRbeArgs(
                            checkout_dir=td,
                            build_dir="out/x",
                            ccache_dir=bad_path,
                        ),
                        can_use_rbe=False,
                    )

            # --no-ccache overrides CCACHE_DIR (even when missing).
            spec_no = set_rbe.apply_rbe_settings(
                static_pb2.Static(),
                _FakeRbeArgs(
                    checkout_dir=td,
                    build_dir="out/x",
                    no_ccache=True,
                    ccache_dir=str(root / "missing"),
                ),
                can_use_rbe=False,
            )
            self.assertNotIn("use_ccache=true", list(spec_no.gn_args))

            # Explicit --ccache enables use_ccache=true without CCACHE_DIR.
            spec_yes = set_rbe.apply_rbe_settings(
                static_pb2.Static(),
                _FakeRbeArgs(
                    checkout_dir=td,
                    build_dir="out/x",
                    use_ccache=True,
                ),
                can_use_rbe=False,
            )
            self.assertIn("use_ccache=true", list(spec_yes.gn_args))

    def test_probe_xattr_support(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            with mock.patch.object(
                set_rbe.os, "setxattr", autospec=True
            ) as mock_setxattr:
                self.assertTrue(set_rbe.probe_xattr_support(root))
                mock_setxattr.assert_called_once()
                self.assertEqual(
                    mock_setxattr.call_args.args[1:], ("user.ping", b"pong")
                )

            with mock.patch.object(
                set_rbe.os,
                "setxattr",
                side_effect=OSError(errno.ENOTSUP, "no xattr"),
                autospec=True,
            ):
                self.assertFalse(set_rbe.probe_xattr_support(root))

            with mock.patch.object(
                set_rbe.os,
                "setxattr",
                side_effect=OSError(errno.EPERM, "perm"),
                autospec=True,
            ):
                with self.assertRaises(OSError):
                    set_rbe.probe_xattr_support(root)

    def test_can_access_rbe_via_git_remote(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            cases = [
                ("origin\tsso://internal/integration (fetch)\n", True),
                (
                    "origin\thttps://example.com/integration (fetch)\n"
                    "origin\trpc://internal/integration (push)\n",
                    True,
                ),
                ("origin\thttps://example.com/integration (fetch)\n", False),
            ]
            for stdout_text, expected in cases:
                with (
                    self.subTest(expected=expected, stdout=stdout_text),
                    mock.patch.object(
                        set_rbe.subprocess,
                        "run",
                        return_value=subprocess.CompletedProcess(
                            ("git", "remote", "-v"), 0, stdout=stdout_text
                        ),
                        autospec=True,
                    ) as mock_run,
                ):
                    self.assertEqual(set_rbe.can_access_rbe(root), expected)
                    mock_run.assert_called_once_with(
                        ("git", "remote", "-v"),
                        cwd=root / "integration",
                        capture_output=True,
                        text=True,
                        check=True,
                    )

            with (
                mock.patch.object(
                    set_rbe.subprocess,
                    "run",
                    side_effect=subprocess.CalledProcessError(
                        128, ("git", "remote", "-v")
                    ),
                    autospec=True,
                ),
                self.assertRaises(subprocess.CalledProcessError),
            ):
                set_rbe.can_access_rbe(root)

    def test_rbe_host_type(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            self.assertEqual(set_rbe.rbe_host_type(root), "workstation")
            detector = (
                root
                / "vendor"
                / "acme"
                / "scripts"
                / "devshell"
                / "detect-build-host-class"
            )
            _write_file(detector, "#!/bin/sh\necho cloudtop\n", mode=0o755)
            self.assertEqual(set_rbe.rbe_host_type(root), "cloudtop")
            # Non-zero exit falls back to "workstation".
            _write_file(detector, "#!/bin/sh\nexit 1\n", mode=0o755)
            self.assertEqual(set_rbe.rbe_host_type(root), "workstation")


if __name__ == "__main__":
    unittest.main()
