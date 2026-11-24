# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for the checks in //scripts/shac/python.star."""

load("//scripts/shac/python.star", "_py_shebangs", "_ruff_lint")

_WANT_SHEBANG = "#!/usr/bin/env fuchsia-vendored-python"

def test_py_shebangs():
    res = testing.run(_py_shebangs, files = {
        "foo.py": """\
#!/usr/bin/env python3
import os
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = "Use fuchsia-vendored-python in shebangs for Python scripts.",
            filepath = "foo.py",
            line = 1,
            replacements = [_WANT_SHEBANG + "\n"],
        ),
    ))
    asserts.eq(res.files["foo.py"], _WANT_SHEBANG + """
import os
""")

def test_py_shebangs_ok():
    res = testing.run(_py_shebangs, files = {
        "correct.py": _WANT_SHEBANG + "\n",
        "no_shebang.py": "import os\n",
        "empty.py": "",
        "opt_out.py": """\
#!/usr/bin/env python3
# allow-non-vendored-python
""",
        "build/bazel/foo.py": "#!/usr/bin/env python3\n",
        "third_party/foo.py": "#!/usr/bin/env python3\n",
        "foo.sh": "#!/bin/bash\n",
    })
    asserts.eq(res.findings, ())

# ruff is mocked in the ruff_lint tests. Its JSON output format was captured
# from ruff 0.17.

def _diag(filepath, code, message, start, end, fix = None):
    """Returns a diagnostic in ruff's JSON output format."""
    return {
        "code": code,
        "message": message,
        "url": "https://docs.astral.sh/ruff/rules/test-rule" if code != "invalid-syntax" else None,
        "filename": "%s/%s" % (testing.root, filepath),
        "location": {"row": start[0], "column": start[1]},
        "end_location": {"row": end[0], "column": end[1]},
        "fix": fix,
    }

def _fix(edits, applicability = "safe"):
    """Returns a fix in ruff's JSON output format from (content, start, end) edits."""
    return {
        "applicability": applicability,
        "message": "Fix it",
        "edits": [
            {
                "content": content,
                "location": {"row": start[0], "column": start[1]},
                "end_location": {"row": end[0], "column": end[1]},
            }
            for content, start, end in edits
        ],
    }

def _run_ruff(files, diagnostics):
    return testing.run(
        _ruff_lint,
        files = files,
        exec_mocks = [
            testing.exec_mock(
                cmd = [testing.any_args, "check", "--output-format=json", testing.any_args],
                stdout = json.encode(diagnostics),
            ),
        ],
    )

def test_ruff_lint_safe_fix():
    """A safe fix that spans exactly the finding is offered as a replacement."""
    res = _run_ruff(
        {"foo.py": 'print(f"hello")\n'},
        [_diag(
            "foo.py",
            "F541",
            "f-string without any placeholders",
            (1, 7),
            (1, 15),
            fix = _fix([('"hello"', (1, 7), (1, 15))]),
        )],
    )
    asserts.eq(len(res.findings), 1)
    f = res.findings[0]
    asserts.eq(
        (f.filepath, f.level, f.line, f.col, f.end_line, f.end_col),
        ("foo.py", "warning", 1, 7, 1, 15),
    )
    asserts.eq(
        f.message,
        "F541: f-string without any placeholders\n\nSee https://docs.astral.sh/ruff/rules/test-rule",
    )
    asserts.eq(res.files["foo.py"], 'print("hello")\n')

def test_ruff_lint_no_replacement():
    """No replacement is offered for findings without a single safe edit."""
    res = _run_ruff(
        {"foo.py": "x = 1\nprint(undefined_name)\n"},
        [
            # No fix.
            _diag("foo.py", "F821", "Undefined name `undefined_name`", (2, 7), (2, 21)),
            # An unsafe fix.
            _diag(
                "foo.py",
                "F841",
                "Local variable `x` is assigned to but never used",
                (1, 1),
                (1, 2),
                fix = _fix([("", (1, 1), (2, 1))], applicability = "unsafe"),
            ),
            # A safe fix with multiple edits.
            _diag(
                "foo.py",
                "F999",
                "Multiple edits",
                (1, 1),
                (1, 2),
                fix = _fix([("y", (1, 1), (1, 2)), ("y", (2, 7), (2, 21))]),
            ),
        ],
    )
    asserts.eq(
        [(f.line, f.col, f.replacements) for f in res.findings],
        [(2, 7, ()), (1, 1, ()), (1, 1, ())],
    )
    asserts.eq(res.files["foo.py"], "x = 1\nprint(undefined_name)\n")

def test_ruff_lint_fix_at_edit_span():
    """A safe fix for a different span than the diagnostic is emitted at the edit's span."""
    res = _run_ruff(
        {"foo.py": "import os\nimport sys\n\nprint(sys.argv)\n"},
        [_diag(
            "foo.py",
            "F401",
            "`os` imported but unused",
            (1, 8),
            (1, 10),
            # Removes the whole line, including its newline.
            fix = _fix([("", (1, 1), (2, 1))]),
        )],
    )
    asserts.eq(len(res.findings), 1)
    f = res.findings[0]
    asserts.eq((f.line, f.col, f.end_line, f.end_col), (1, 1, 2, 1))
    asserts.eq(res.files["foo.py"], "import sys\n\nprint(sys.argv)\n")

def test_ruff_lint_multibyte_columns():
    """ruff's character columns are converted to shac's byte columns."""
    res = _run_ruff(
        {"foo.py": 'x = "\u00e9"; print(f"hello")\n'},
        [_diag(
            "foo.py",
            "F541",
            "f-string without any placeholders",
            (1, 16),
            (1, 24),
            fix = _fix([('"hello"', (1, 16), (1, 24))]),
        )],
    )
    asserts.eq(len(res.findings), 1)

    # "\u00e9" is two bytes in UTF-8.
    asserts.eq((res.findings[0].col, res.findings[0].end_col), (17, 25))
    asserts.eq(res.files["foo.py"], 'x = "\u00e9"; print("hello")\n')

def test_ruff_lint_syntax_error():
    """Syntax errors have no URL, and may be reported at the end of the file."""
    res = _run_ruff(
        {"foo.py": "def f(:\n"},
        [
            _diag("foo.py", "invalid-syntax", "Expected a parameter", (1, 7), (1, 8)),
            _diag("foo.py", "invalid-syntax", "unexpected EOF while parsing", (2, 1), (2, 1)),
        ],
    )
    asserts.eq(
        [(f.message, f.line, f.col) for f in res.findings],
        [
            ("invalid-syntax: Expected a parameter", 1, 7),
            ("invalid-syntax: unexpected EOF while parsing", 2, 1),
        ],
    )

def test_ruff_lint_no_python_files():
    # No exec_mocks: fails if ruff is run.
    res = testing.run(_ruff_lint, files = {"foo.txt": "hello\n"})
    asserts.eq(res.findings, ())
