# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines SHAC checks for C and C++ files."""

load(
    "./common.star",
    "FORMATTER_MSG",
    "cipd_platform_name",
    "get_build_dir",
    "get_fuchsia_dir",
    "os_exec",
)

# Non-third_party paths excluded from C/C++ formatting and static analysis checks.
_COMMON_IGNORED_GLOBS = [
    "!/build/bazel/fuchsia_idk/validation_data/**",
    "!/build/sdk/generate_prebuild_idk/validation_data/**",
    "!/src/devices/tools/fidlgen_banjo/tests/**",
    "!**/goldens/**",
]

# Paths excluded from C/C++ formatting and static analysis checks.
_IGNORED_GLOBS = _COMMON_IGNORED_GLOBS + [
    "!**/third_party/**",
]

# Maximum number of affected C/C++ files to analyze with clang-tidy in a single run.
_MAX_CLANG_TIDY_FILES = 100

def _clang_format(ctx):
    """Formats C/C++/Proto code using clang-format."""
    cpp_files = list(ctx.scm.affected_files(glob = [
        "*.c",
        "*.cc",
        "*.cpp",
        "*.h",
        "*.hh",
        "*.hpp",
        "*.proto",
    ] + _IGNORED_GLOBS).keys())
    if not cpp_files:
        return

    fuchsia_dir = get_fuchsia_dir(ctx)
    platform = cipd_platform_name(ctx)
    clang_format_bin = "%s/prebuilt/third_party/clang/%s/bin/clang-format" % (
        fuchsia_dir,
        platform,
    )

    base_cmd = [
        clang_format_bin,
        "-style=file",
        "-fallback-style=Google",
        "-sort-includes",
    ]

    batch_size = 500
    dry_run_procs = []
    for i in range(0, len(cpp_files), batch_size):
        batch = cpp_files[i:i + batch_size]
        dry_run_procs.append(
            os_exec(
                ctx,
                base_cmd + ["--dry-run", "--Werror", "--ferror-limit=1"] + batch,
                ok_retcodes = [0, 1],
            ),
        )

    violation_suffix = ": error: code should be clang-formatted [-Wclang-format-violations]"
    unformatted = []
    for proc in dry_run_procs:
        res = proc.wait()
        batch_unformatted = []
        for line in res.stderr.splitlines():
            if line.endswith(violation_suffix):
                filepath = line[:-len(violation_suffix)].rsplit(":", 2)[0]
                batch_unformatted.append(filepath)
        if res.retcode and not batch_unformatted:
            fail("clang-format failed:\n%s" % res.stderr)
        unformatted.extend(batch_unformatted)

    procs = []
    for filepath in unformatted:
        procs.append((
            filepath,
            os_exec(ctx, base_cmd + [filepath]),
        ))

    for filepath, proc in procs:
        formatted = proc.wait().stdout

        # Protobuf string fields in SARIF output (--json-output) require valid UTF-8.
        # If a file contains non-UTF-8 bytes (e.g. Latin-1/Windows-1252 comments),
        # omit replacements so shac does not crash marshaling sarif.ArtifactContent.text.
        is_valid_utf8 = (formatted == "".join(formatted.codepoints()))
        if is_valid_utf8:
            msg = FORMATTER_MSG
            replacements = [formatted]
        else:
            msg = (
                "File not formatted and contains non-UTF-8 bytes. " +
                "Convert the file to UTF-8 or add it to _IGNORED_GLOBS " +
                "if it should not be formatted."
            )
            replacements = []
        ctx.emit.finding(
            # Switch to "error" once existing unformatted files in the tree are cleaned up.
            level = "warning",
            message = msg,
            filepath = filepath,
            replacements = replacements,
        )

