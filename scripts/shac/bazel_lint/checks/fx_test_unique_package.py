# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Checks that each `fx_package()` is wrapped by at most one `fx_test()`.

A device test is named after the URL of its component, which comes from the
`fx_package()` rather than from the `fx_test()` target. So two `fx_test()`
targets that wrap the same package produce two tests with the same name, which
`fx test` and infra can't tell apart.

`fx_test()` fails analysis unless its package is in the same `BUILD.bazel`
file, so checking each file on its own sees every wrapper of a package. This
only compares `package` attributes that are string literals, and doesn't see
`fx_test()` targets created by macros in `.bzl` files, which get their package
from their caller.
"""

import ast
from pathlib import PurePosixPath

from framework import (
    BazelCheck,
    FileContext,
    FileKind,
    normalize_repo_prefix,
    register_check,
)

_REFERENCE_URL = "https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#one-fx-test-per-fx-package"


def _same_package_label(build_file: str, label: str) -> str:
    """Returns `label` in a form that compares equal however it's written.

    `build_file` is the Fuchsia workspace-root-relative path to the BUILD file
    (e.g. `src/foo/BUILD.bazel` or `vendor/acme/foo/BUILD.bazel`).

    Strips `@` and `@@` main repository prefixes, expands `//dir` to
    `//dir:dir`, and shortens labels in the package of `build_file` to
    `:target`. For example, `@//src/foo:bar_package` in `src/foo/BUILD.bazel`
    becomes `:bar_package`.
    """
    label = normalize_repo_prefix(label)
    if not label.startswith(("//", ":", "@")):
        return ":" + label
    if label.startswith("//") and ":" not in label:
        label = f"{label}:{label.rsplit('/', 1)[-1]}"
    package = PurePosixPath(build_file).parent.as_posix()
    prefix = "//:" if package == "." else f"//{package}:"
    if label.startswith(prefix):
        return ":" + label.removeprefix(prefix)
    return label


@register_check
class FxTestUniquePackageCheck(BazelCheck):
    """Disallows several `fx_test()` targets that wrap the same package."""

    name = "bazel_fx_test_unique_package"
    file_kinds = frozenset({FileKind.BUILD})

    def check_module(self, fc: FileContext) -> None:
        wrapper_by_package: dict[str, str] = {}
        for call in fc.calls:
            if call.func_name != "fx_test":
                continue
            package = call.keywords.get("package")
            if not (
                package is not None
                and isinstance(package.value, ast.Constant)
                and isinstance(package.value.value, str)
            ):
                continue
            key = _same_package_label(fc.workspace_path, package.value.value)
            target = f":{call.target_name}" if call.target_name else "fx_test()"
            if key not in wrapper_by_package:
                wrapper_by_package[key] = target
                continue
            fc.report(
                f"`{wrapper_by_package[key]}` already wraps `{key}`. Each "
                "`fx_package()` can only be wrapped by one `fx_test()`: device "
                "tests are named after their component URLs, so both targets "
                "would produce tests with the same name. Give this `fx_test()` "
                "its own `fx_package()`.",
                package,
                level="error",
                url=_REFERENCE_URL,
            )
