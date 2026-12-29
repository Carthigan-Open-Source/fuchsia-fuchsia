# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for the checks in //scripts/shac/keep_sorted.star.

End-to-end tests exec the real prebuilt keep-sorted binary; mocked tests cover
displaced-span, multi-replacement, and multi-fix JSON outputs.
"""

load("//scripts/shac/keep_sorted.star", "keep_sorted")

# Split up so that keep-sorted doesn't treat the test data in this file as
# directives.
_START = "keep-sorted " + "start"
_END = "keep-sorted " + "end"

def test_keep_sorted_unsorted():
    """The finding spans the unsorted lines, and its fix sorts them."""
    res = testing.run(keep_sorted, files = {
        "foo.txt": "# %s\nb\na\n# %s\n" % (_START, _END),
    })
    asserts.eq(len(res.findings), 1)
    f = res.findings[0]
    asserts.eq((f.filepath, f.level, f.line, f.end_line), ("foo.txt", "error", 2, 3))
    asserts.eq(f.replacements, ())
    asserts.eq(f.edits, (shac.edit("a\nb\n", line = 2, end_line = 3),))
    asserts.contains(f.message, "Run `fx format-code` to fix.")
    asserts.eq(res.files["foo.txt"], "# %s\na\nb\n# %s\n" % (_START, _END))

def test_keep_sorted_sorted():
    res = testing.run(keep_sorted, files = {
        "foo.txt": "# %s\na\nb\n# %s\n" % (_START, _END),
        "bar.txt": "b\na\n",
    })
    asserts.eq(res.findings, ())

def test_keep_sorted_unmatched_directive():
    """Empty replacements deleting unmatched directives are not auto-applied."""
    unmatched_start = "# %s\nb\na\n" % _START
    unmatched_end = "a\nb\n# %s\n" % _END
    res = testing.run(keep_sorted, files = {
        "start_only.txt": unmatched_start,
        "end_only.txt": unmatched_end,
    })
    asserts.eq(len(res.findings), 2)
    by_path = {f.filepath: f for f in res.findings}

    f_start = by_path["start_only.txt"]
    asserts.eq((f_start.level, f_start.line, f_start.end_line), ("error", 1, 1))
    asserts.eq(f_start.replacements, ())
    asserts.eq(f_start.edits, ())
    asserts.true("fx format-code" not in f_start.message)

    f_end = by_path["end_only.txt"]
    asserts.eq((f_end.level, f_end.line, f_end.end_line), ("error", 3, 3))
    asserts.eq(f_end.replacements, ())
    asserts.eq(f_end.edits, ())
    asserts.true("fx format-code" not in f_end.message)

    asserts.eq(res.files["start_only.txt"], unmatched_start)
    asserts.eq(res.files["end_only.txt"], unmatched_end)

def test_keep_sorted_invalid_option():
    """Findings with null fixes (e.g. invalid directive options) emit cleanly."""
    res = testing.run(keep_sorted, files = {
        "foo.txt": "# %s invalid_opt=123\nb\na\n# %s\n" % (_START, _END),
    })
    asserts.eq(len(res.findings), 2)
    f_opt, f_sort = res.findings[0], res.findings[1]
    asserts.eq((f_opt.line, f_opt.end_line, f_opt.edits), (1, 1, ()))
    asserts.true("fx format-code" not in f_opt.message)
    asserts.eq(
        (f_sort.line, f_sort.end_line, f_sort.edits),
        (2, 3, (shac.edit("a\nb\n", line = 2, end_line = 3),)),
    )
    asserts.eq(
        res.files["foo.txt"],
        "# %s invalid_opt=123\na\nb\n# %s\n" % (_START, _END),
    )

def _run_mocked_keep_sorted(files, findings):
    return testing.run(
        keep_sorted,
        files = files,
        exec_mocks = [
            testing.exec_mock(
                cmd = [testing.any_args, "--mode=lint", testing.any_args],
                retcode = 1,
                stdout = json.encode(findings),
            ),
        ],
    )

def test_keep_sorted_displaced_edit():
    """Replacements whose lines differ from the finding's span are emitted via edits."""
    res = _run_mocked_keep_sorted(
        {
            "swap.txt": "# %s\na\nc\nb\nd\n# %s\n" % (_START, _END),
            "delete_dup.txt": "# %s\na\nb\nb\nc\n# %s\n" % (_START, _END),
        },
        [
            {
                "path": "swap.txt",
                "lines": {"start": 2, "end": 5},
                "message": "These lines are out of order.",
                "fixes": [{
                    "replacements": [{
                        "lines": {"start": 3, "end": 4},
                        "new_content": "b\nc\n",
                    }],
                }],
            },
            {
                "path": "delete_dup.txt",
                "lines": {"start": 2, "end": 5},
                "message": "These lines are out of order.",
                "fixes": [{
                    "replacements": [{
                        "lines": {"start": 4, "end": 4},
                        "new_content": "",
                    }],
                }],
            },
        ],
    )
    asserts.eq(len(res.findings), 2)
    f_swap, f_dup = res.findings[0], res.findings[1]

    asserts.eq((f_swap.line, f_swap.end_line), (2, 5))
    asserts.eq(f_swap.replacements, ())
    asserts.eq(f_swap.edits, (shac.edit("b\nc\n", line = 3, end_line = 4),))
    asserts.contains(f_swap.message, "Run `fx format-code` to fix.")
    asserts.eq(res.files["swap.txt"], "# %s\na\nb\nc\nd\n# %s\n" % (_START, _END))

    asserts.eq((f_dup.line, f_dup.end_line), (2, 5))
    asserts.eq(f_dup.edits, (shac.edit("", line = 4, end_line = 4),))
    asserts.contains(f_dup.message, "Run `fx format-code` to fix.")
    asserts.eq(res.files["delete_dup.txt"], "# %s\na\nb\nc\n# %s\n" % (_START, _END))