def _header_guards(ctx):
    """Checks and formats C/C++ header guards."""
    affected = ctx.scm.affected_files(glob = [
        "*.h",
    ] + _IGNORED_GLOBS)
    headers = list(affected.keys())
    if not headers:
        return

    fuchsia_dir = get_fuchsia_dir(ctx)
    platform = cipd_platform_name(ctx)
    python_bin = "%s/prebuilt/third_party/python3/%s/bin/python3" % (
        fuchsia_dir,
        platform,
    )
    checker_script = "%s/scripts/shac/check_header_guards.py" % fuchsia_dir

    # The results can exceed shac's limit on a subprocess's stdout size.
    output = ctx.io.tempfile("")
    os_exec(
        ctx,
        [
            python_bin,
            checker_script,
            "--root",
            fuchsia_dir,
            "--json",
            "--output",
            output,
        ] + headers,
    ).wait()

    for item in json.decode(str(ctx.io.read_file(output))):
        meta = affected.get(item["path"])

        # Gerrit hides line-anchored warning findings outside added diff hunks,
        # so omit line/end_line on renames and copies until this check is
        # promoted to "error".
        omit_line = meta != None and meta.action in ("R", "C")
        if "error" in item:
            ctx.emit.finding(
                level = "warning",
                message = item["error"] or ("Header guard issue in %s." % item["path"]),
                filepath = item["path"],
                line = None if omit_line else item.get("line"),
            )
        else:
            edits = [
                shac.edit(
                    e["replacement"],
                    line = e.get("line"),
                    col = e.get("col"),
                    end_line = e.get("end_line"),
                    end_col = e.get("end_col"),
                )
                for e in item["edits"]
            ]
            ctx.emit.finding(
                level = "warning",
                message = FORMATTER_MSG,
                filepath = item["path"],
                line = None if omit_line else item.get("line"),
                end_line = None if omit_line else item.get("end_line"),
                edits = edits,
            )

