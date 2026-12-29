# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bootstrap `google.protobuf` for non-Bazel vendored-Python fint invocations.

Bazel `host_py_test` targets already provide `@com_google_protobuf//:protobuf_python`
on `sys.path` (without the `.whl` in runfiles), so importing this module is a
no-op under Bazel. Non-Bazel callers (`build/scripts/main_build.py`,
`scripts/fx`, and direct `fuchsia-vendored-python` invocations) run against
the vendored Python interpreter, which does not bundle `google.protobuf`; for
those callers this module locates the prebuilt pure-Python wheel (fetching it
on demand via `jiri` if absent) and prepends it to `sys.path` for `zipimport`.

CLI frontends should import protobuf-backed modules lazily after argument/help
parsing to avoid the wheel import cost on `--help` and invalid invocations.
"""

import importlib
import os
import pathlib
import subprocess
import sys

# Relative path within a Fuchsia checkout to the prebuilt protobuf wheel dir.
PREBUILT_PROTOBUF_WHEEL_DIR = pathlib.Path(
    "prebuilt/third_party/protobuf-py3-wheel"
)


def find_fuchsia_root(start_dir: pathlib.Path) -> pathlib.Path:
    """Locate the Fuchsia root directory starting from a module directory.

    The parent walk is necessary because in hermetic test sandboxes (like
    fx_build_test), the directory structure can be flattened relative to the
    normal //tools/integration/fint layout.
    """
    if start_dir.parts[-3:] == ("tools", "integration", "fint"):
        return start_dir.parent.parent.parent
    candidate = start_dir
    for _ in range(5):
        if (
            (candidate / PREBUILT_PROTOBUF_WHEEL_DIR).is_dir()
            or (candidate / ".jiri_manifest").is_file()
            or (candidate / ".fx-root").is_file()
        ):
            return candidate
        candidate = candidate.parent
    raise FileNotFoundError(
        f"Could not find valid Fuchsia root containing {PREBUILT_PROTOBUF_WHEEL_DIR}"
    )


def _find_protobuf_wheel(wheel_dir: pathlib.Path) -> pathlib.Path | None:
    """Return the unique protobuf wheel archive under wheel_dir, or None."""
    wheels = sorted(wheel_dir.glob("protobuf-*.whl"))
    if len(wheels) == 1:
        return wheels[0]
    if len(wheels) > 1:
        raise RuntimeError(
            f"Expected a single protobuf-*.whl in {wheel_dir}, found: {wheels}"
        )
    return None


def _ensure_protobuf_wheel(root: pathlib.Path) -> pathlib.Path:
    """Locate the prebuilt protobuf wheel, fetching it via jiri if absent."""
    wheel_dir = root / PREBUILT_PROTOBUF_WHEEL_DIR
    protobuf_wheel = _find_protobuf_wheel(wheel_dir)
    if protobuf_wheel is None:
        jiri_bin = root / ".jiri_root" / "bin" / "jiri"
        if jiri_bin.is_file() and os.access(jiri_bin, os.X_OK):
            subprocess.run(
                [
                    str(jiri_bin),
                    "fetch-package",
                    str(PREBUILT_PROTOBUF_WHEEL_DIR),
                ],
                cwd=root,
                stdout=sys.stderr,
                check=True,
            )
            protobuf_wheel = _find_protobuf_wheel(wheel_dir)
    if protobuf_wheel is None:
        raise FileNotFoundError(
            f"Could not find protobuf-*.whl under {wheel_dir}"
        )
    return protobuf_wheel


def _ensure_protobuf_importable(root: pathlib.Path | None = None) -> None:
    """Ensure google.protobuf is importable, zipimporting the wheel if needed."""
    try:
        importlib.import_module("google.protobuf")
        return
    except ImportError:
        pass
    if root is None:
        root = find_fuchsia_root(pathlib.Path(__file__).resolve().parent)
    protobuf_wheel = _ensure_protobuf_wheel(root)
    wheel_str = str(protobuf_wheel)
    if wheel_str not in sys.path:
        sys.path.insert(0, wheel_str)


_ensure_protobuf_importable()
