# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines SHAC checks for DML files."""

load("./common.star", "FORMATTER_MSG", "compiled_tool_path", "os_exec")

def _dml_format(ctx):
    """Runs `cmc format` on .dml files.

    Args:
      ctx: A ctx instance.
    """
    dml_files = ctx.scm.affected_files(glob = "*.dml")
    if not dml_files:
        return
    exe = compiled_tool_path(ctx, "cmc")
    procs = []
    for f in dml_files:
        procs.append((f, os_exec(ctx, [exe, "format", f])))

    for f, proc in procs:
        formatted = proc.wait().stdout
        original = str(ctx.io.read_file(f))
        if formatted != original:
            ctx.emit.finding(
                level = "warning",
                message = FORMATTER_MSG,
                filepath = f,
                replacements = [formatted],
            )

def _dml_lint(ctx):
    """Runs `dmlc lint` on affected .dml files.

    Args:
      ctx: A ctx instance.
    """
    affected = ctx.scm.affected_files(glob = ["*.dml"])
    dml_files = [
        f
        for f in affected
        if f.endswith(".dml")
    ]
    if not dml_files:
        return
    exe = compiled_tool_path(ctx, "dmlc")
    out = ctx.io.tempfile("")
    res = os_exec(
        ctx,
        [exe, "lint", "--format", "json", "--output", out] + dml_files,
        ok_retcodes = (0, 1),
    ).wait()
    raw = str(ctx.io.read_file(out)).strip()
    if not raw:
        if res.retcode != 0:
            fail("dmlc lint failed:\n%s" % (res.stderr or res.stdout))
        return

    # Cache of changed line numbers per file to avoid recalculating for
    # multiple findings in the same file. Populated on demand as values are
    # needed.
    changed_lines_by_file = {}

    for f in json.decode(raw) or []:
        filepath = f["filepath"]
        line = f.get("line")
        end_line = f.get("end_line")
        level = f.get("level", "error")

        # Downgrade pre-existing "error" findings on unchanged lines (and
        # untouched files during `shac check --all`) to "warning" so
        # new/modified `.dml` lines still fail presubmit while existing tree
        # debt does not break `shac check --all`.
        if level == "error":
            if line:
                if filepath not in changed_lines_by_file:
                    changed_lines_by_file[filepath] = set([
                        num
                        for num, _ in affected[filepath].affected_lines(changed_only = True)
                    ])
                file_changed_lines = changed_lines_by_file[filepath]
                span_end = end_line if end_line else line
                touches_changed_line = any([
                    ln in file_changed_lines
                    for ln in range(line, span_end + 1)
                ])
            else:
                # File-level finding (no line number).
                touches_changed_line = bool(affected[filepath].action)

            if not touches_changed_line:
                level = "warning"

        col = f.get("col")
        end_col = f.get("end_col")
        ctx.emit.finding(
            level = level,
            message = "%s [%s]" % (f["message"], f["rule"]),
            filepath = filepath,
            line = line or None,
            col = (col or None) if line else None,
            end_line = (end_line or None) if line else None,
            end_col = (end_col or None) if (line and col) else None,
        )

def register_dml_checks():
    shac.register_check(shac.check(_dml_format, formatter = True))
    shac.register_check(shac.check(_dml_lint))