def _clang_tidy(ctx):
    """Runs clang-tidy on C/C++ source files."""
    cpp_affected = ctx.scm.affected_files(glob = [
        "*.c",
        "*.cc",
        "*.cpp",
    ] + _IGNORED_GLOBS)

    header_affected = ctx.scm.affected_files(glob = [
        "*.h",
        "*.hh",
        "*.hpp",
    ] + _IGNORED_GLOBS)

    # SHAC's `ctx.scm.affected_files()` sets `meta.action` to the git
    # diff-filter code (e.g. "M", "A") for files modified/added relative to
    # upstream (across `shac check`, `shac check --all`, and explicit file
    # arguments) and `""` for untouched files (including unmodified files
    # under `--all`, unmodified explicit file arguments such as
    # `fx lint path/to/file.cc`, and non-git checkouts).
    #
    # Therefore, if any file has a non-empty `meta.action`, analyze only those
    # modified/added files (which narrows `--all` runs down to modified files);
    # otherwise fall back to all returned keys (which handles explicit
    # unmodified file arguments and non-git checkouts, while
    # `_MAX_CLANG_TIDY_FILES` below still skips `--all` runs when zero C/C++
    # files were modified in git).
    cpp_modified = [f for f, m in cpp_affected.items() if m.action]
    header_modified = [f for f, m in header_affected.items() if m.action]
    if cpp_modified or header_modified:
        cpp_files = cpp_modified
        header_files = header_modified
    else:
        cpp_files = list(cpp_affected.keys())
        header_files = list(header_affected.keys())

    if not cpp_files and not header_files:
        return

    # Full AST compilation is computationally expensive (~1-5 seconds per file).
    # Skip analysis when the number of target C/C++ files exceeds the threshold
    # (such as on large C++ refactors or `--all` runs with no modified C/C++ files).
    total_files = len(cpp_files) + len(header_files)
    if total_files > _MAX_CLANG_TIDY_FILES:
        return

    # clang-tidy requires the build output directory to locate compile_commands.json
    # and generated headers (such as FIDL bindings). If fuchsia_build_dir is not
    # configured, we cannot resolve compilation flags and must exit early.
    build_dir_var = ctx.vars.get("fuchsia_build_dir")
    if not build_dir_var:
        return

    fuchsia_dir = get_fuchsia_dir(ctx)
    platform = cipd_platform_name(ctx)
    python_bin = "%s/prebuilt/third_party/python3/%s/bin/python3" % (
        fuchsia_dir,
        platform,
    )
    clang_tidy_bin = "%s/prebuilt/third_party/clang/%s/bin/clang-tidy" % (
        fuchsia_dir,
        platform,
    )
    driver_script = "%s/scripts/shac/clang_tidy.py" % fuchsia_dir
    build_dir = get_build_dir(ctx)

    res = os_exec(
        ctx,
        [
            python_bin,
            driver_script,
            "--clang-tidy",
            clang_tidy_bin,
            "--build-dir",
            build_dir,
            "--root",
            ctx.scm.root,
        ] + cpp_files + header_files,
        env = {
            "PYTHONPATH": fuchsia_dir + "/third_party/pyyaml/src/lib",
        },
    ).wait()

    if res.stderr:
        print(res.stderr.strip())  # allow-print

    # Cache affected line numbers per file to avoid recomputing for multiple
    # findings in the same file. `meta.affected_lines()` returns only added or
    # modified lines for default `shac check` and explicit modified files, while
    # returning all lines for `--all` (preserving `fx lint --all
    # --only=clang_tidy <file>` for whole-file checks), unmodified explicit
    # files, untracked explicit files under `--no-untracked`, and non-git
    # checkouts. File-level findings (no line number) are always emitted.
    affected_lines_by_file = {}
    for finding in json.decode(res.stdout):
        filepath = finding["filepath"]
        line = finding.get("line")
        if line:
            meta = cpp_affected.get(filepath)
            if meta == None:
                meta = header_affected.get(filepath)
            if meta != None:
                if filepath not in affected_lines_by_file:
                    affected_lines_by_file[filepath] = set([
                        num
                        for num, _ in meta.affected_lines()
                    ])
                end_line = finding.get("end_line") or line
                end_col = finding.get("end_col")

                # A half-open span ending at column 1 of a later line only covers
                # up through the preceding line's newline.
                last_line = end_line - 1 if end_col == 1 and end_line > line else end_line
                affected = affected_lines_by_file[filepath]
                if not any([n in affected for n in range(line, last_line + 1)]):
                    continue
            edits = [
                shac.edit(
                    e["replacement"],
                    line = e["line"],
                    col = e["col"],
                    end_line = e["end_line"],
                    end_col = e["end_col"],
                )
                for e in finding.get("edits", [])
            ]
            ctx.emit.finding(
                level = "warning",
                message = finding["message"],
                filepath = filepath,
                line = line,
                col = finding.get("col"),
                end_line = finding.get("end_line"),
                end_col = finding.get("end_col"),
                edits = edits,
            )
        else:
            ctx.emit.finding(
                level = "warning",
                message = finding["message"],
                filepath = filepath,
            )

# Files scanned by _cpp_angled_root_includes.
#
# Unlike _IGNORED_GLOBS, only the top-level //third_party tree is excluded:
# first-party Fuchsia drivers living under nested `third_party/`
# directories (for example //src/connectivity/.../third_party/...) are compiled
# with Fuchsia include roots and must follow the Fuchsia include style too.
_CPP_INCLUDE_GLOBS = [
    "*.c",
    "*.cc",
    "*.cpp",
    "*.cxx",
    "*.h",
    "*.hh",
    "*.hpp",
    "*.inc",
    "*.inl",
    "*.m",
    "*.mm",
    "*.S",
    "!/third_party/**",
] + _COMMON_IGNORED_GLOBS

