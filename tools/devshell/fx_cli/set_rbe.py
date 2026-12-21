# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""RBE, ccache, and xattr probing helpers for the `fx set` built-in.

Imported lazily from fx_builtins/set_cmd.py only when `fx set` runs.
"""

from __future__ import annotations

import contextlib
import errno
import os
import pathlib
import platform
import subprocess
import sys
import tempfile
from typing import TYPE_CHECKING, Protocol, TextIO

# Guard protobuf imports behind TYPE_CHECKING so importing this module during
# argument parsing or host probing does not trigger the ~250 ms protobuf wheel
# import.
if TYPE_CHECKING:
    from tools.integration.fint.proto import static_pb2

_CCACHE_DIR_ENV_VAR = "CCACHE_DIR"


class _RbeArgs(Protocol):
    @property
    def checkout_dir(self) -> str:
        ...

    @property
    def build_dir(self) -> str:
        ...

    @property
    def rbe_mode(self) -> str:
        ...

    @property
    def enable_cxx_rbe(self) -> bool:
        ...

    @property
    def enable_rust_rbe(self) -> bool:
        ...

    @property
    def enable_link_rbe(self) -> bool:
        ...

    @property
    def enable_bazel_rbe(self) -> bool:
        ...

    @property
    def use_ccache(self) -> bool:
        ...

    @property
    def no_ccache(self) -> bool:
        ...

    @property
    def ccache_dir(self) -> str:
        ...


def rbe_is_supported() -> bool:
    """Return True if RBE is supported on this host (linux-x64 only)."""
    return sys.platform == "linux" and platform.machine().lower() in (
        "x86_64",
        "amd64",
    )


def rbe_host_type(checkout_dir: pathlib.Path) -> str:
    """Detect build host RBE preset from vendor hook, defaulting to 'workstation'."""
    vendor_root = checkout_dir / "vendor"
    try:
        vendor_dirs = sorted(vendor_root.iterdir())
    except OSError:
        return "workstation"
    for vendor_dir in vendor_dirs:
        detector = (
            vendor_dir / "scripts" / "devshell" / "detect-build-host-class"
        )
        if not (detector.is_file() and os.access(detector, os.X_OK)):
            continue
        try:
            proc = subprocess.run(
                (str(detector),),
                cwd=checkout_dir,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                check=True,
            )
        except (OSError, subprocess.CalledProcessError):
            return "workstation"
        return proc.stdout.split("\n", 1)[0]
    return "workstation"


def can_access_rbe(checkout_dir: pathlib.Path) -> bool:
    """Return True if the integration repo has an sso:// or rpc:// remote."""
    integration_dir = checkout_dir / "integration"
    proc = subprocess.run(
        ("git", "remote", "-v"),
        cwd=integration_dir,
        capture_output=True,
        text=True,
        check=True,
    )
    for line in proc.stdout.splitlines():
        fields = line.split()
        if len(fields) >= 2 and fields[1].startswith(("sso://", "rpc://")):
            return True
    return False


def probe_xattr_support(directory: pathlib.Path) -> bool:
    """Return whether extended attributes are supported in directory (Linux).

    Returns False on ENOTSUP/EOPNOTSUPP, True on success, and raises OSError if
    xattr support cannot be determined.
    """
    directory.mkdir(mode=0o755, parents=True, exist_ok=True)
    fd, probe_str = tempfile.mkstemp(prefix=".xattr_probe", dir=directory)
    probe_path = pathlib.Path(probe_str)
    try:
        os.close(fd)
        os.setxattr(probe_path, "user.ping", b"pong")
        return True
    except OSError as exc:
        if exc.errno in (errno.ENOTSUP, errno.EOPNOTSUPP):
            return False
        raise
    finally:
        probe_path.unlink(missing_ok=True)


def apply_rbe_settings(
    static_spec: static_pb2.Static,
    args: _RbeArgs,
    can_use_rbe: bool,
    *,
    stdout: TextIO | None = None,
) -> static_pb2.Static:
    """Apply RBE, ccache, and xattr settings to static_spec."""
    out = sys.stdout if stdout is None else stdout
    checkout_path = pathlib.Path(args.checkout_dir)
    is_supported = rbe_is_supported()

    rbe_mode = args.rbe_mode
    if rbe_mode == "auto":
        rbe_mode = (
            rbe_host_type(checkout_path)
            if (is_supported and can_use_rbe)
            else "off"
        )

    requested_any_rbe = (
        rbe_mode != "off"
        or args.enable_cxx_rbe
        or args.enable_rust_rbe
        or args.enable_link_rbe
        or args.enable_bazel_rbe
    )
    if requested_any_rbe:
        if not is_supported:
            raise ValueError(
                "Sorry, RBE is only supported on linux-x64 at this time."
            )
        if not can_use_rbe:
            print(
                "Note: RBE is not publicly accessible at this time.", file=out
            )

    use_ccache_final = False
    if args.use_ccache:
        use_ccache_final = True
    elif not args.no_ccache and args.ccache_dir:
        if not pathlib.Path(args.ccache_dir).is_dir():
            raise ValueError(
                f"${_CCACHE_DIR_ENV_VAR}={args.ccache_dir} does not exist or is a regular file"
            )
        use_ccache_final = True

    if use_ccache_final:
        static_spec.gn_args.append("use_ccache=true")
    static_spec.gn_args.append(f'rbe_mode="{rbe_mode}"')
    static_spec.cxx_rbe_enable = args.enable_cxx_rbe

    build_dir_abs = checkout_path / args.build_dir
    with contextlib.suppress(OSError):
        if not probe_xattr_support(build_dir_abs):
            static_spec.disable_xattr_for_rbe = True

    return static_spec
