# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""cipd_prebuilt_file() and cipd_prebuilt_directory() rule definitions for on-demand prebuilts."""

load("@fuchsia_build_config//:defs.bzl", "build_config")
load("@fuchsia_rules_common//:local_actions.bzl", "LOCAL_ONLY_ACTION_KWARGS")

# Run unsandboxed alongside local-only requirements so `jiri fetch-package`
# can read `$FUCHSIA_DIR/.jiri_root` and `fetch_cipd_prebuilt.py` can hardlink
# fetched files from the temp staging dir (or resolved symlink targets under
# the allowed checkout/CIPD cache roots) into `bazel-out/` instead of hitting
# EXDEV across linux-sandbox mount points, and allow network access when
# `jiri fetch-package` fetches uncached CIPD packages.
_FETCH_EXECUTION_REQUIREMENTS = LOCAL_ONLY_ACTION_KWARGS["execution_requirements"] | {
    "no-sandbox": "1",
    "requires-network": "1",
}

CipdPrebuiltInfo = provider(
    doc = (
        "Marks a target materialized from a CIPD prebuilt under FUCHSIA_DIR " +
        "(so fx_host_tool does not mark it .always_build) and records its " +
        "checkout-relative path."
    ),
    fields = {
        "source_rel_path": "Source-tree relative path under FUCHSIA_DIR for CIPD prebuilts.",
    },
)

def _cipd_prebuilt_file_impl(ctx):
    source_rel_path = ctx.attr.path.removeprefix("//").strip("/")
    rel_out = ctx.attr.out if ctx.attr.out else source_rel_path
    out = ctx.actions.declare_file(rel_out)

    ctx.actions.run(
        executable = ctx.file._python_bin,
        arguments = [
            "-S",
            ctx.file._fetch_script.path,
            "--jiri-bin=%s" % ctx.file._jiri_bin.path,
            "--path=%s" % ctx.attr.path,
            "--output-file=%s" % out.path,
        ],
        inputs = [
            ctx.file._fetch_script,
            ctx.file._jiri_snapshot,
        ] + ctx.files._python_modules,
        tools = [ctx.file._jiri_bin],
        outputs = [out],
        mnemonic = "CipdPrebuiltFetch",
        progress_message = "Fetching CIPD prebuilt %s" % ctx.attr.path,
        use_default_shell_env = True,
        execution_requirements = _FETCH_EXECUTION_REQUIREMENTS,
    )

    return [
        DefaultInfo(
            files = depset([out]),
            runfiles = ctx.runfiles(files = [out]),
        ),
        CipdPrebuiltInfo(source_rel_path = source_rel_path),
    ]

def _cipd_prebuilt_directory_impl(ctx):
    source_rel_path = ctx.attr.path.removeprefix("//").strip("/")
    out = ctx.actions.declare_directory(source_rel_path)

    ctx.actions.run(
        executable = ctx.file._python_bin,
        arguments = [
            "-S",
            ctx.file._fetch_script.path,
            "--jiri-bin=%s" % ctx.file._jiri_bin.path,
            "--path=%s" % ctx.attr.path,
            "--output-dir=%s" % out.path,
        ],
        inputs = [
            ctx.file._fetch_script,
            ctx.file._jiri_snapshot,
        ] + ctx.files._python_modules,
        tools = [ctx.file._jiri_bin],
        outputs = [out],
        mnemonic = "CipdPrebuiltFetch",
        progress_message = "Fetching CIPD prebuilt %s" % ctx.attr.path,
        use_default_shell_env = True,
        execution_requirements = _FETCH_EXECUTION_REQUIREMENTS,
    )

    return [
        DefaultInfo(
            files = depset([out]),
            runfiles = ctx.runfiles(files = [out]),
        ),
        CipdPrebuiltInfo(source_rel_path = source_rel_path),
    ]