# Matches `#include <...>` directives whose path starts at the checkout root.
#
# The Fuchsia C++ style guide
# (//docs/development/languages/c-cpp/cpp-style.md, "Includes") and the C/C++
# naming guide (//docs/development/languages/c-cpp/naming.md, "Include paths")
# reserve `<angle brackets>` for:
#   - system headers (`<zircon/...>` vDSO headers, C/C++ standard library),
#   - global headers (`<fuchsia/...>`, `<fidl/...>` FIDL bindings),
#   - library headers exported through a dedicated include root
#     (`<lib/...>`, `<fbl/...>`, `<ktl/...>`, ...), and
#   - third-party headers under their canonical names (`<gtest/gtest.h>`).
# Implementation headers, including generated ones, must instead be included
# with `"quotes"` and their full path from the root of the source tree (for
# example `"src/lib/fxl/macros.h"`), and root-relative third-party paths must
# also be quoted (`"third_party/..."`).
#
# An angled include that starts with a top-level checkout directory (`src/`,
# `sdk/`, `vendor/`, ...) or a physical Zircon source subtree
# (`zircon/system/`, `zircon/kernel/`, ..., as opposed to vDSO `<zircon/...>`
# system headers) violates both rules. It only compiles in GN because
# //build/config:default_include_dirs passes `-I//` and `-I$root_gen_dir` to
# every target. Bazel exposes the workspace root only through `-iquote .`, so
# such includes break the GN-to-Bazel migration and force per-target
# `copts = ["-I."]` workarounds.
_ROOT_ANGLED_INCLUDE_RE = (
    r"^\s*#\s*include\s*<(" +
    r"(?:boards|build|bundles|examples|products|scripts|sdk|src|third_party|tools|vendor)/|" +
    r"zircon/(?:kernel|system|third_party|tools)/" +
    r")([^>]*)>"
)

def _cpp_angled_root_includes(ctx):
    """Rejects `#include <...>` directives rooted at the checkout root.

    See the comment on _ROOT_ANGLED_INCLUDE_RE for the style-guide rules this
    enforces and why they matter for the Bazel migration.

    Args:
      ctx: A ctx instance.
    """
    for filepath, meta in ctx.scm.affected_files(glob = _CPP_INCLUDE_GLOBS).items():
        for line_num, line in meta.affected_lines():
            match = ctx.re.match(_ROOT_ANGLED_INCLUDE_RE, line)
            if not match:
                continue
            prefix = match.groups[1]
            path = prefix + match.groups[2]
            if prefix == "examples/" and (
                path.endswith("/cpp/fidl.h") or path.endswith("/cpp/fidl_test_base.h")
            ):
                continue
            if prefix == "sdk/":
                hint = (
                    "For SDK library headers exported with `include_base = \"//sdk\"`, " +
                    "include `<%s>` instead; otherwise use `\"%s\"`." % (path[len("sdk/"):], path)
                )
            elif prefix.startswith("zircon/"):
                hint = (
                    "Include the header through its exported include root (for example " +
                    "`<zircon/...>` or `<lib/...>`), or use `\"%s\"` for an " % path +
                    "implementation header."
                )
            elif prefix == "third_party/":
                hint = (
                    "Include the header by its canonical name (for example " +
                    "`<gtest/gtest.h>`) or use `\"%s\"`." % path
                )
            else:
                hint = "Use `\"%s\"` instead." % path
            ctx.emit.finding(
                level = "error",
                message = (
                    "`<%s>` is included with angle brackets " % path +
                    "from the checkout root. Per the Fuchsia C++ style guide " +
                    "(//docs/development/languages/c-cpp/cpp-style.md#includes), angle " +
                    "brackets are only for system, global, library, and canonical " +
                    "third-party headers, and such includes do not build in Bazel. " +
                    hint + " Then run `fx format-code` to re-sort includes."
                ),
                filepath = filepath,
                line = line_num,
                col = match.offset + 1,
                end_col = match.offset + len(match.groups[0]) + 1,
            )

def register_cpp_checks():
    shac.register_check(shac.check(_clang_format, formatter = True))
    shac.register_check(shac.check(_clang_tidy))
    shac.register_check(shac.check(_cpp_angled_root_includes))
    shac.register_check(shac.check(_header_guards, formatter = True))
