# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""SHAC checks for Python files."""

load("./common.star", "FORMATTER_MSG", "cipd_platform_name", "get_fuchsia_dir", "get_subrepo_prefix", "os_exec")

def _python_format(ctx):
    """Formats Python code using autoflake, isort and black on a Python code base.

    Args:
      ctx: A ctx instance.
    """
    py_files = ctx.scm.affected_files(glob = ["*.py", "!third_party", "!*_pb2.py"])
    if not py_files:
        return

    fuchsia_dir = get_fuchsia_dir(ctx)
    platform = cipd_platform_name(ctx)
    python_bin = "%s/prebuilt/third_party/python3/%s/bin/python3" % (
        fuchsia_dir,
        platform,
    )
    output = ctx.io.tempfile("")
    res = os_exec(
        ctx,
        [
            python_bin,
            "scripts/shac/python_format.py",
            "--python",
            python_bin,
            "--autoflake",
            "%s/third_party/pylibs/autoflake/main.py" % fuchsia_dir,
            "--isort",
            "%s/third_party/pylibs/isort/main.py" % fuchsia_dir,
            "--black",
            "%s/prebuilt/third_party/black/%s/black" % (fuchsia_dir, platform),
            "--pyproject-toml",
            "%s/pyproject.toml" % fuchsia_dir,
            # The output can exceed the limit on a subprocess's stdout size.
            "--output",
            output,
        ] + list(py_files),
        raise_on_failure = False,
    ).wait()
    if res.retcode != 0:
        # Don't let shac print the command, which includes every file path.
        fail("python_format.py failed:\n%s" % res.stderr)
    for filepath, formatted in json.decode(str(ctx.io.read_file(output))).items():
        ctx.emit.finding(
            level = "error",
            message = FORMATTER_MSG,
            filepath = filepath,
            replacements = [formatted],
        )

def _py_shebangs(ctx):
    """Validates that all Python script shebangs specify the vendored Python interpeter.

    Scripts can opt out of this by adding a comment with
    "allow-non-vendored-python" in a line after the shebang.
    """
    ignore_paths = (
        "build/bazel/",
        "build/bazel_sdk/",
        "infra/",
        "integration/",
        "vendor/",
        "third_party/",
    )
    for path in ctx.scm.affected_files(glob = "*.py"):
        if path.startswith(ignore_paths):
            continue
        lines = str(ctx.io.read_file(path, 4096)).splitlines()
        if not lines:
            continue
        first_line = lines[0]
        want_shebang = "#!/usr/bin/env fuchsia-vendored-python"
        if first_line.startswith("#!") and first_line != want_shebang:
            if len(lines) > 1 and lines[1].startswith("# allow-non-vendored-python"):
                continue
            ctx.emit.finding(
                level = "warning",
                message = "Use fuchsia-vendored-python in shebangs for Python scripts.",
                filepath = path,
                line = 1,
                replacements = [want_shebang + "\n"],
            )

def _ruff_byte_col(lines, row, col):
    """Converts Ruff's 1-based character column to shac's 1-based byte column.

    Args:
      lines: The lines of the file.
      row: 1-based line number.
      col: 1-based character column within that line.

    Returns:
      The 1-based byte column.
    """
    if row > len(lines):
        return col
    n = 0
    for i, cp in enumerate(lines[row - 1].codepoints()):
        if i >= col - 1:
            break
        n += len(cp)
    return n + 1

