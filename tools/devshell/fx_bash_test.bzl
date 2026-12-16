# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared Bazel runtime bundle and macro for `fx` Bash integration tests."""

load("@bazel_skylib//rules:write_file.bzl", "write_file")
load("@fuchsia_build_config//:defs.bzl", "build_config")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load("//build/bazel/rules/host_tests:host_test_data.bzl", "host_test_data_map")

visibility([
    "//tools/devshell/...",
    "//vendor/...",
])

# Bash devshell tests rely on GNU/Linux bash 4+ features and run only on Linux hosts.
_LINUX_HOST_CONSTRAINTS = [
    "@platforms//os:linux",
    "//build/bazel/platforms:linux_flavor_host",
]

def _fx_bash_test_runtime_impl(ctx):
    # host_test() merges DefaultInfo.default_runfiles (not data_runfiles) from
    # its `data` dependencies. Merge direct files and transitive
    # default_runfiles (such as py_library deps of //build/scripts:lock_utils)
    # into DefaultInfo.runfiles so downstream host_test() targets receive them.
    runfiles = ctx.runfiles(
        files = ctx.files.data,
    ).merge_all([
        dep[DefaultInfo].default_runfiles
        for dep in ctx.attr.data
    ])
    return [DefaultInfo(
        files = depset(ctx.files.data),
        runfiles = runfiles,
    )]

fx_bash_test_runtime = rule(
    implementation = _fx_bash_test_runtime_impl,
    doc = """Bundles files and transitive `default_runfiles` for `fx` Bash `host_test()` targets.""",
    attrs = {
        "data": attr.label_list(
            doc = "Files and targets (including `py_library` targets) whose " +
                  "direct files and transitive `default_runfiles` should be " +
                  "staged into the test runfiles tree.",
            allow_files = True,
            mandatory = True,
        ),
    },
)

def _default_runfiles_manifest_impl(ctx):
    # Mirror host_test_impl.bzl: collect direct files and default_runfiles
    # (intentionally excluding data_runfiles) so regressions in runfiles
    # propagation are caught by parity tests.
    runfiles = ctx.runfiles(
        files = ctx.files.deps,
    ).merge_all([
        dep[DefaultInfo].default_runfiles
        for dep in ctx.attr.deps
    ])
    paths = sorted([
        f.short_path
        for f in runfiles.files.to_list()
        if not f.short_path.startswith("../")
    ])
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(
        output = out,
        content = "\n".join(paths) + "\n",
    )
    return [DefaultInfo(files = depset([out]))]

default_runfiles_manifest = rule(
    implementation = _default_runfiles_manifest_impl,
    doc = """Writes sorted main-repo `short_path` entries from `deps` files and `default_runfiles`.""",
    attrs = {
        "deps": attr.label_list(
            doc = "Targets whose direct files and `default_runfiles` are recorded.",
            allow_files = True,
            mandatory = True,
        ),
    },
)