cipd_prebuilt_file = rule(
    implementation = _cipd_prebuilt_file_impl,
    doc = "Fetches an on-demand prebuilt file via `jiri fetch-package` and materializes it in bazel-out/.",
    attrs = {
        "out": attr.string(
            default = "",
            doc = "Optional package-relative output file path when multiple targets in one package share a CIPD directory prefix.",
        ),
        "path": attr.string(
            mandatory = True,
            doc = "File path under prebuilt/ to fetch (e.g. 'prebuilt/third_party/...' or '//prebuilt/third_party/...').",
        ),
        # Do not set `cfg = "exec"` on internal tool attributes (like `_jiri_bin`
        # or `_python_bin`): `cipd_prebuilt_file` targets can be passed to
        # `license(license_text = ...)`, which is analyzed in Bazel's no-config
        # configuration where no Starlark exec transition exists.
        "_jiri_bin": attr.label(
            doc = "The Jiri binary used to invoke `jiri fetch-package`.",
            default = "//:prebuilt/tools/jiri/jiri",
            allow_single_file = True,
        ),
        "_jiri_snapshot": attr.label(
            doc = "The Jiri snapshot file used to invalidate cached actions when package versions change.",
            default = "//build/info:jiri_snapshot",
            allow_single_file = True,
        ),
        "_fetch_script": attr.label(
            doc = "Internal script used to fetch and materialize the CIPD prebuilt.",
            default = "//build/bazel/scripts:fetch_cipd_prebuilt.py",
            allow_single_file = True,
        ),
        # Listed alongside `_fetch_script` because `py_binary`/`py_library`
        # targets cannot be analyzed under Bazel's no-config `license()` mode.
        "_python_modules": attr.label_list(
            doc = "Additional Python source modules imported by the fetch script.",
            default = ["//build/scripts:luci.py"],
            allow_files = True,
        ),
        "_python_bin": attr.label(
            doc = "The vendored Python interpreter used to run the fetch script.",
            default = "//:prebuilt/third_party/python3/%s/bin/python3" % build_config.host_tag,
            allow_single_file = True,
        ),
    },
)

cipd_prebuilt_directory = rule(
    implementation = _cipd_prebuilt_directory_impl,
    doc = "Fetches an on-demand prebuilt directory via `jiri fetch-package` and materializes it as a TreeArtifact in bazel-out/.",
    attrs = {
        "path": attr.string(
            mandatory = True,
            doc = "Directory path under prebuilt/ to fetch (e.g. 'prebuilt/third_party/...' or '//prebuilt/third_party/...').",
        ),
        # Do not set `cfg = "exec"` on internal tool attributes (like `_jiri_bin`
        # or `_python_bin`): `cipd_prebuilt_file` targets can be passed to
        # `license(license_text = ...)`, which is analyzed in Bazel's no-config
        # configuration where no Starlark exec transition exists.
        "_jiri_bin": attr.label(
            doc = "The Jiri binary used to invoke `jiri fetch-package`.",
            default = "//:prebuilt/tools/jiri/jiri",
            allow_single_file = True,
        ),
        "_jiri_snapshot": attr.label(
            doc = "The Jiri snapshot file used to invalidate cached actions when package versions change.",
            default = "//build/info:jiri_snapshot",
            allow_single_file = True,
        ),
        "_fetch_script": attr.label(
            doc = "Internal script used to fetch and materialize the CIPD prebuilt.",
            default = "//build/bazel/scripts:fetch_cipd_prebuilt.py",
            allow_single_file = True,
        ),
        # Listed alongside `_fetch_script` because `py_binary`/`py_library`
        # targets cannot be analyzed under Bazel's no-config `license()` mode.
        "_python_modules": attr.label_list(
            doc = "Additional Python source modules imported by the fetch script.",
            default = ["//build/scripts:luci.py"],
            allow_files = True,
        ),
        "_python_bin": attr.label(
            doc = "The vendored Python interpreter used to run the fetch script.",
            default = "//:prebuilt/third_party/python3/%s/bin/python3" % build_config.host_tag,
            allow_single_file = True,
        ),
    },
)