def _ruff_lint(ctx):
    """Lints affected Python files using ruff (https://docs.astral.sh/ruff/).

    Ruff is configured by the [tool.ruff] section of //pyproject.toml.

    Findings on lines the change adds or modifies (including every line of a
    new file) are errors, so new code can't add findings. Findings on other
    lines are warnings while existing findings are cleaned up, so nobody is
    blocked by code they didn't write. Outside the Fuchsia root (in nested
    repositories) all findings are warnings.

    Args:
      ctx: A ctx instance.
    """
    affected = ctx.scm.affected_files(glob = ["*.py", "*.pyi"])
    py_files = affected.keys()
    if not py_files:
        return

    enforce_changed_lines = not get_subrepo_prefix(ctx)

    fuchsia_dir = get_fuchsia_dir(ctx)
    ruff = "%s/prebuilt/third_party/ruff/%s/bin/ruff" % (
        fuchsia_dir,
        cipd_platform_name(ctx),
    )

    diagnostics = []

    # Split up files into batches to avoid exceeding command-line argument
    # length limit.
    batch_size = 5000
    for i in range(0, len(py_files), batch_size):
        res = os_exec(
            ctx,
            [
                ruff,
                "check",
                "--output-format=json",
                "--exit-zero",
                "--no-cache",
                # Use the same rules everywhere, including nested repos and
                # directories with their own pyproject.toml.
                "--config",
                "%s/pyproject.toml" % fuchsia_dir,
                # Apply the configured exclusions to the paths passed on the
                # command line too.
                "--force-exclude",
                "--",
            ] + py_files[i:i + batch_size],
        ).wait()
        diagnostics.extend(json.decode(res.stdout))

    root = ctx.scm.root + "/"
    file_lines = {}
    changed_lines = {}
    for diag in diagnostics:
        filepath = diag["filename"].removeprefix(root)
        if filepath not in file_lines:
            file_lines[filepath] = str(ctx.io.read_file(filepath)).split("\n")
        lines = file_lines[filepath]
        start = diag["location"]
        end = diag["end_location"]

        # Offer safe fixes as edits so the finding stays on the diagnostic's
        # own span and multi-edit fixes apply atomically.
        edits = []
        fix = diag.get("fix")
        if fix and fix["applicability"] == "safe":
            edits = [
                shac.edit(
                    edit["content"],
                    line = edit["location"]["row"],
                    col = _ruff_byte_col(
                        lines,
                        edit["location"]["row"],
                        edit["location"]["column"],
                    ),
                    end_line = edit["end_location"]["row"],
                    end_col = _ruff_byte_col(
                        lines,
                        edit["end_location"]["row"],
                        edit["end_location"]["column"],
                    ),
                )
                for edit in fix["edits"]
            ]

        code = diag.get("code") or "syntax-error"
        msg = "%s: %s" % (code, diag["message"])
        if diag.get("url"):
            msg += "\n\nSee %s" % diag["url"]

        # Like bazel_lint's unchanged_lines_warning_only mode: a finding is an
        # error if its span overlaps a line the change adds or modifies.
        # Syntax and I/O errors apply to the whole file (and can be reported
        # past the last line), so they're errors in any file the change
        # touches; untouched files (e.g. with `shac check --all`) stay
        # warnings.
        is_file_error = code in ("invalid-syntax", "syntax-error", "E902")
        is_error = False
        meta = affected.get(filepath)
        if enforce_changed_lines and meta:
            if is_file_error:
                is_error = bool(meta.action)
            else:
                if filepath not in changed_lines:
                    changed_lines[filepath] = {
                        num: True
                        for num, _ in meta.affected_lines(changed_only = True)
                    }
                is_error = any([
                    n in changed_lines[filepath]
                    for n in range(start["row"], end["row"] + 1)
                ])

        # Ruff doesn't accept `# noqa` for syntax and I/O errors.
        if is_error and not is_file_error:
            msg += "\n\nThis is an error because it's on a line this change adds or modifies. If the code is intentional, add `# noqa: %s` with a reason." % code

        ctx.emit.finding(
            level = "error" if is_error else "warning",
            message = msg,
            filepath = filepath,
            line = start["row"],
            col = _ruff_byte_col(lines, start["row"], start["column"]),
            end_line = end["row"],
            end_col = _ruff_byte_col(lines, end["row"], end["column"]),
            edits = edits,
        )

def register_python_checks():
    shac.register_check(shac.check(_python_format, formatter = True))
    shac.register_check(_py_shebangs)
    shac.register_check(shac.check(_ruff_lint, name = "ruff_lint"))