def test_keep_sorted_multi_replacement():
    """Multiple replacements in a single fix emit together and apply atomically."""
    res = _run_mocked_keep_sorted(
        {"foo.txt": "# %s\na\nc\nb\nd\nd\ne\n# %s\n" % (_START, _END)},
        [{
            "path": "foo.txt",
            "lines": {"start": 2, "end": 7},
            "message": "These lines are out of order.",
            "fixes": [{
                "replacements": [
                    {
                        "lines": {"start": 3, "end": 4},
                        "new_content": "b\nc\n",
                    },
                    {
                        "lines": {"start": 6, "end": 6},
                        "new_content": "",
                    },
                ],
            }],
        }],
    )
    asserts.eq(len(res.findings), 1)
    f = res.findings[0]
    asserts.eq((f.line, f.end_line), (2, 7))
    asserts.eq(f.replacements, ())
    asserts.eq(
        f.edits,
        (
            shac.edit("b\nc\n", line = 3, end_line = 4),
            shac.edit("", line = 6, end_line = 6),
        ),
    )
    asserts.contains(f.message, "Run `fx format-code` to fix.")
    asserts.eq(res.files["foo.txt"], "# %s\na\nb\nc\nd\ne\n# %s\n" % (_START, _END))

def test_keep_sorted_multiple_alternative_fixes():
    """Findings with multiple alternative fixes do not combine them into edits."""
    content = "# %s\nb\na\n# %s\n" % (_START, _END)
    res = _run_mocked_keep_sorted(
        {"foo.txt": content},
        [{
            "path": "foo.txt",
            "lines": {"start": 2, "end": 3},
            "message": "Ambiguous fix",
            "fixes": [
                {"replacements": [{"lines": {"start": 2, "end": 3}, "new_content": "a\nb\n"}]},
                {"replacements": [{"lines": {"start": 2, "end": 3}, "new_content": "b\na\n"}]},
            ],
        }],
    )
    asserts.eq(len(res.findings), 1)
    f = res.findings[0]
    asserts.eq(f.edits, ())
    asserts.eq(f.replacements, ())
    asserts.true("fx format-code" not in f.message)
    asserts.eq(res.files["foo.txt"], content)