def _fx_bash_test_impl(name, visibility, srcs, data, timeout):
    if not srcs:
        fail("`srcs` must not be empty.")

    script_paths = []
    for src in srcs:
        if src.repo_name:
            fail("`srcs` entries must be in the main repository, got: %s" % src)
        rel_path = src.package + "/" + src.name if src.package else src.name
        script_paths.append(rel_path)

    driver_name = name + "_driver"
    driver_out = driver_name + ".sh"
    relocated_data_name = name + "_relocated_data"

    # Only files staged at a path different from their workspace short_path
    # need host_test_data_map; all other files and py_library transitive
    # runfiles are staged automatically by host_test under
    # ${RUNFILES_DIR}/_main/<short_path>.
    host_test_data_map(
        name = relocated_data_name,
        testonly = True,
        files_map = {
            "%s.runfiles/_main/prebuilt/third_party/jq/%s/bin/jq" % (
                driver_out,
                build_config.host_tag,
            ): "//build/prebuilt/third_party/jq",
        },
        target_compatible_with = _LINUX_HOST_CONSTRAINTS,
        visibility = ["//visibility:private"],
    )

    write_file(
        name = driver_name,
        testonly = True,
        out = driver_out,
        content = [
            "#!/bin/bash",
            "set -eu",
            # Bazel's test sandbox unsets USER; provide a hermetic default and
            # give each script an isolated HOME so concurrent runs never share
            # state.
            'if [[ -n "${TEST_TMPDIR:-}" ]]; then',
            '  _work_dir="$(mktemp -d "${TEST_TMPDIR}/fx_bash_tests.XXXXXX")"',
            "else",
            '  _work_dir="$(mktemp -d)"',
            '  trap \'rm -rf "${_work_dir}"\' EXIT',
            "fi",
            'export USER="${USER:-$(id -un 2>/dev/null || echo testuser)}"',
            'cd "${RUNFILES_DIR}/_main"',
            "_SCRIPTS=(",
        ] + [
            '  "' + s + '"'
            for s in script_paths
        ] + [
            ")",
            '_jobs="$(nproc 2>/dev/null || echo 4)"',
            "if (( _jobs > 8 )); then _jobs=8; fi",
            "if (( _jobs < 1 )); then _jobs=1; fi",
            # Use xargs -P rather than shell `&` because POSIX non-interactive
            # shells set SIGINT/SIGQUIT to SIG_IGN for `&` children, which
            # prevents subshells (such as vars_test) from installing
            # `trap ... INT` handlers.
            "_failed=0",
            'for _i in "${!_SCRIPTS[@]}"; do',
            '  mkdir -p "${_work_dir}/home_${_i}"',
            '  printf \'%s\\0%s\\0\' "${_i}" "${_SCRIPTS[$_i]}"',
            'done | xargs -0 -n 2 -P "${_jobs}" bash -c \'',
            '  _work_dir="$1"',
            '  _i="$2"',
            '  _s="$3"',
            "  set +e",
            # script_runner.sh resolves its argument relative to its own
            # directory (tools/devshell/tests/lib).
            '  HOME="${_work_dir}/home_${_i}" tools/devshell/tests/lib/script_runner.sh "../../../../${_s}" \\',
            '    >"${_work_dir}/log_${_i}" 2>&1',
            '  echo "$?" >"${_work_dir}/rc_${_i}"',
            '\' _ "${_work_dir}" || _failed=1',
            'for _i in "${!_SCRIPTS[@]}"; do',
            '  if [[ -f "${_work_dir}/log_${_i}" ]]; then',
            '    cat "${_work_dir}/log_${_i}"',
            "  fi",
            '  _rc="$(cat "${_work_dir}/rc_${_i}" 2>/dev/null || echo 1)"',
            '  if [[ "${_rc}" != "0" ]]; then',
            '    echo "FAILED: ${_SCRIPTS[$_i]} (exit ${_rc})" >&2',
            "    _failed=1",
            "  fi",
            "done",
            'exit "${_failed}"',
            "",
        ],
        is_executable = True,
        target_compatible_with = _LINUX_HOST_CONSTRAINTS,
        visibility = ["//visibility:private"],
    )

    host_test(
        name = name,
        timeout = timeout,
        binary = ":" + driver_name,
        data = srcs + data + [
            ":" + relocated_data_name,
            "//tools/devshell:fx_bash_test_runtime",
        ],
        target_compatible_with = _LINUX_HOST_CONSTRAINTS,
        visibility = visibility,
    )

fx_bash_test = macro(
    implementation = _fx_bash_test_impl,
    doc = """Defines a Linux `host_test()` running `fx` Bash test scripts in parallel.

    Automatically stages `//tools/devshell:fx_bash_test_runtime` (the `fx`
    wrapper scripts, `fx_cli` runtime files and transitive Python helpers,
    devshell shell libraries, `jq.fx`, and `bash_test_framework.sh` helpers)
    plus the `jq` prebuilt under `${RUNFILES_DIR}/_main`, so callers in
    `//tools/devshell` and `//vendor/...` do not hardcode individual `fx_cli`
    or framework file paths.
    """,
    attrs = {
        "srcs": attr.label_list(
            doc = "Bash `*_test` scripts in the main repository to execute via `script_runner.sh`.",
            allow_files = True,
            mandatory = True,
            configurable = False,
        ),
        "data": attr.label_list(
            doc = "Additional files or targets staged under `${RUNFILES_DIR}/_main`.",
            allow_files = True,
            default = [],
        ),
        "timeout": attr.string(
            doc = "Bazel test timeout (`short`, `moderate`, `long`, or `eternal`).",
            default = "long",
            configurable = False,
        ),
    },
)
