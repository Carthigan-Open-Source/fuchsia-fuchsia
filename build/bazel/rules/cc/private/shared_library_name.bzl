# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Helper for computing shared library output names and DT_SONAME values."""

# TODO(https://fxbug.dev/590592070): Change to `visibility("private")` after
# moving the `fx_cc_binary()` implementation into `private/`.
visibility(["//build/bazel/rules/cc"])

def get_shared_library_name_and_soname(*, target_name, shared_lib_name):
    """Compute the output shared library path and DT_SONAME for a target.

    When `shared_lib_name` is `None` (or empty), this matches the output
    filename produced by `@rules_cc` for `cc_binary(linkshared = True)` (and
    applies the same naming to `fx_cc_shared_library_only()` by setting
    `shared_lib_name`):
    - If the target basename ends with ".so" or contains ".so." (e.g.
      "libfoo.so", "foo.so", or "libfoo.so.1"), the output filename is
      `target_name` as-is.
    - Otherwise (e.g. "foo"), the toolchain's DYNAMIC_LIBRARY pattern
      ("lib<basename>.so") is used, producing "libfoo.so".

    Args:
        target_name: The target name (may include a relative subdirectory
          prefix).
        shared_lib_name: Explicit shared library output path, or `None` when
          there is no override.

    Returns:
        A tuple of `(shared_lib_name, soname)`.
    """
    if not shared_lib_name:
        base_name = target_name.split("/")[-1]
        prefix = target_name[:-len(base_name)]
        is_so_name = base_name.endswith(".so") or ".so." in base_name
        file_name = base_name if is_so_name else "lib{}.so".format(base_name)
        shared_lib_name = prefix + file_name
    soname = shared_lib_name.split("/")[-1]
    return shared_lib_name, soname
