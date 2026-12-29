# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines Rust-related shac checks."""

load(
    "./common.star",
    "FORMATTER_MSG",
    "cipd_platform_name",
    "compiled_tool_path",
    "get_build_dir",
    "get_fuchsia_dir",
    "os_exec",
)

def _clippy(ctx):
    """Parses Clippy linter results produced by the build."""
    files = list(ctx.scm.affected_files(glob = "*.rs"))
    if not files:
        return
    exe = compiled_tool_path(ctx, "clippy-reporter")
    res = os_exec(ctx, [
        exe,
        "-checkout-dir",
        get_fuchsia_dir(ctx),
        "-build-dir",
        get_build_dir(ctx),
        "-files-json",
        ctx.io.tempfile(json.encode(files)),
    ]).wait()

    for finding in json.decode(res.stdout):
        end_col = finding["end_col"]
        if finding["line"] == finding["end_line"] and end_col and finding["col"] > end_col:
            # TODO(olivernewman): Remove this debug statement and handling once
            # col > end_col instances are fixed.
            print(
                "WARNING: Clippy finding has col > end_col: %s",
                finding,
            )  # allow-print
            end_col = None
        raw_edits = finding.get("edits")
        edits = [
            shac.edit(
                edit["replacement"],
                line = edit["line"],
                col = edit["col"],
                end_line = edit["end_line"],
                end_col = edit["end_col"],
            )
            for edit in raw_edits
        ] if raw_edits else None
        replacements = None if edits else (finding.get("replacements") or None)
        ctx.emit.finding(
            message = finding["message"],
            level = "warning",
            filepath = finding["path"],
            line = finding["line"],
            end_line = finding["end_line"],
            col = finding["col"],
            end_col = end_col,
            replacements = replacements,
            edits = edits,
        )

def _rustfmt(ctx):
    """Runs rustfmt on a Rust code base.

    Args:
      ctx: A ctx instance.
    """
    rust_files = ctx.scm.affected_files(glob = [
        "*.rs",
        "!/third_party/**",
        # fidlgen_banjo Rust templates have an ".rs" extension but are not
        # valid Rust.
        "!/src/devices/tools/fidlgen_banjo/src/backends/templates/rust",
    ])
    if not rust_files:
        return

    base_cmd = [
        "%s/prebuilt/third_party/rust/%s/bin/rustfmt" % (
            get_fuchsia_dir(ctx),
            cipd_platform_name(ctx),
        ),
        "--config-path",
        "rustfmt.toml",
        "--unstable-features",
        "--skip-children",
    ]

    res = os_exec(ctx, base_cmd + ["--check", "--files-with-diff"] + list(rust_files), ok_retcodes = [0, 1]).wait()
    unformatted = res.stdout.splitlines()
    if res.retcode and not unformatted:
        fail("rustfmt failed:\n%s" % res.stderr)

    procs = []
    for f in unformatted:
        filepath = f[len(ctx.scm.root) + 1:]
        procs.append((
            filepath,
            os_exec(ctx, base_cmd + ["--emit", "stdout", filepath]),
        ))

    for filepath, proc in procs:
        output = proc.wait().stdout

        # First two lines are file name and a blank line.
        formatted = "\n".join(output.split("\n")[2:])
        ctx.emit.finding(
            # Switch to "error" if it's decided that rustfmt should be enforced
            # in presubmit.
            level = "warning",
            message = FORMATTER_MSG,
            filepath = filepath,
            replacements = [formatted],
        )

_RUSTC_THIRD_PARTY_GLOB = [
    "/build/bazel/update-rustc-third-party/**",
    "/scripts/shac/rust.star",
    "/src/connectivity/bluetooth/sunstone/**/BUILD.bazel",
    "/src/lib/fuchsia-cprng/BUILD.bazel",
    "/third_party/rust_crates/**",
]

def _verify_rustc_third_party(ctx):
    """Checks that //third_party/rust_crates generated files are in sync."""
    if not ctx.scm.affected_files(
        glob = _RUSTC_THIRD_PARTY_GLOB,
        include_deleted = True,
    ):
        return

    fuchsia_dir = get_fuchsia_dir(ctx)
    platform = cipd_platform_name(ctx)
    res = os_exec(
        ctx,
        [
            "%s/prebuilt/third_party/python3/%s/bin/python3" % (
                fuchsia_dir,
                platform,
            ),
            "%s/build/bazel/update-rustc-third-party/verify_rustc_third_party.py" % fuchsia_dir,
            "--json",
            "--fuchsia-dir",
            fuchsia_dir,
            "--cargo",
            "%s/prebuilt/third_party/rust/%s/bin/cargo" % (
                fuchsia_dir,
                platform,
            ),
            "--rustc",
            "%s/prebuilt/third_party/rust/%s/bin/rustc" % (
                fuchsia_dir,
                platform,
            ),
            "--buildifier",
            "%s/prebuilt/third_party/buildifier/%s/buildifier" % (
                fuchsia_dir,
                platform,
            ),
        ],
        ok_retcodes = [0, 1],
    ).wait()

    if res.retcode and not res.stdout:
        fail("verify_rustc_third_party.py failed:\n%s" % res.stderr)

    affected_files = ctx.scm.affected_files(glob = _RUSTC_THIRD_PARTY_GLOB)
    for finding in json.decode(res.stdout):
        filepath = finding["filepath"]
        ctx.emit.finding(
            level = "error",
            filepath = filepath if filepath in affected_files else "",
            message = finding["message"],
        )

def register_rust_checks():
    shac.register_check(shac.check(_clippy))
    shac.register_check(shac.check(_rustfmt, formatter = True))
    shac.register_check(shac.check(_verify_rustc_third_party))
