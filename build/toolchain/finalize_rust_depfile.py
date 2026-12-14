#!/usr/bin/env fuchsia-vendored-python
# Copyright 2020 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import errno
import os
import pathlib
import re
import shutil
import sys
from collections.abc import Collection, Iterator, Sequence

# Exempt targets with these prefixes from source-list verification.
_EXEMPTION_PREFIXES = (
    # TODO(https://fxbug.dev/42134670): cargo-gnaw should generate sources files
    # for third party crates.
    "//third_party/rust_crates:",
)

_ESCAPE_SPECIAL_RE = re.compile(r"(\\*)( |#|:)")


def _split_depfile_tokens(text: str) -> Sequence[str]:
    """Splits a depfile rule side into unescaped path tokens."""
    if "\\" not in text and "$$" not in text:
        return tuple(text.split())
    tokens: list[str] = []
    current: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == "\\" and i + 1 < n and text[i + 1] in (" ", "#", ":", "\\"):
            current.append(text[i + 1])
            i += 2
            continue
        if ch == "$" and i + 1 < n and text[i + 1] == "$":
            current.append("$")
            i += 2
            continue
        if ch in (" ", "\t"):
            if current:
                tokens.append("".join(current))
                current = []
            i += 1
            continue
        current.append(ch)
        i += 1
    if current:
        tokens.append("".join(current))
    return tuple(tokens)


def _find_unescaped_colon(line: str) -> int:
    """Returns the index of the first rule-separator ':' in line, or -1."""
    i = 0
    n = len(line)
    while i < n:
        ch = line[i]
        if ch == "\\" and i + 1 < n:
            i += 2
            continue
        if ch == ":" and (i + 1 == n or line[i + 1] in (" ", "\t")):
            return i
        i += 1
    return -1


def _iter_unfolded_lines(text: str) -> Iterator[str]:
    """Yields logical depfile lines with backslash continuations unfolded."""
    pending: list[str] = []
    for raw_line in text.splitlines():
        if (len(raw_line) - len(raw_line.rstrip("\\"))) % 2 == 1:
            pending.append(raw_line[:-1])
            continue
        if pending:
            pending.append(raw_line)
            yield " ".join(pending)
            pending.clear()
        else:
            yield raw_line
    if pending:
        yield " ".join(pending)


def _parse_depfile_rules(
    text: str,
    *,
    stop_after_first_non_phony: bool = False,
) -> Sequence[tuple[Sequence[str], Sequence[str]]]:
    """Parses Makefile depfile text into (targets, deps) rule pairs."""
    rules: list[tuple[Sequence[str], Sequence[str]]] = []
    for raw_line in _iter_unfolded_lines(text):
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        colon = _find_unescaped_colon(line)
        if colon < 0:
            continue
        targets = _split_depfile_tokens(line[:colon])
        deps = _split_depfile_tokens(line[colon + 1 :])
        if targets:
            rules.append((targets, deps))
            if stop_after_first_non_phony and deps:
                break
    return tuple(rules)


def _escape_depfile_path(path: str) -> str:
    """Escapes special Makefile/Ninja characters in a depfile path."""
    return _ESCAPE_SPECIAL_RE.sub(
        lambda m: m.group(1) * 2 + "\\" + m.group(2),
        path.replace("$", "$$"),
    )


def _normalize_dep_path(
    dep: str,
    cwd: str,
    relativize_roots: Collection[str],
) -> tuple[str, str]:
    """Returns (canonical_abs_path, normalized_dep_path).

    Paths under any directory in `relativize_roots` (such as the build
    directory or checkout root) are rewritten relative to `cwd` so Ninja
    matches them against build-relative edges even on local builds where RBE
    depfile rewriting does not run. External paths (e.g., `/usr/lib/...`)
    are preserved as emitted by the linker.
    """
    dep_abs = os.path.abspath(os.path.join(cwd, dep))
    for root in relativize_roots:
        if os.path.commonpath((root, dep_abs)) == root:
            return dep_abs, os.path.relpath(dep_abs, cwd)
    return dep_abs, dep


def _build_file_source_path(target: str, source_path: str) -> str:
    """Returns a source path suitable for listing in a BUILD.gn file.

    The returned path is relative to the `target` GN label, or source absolute
    if the `source_path` is not a descendent of the `target`.

    Eg. for `target` of '//src/sys/component_manager:bin':
      when source_path='../../src/sys/component_manager/src/main.rs'
        return 'src/main.rs'
      when source_path='../../third_party/assets/font.ttf'
        return '//third_party/assets/font.ttf'
    """
    trimmed = source_path
    while trimmed.startswith("../"):
        trimmed = trimmed[3:]
    target_dir = target[2:].split(":")[0]
    if trimmed.startswith(target_dir):
        return os.path.relpath(trimmed, start=target_dir)
    return f"//{trimmed}"


def _print_suggested_sources(varname: str, sources: Collection[str]) -> None:
    """Prints a GN list variable assignment with the variable name `varname`."""
    print(f"  {varname} = [", file=sys.stderr)
    for source in sorted(sources):
        print(f'    "{source}",', file=sys.stderr)
    print("  ]", file=sys.stderr)


def _has_skip_sentinel(sources: Collection[str]) -> bool:
    """Returns True if sources contain the verification opt-out sentinel."""
    return any(
        source.endswith("/build/rust/__SKIP_ENFORCEMENT__.rs")
        for source in sources
    )


def _verify_sources(
    label: str,
    depfile_path: pathlib.Path,
    depfile_rules: Sequence[tuple[Sequence[str], Sequence[str]]],
    expected_sources: Collection[str],
    ignore_prefixes: Collection[str],
    ignore_rspfiles: Collection[pathlib.Path],
) -> int:
    """Verifies rustc depfile sources against declared GN sources."""
    ignore_paths: set[str] = set()
    for rspfile in ignore_rspfiles:
        ignore_paths.update(rspfile.read_text(encoding="utf-8").splitlines())

    expected_source_set = set(expected_sources)

    # Check the primary (first non-phony) rule emitted by rustc.
    primary_deps = next((deps for _targets, deps in depfile_rules if deps), ())

    actual_sources = {
        rel
        for rel in (
            os.path.relpath(os.path.normpath(source)) for source in primary_deps
        )
        if not any(rel.startswith(prefix) for prefix in ignore_prefixes)
    } - ignore_paths

    unlisted_sources = actual_sources.difference(expected_source_set)
    if unlisted_sources:
        # Resolve symlinks for ignore prefixes. Some compilers (like rustc)
        # resolve symlinks in depfiles (e.g. pointing into .jiri_root/packages
        # when package-cache is enabled), while ignore prefixes passed from GN
        # are unresolved workspace paths.
        abs_real_prefixes: set[str] = set()
        for p in ignore_prefixes:
            abs_real_prefixes.add(os.path.realpath(p))
            if os.path.exists(p) and os.path.isdir(p):
                try:
                    for entry in os.scandir(p):
                        if entry.is_symlink():
                            abs_real_prefixes.add(os.path.realpath(entry.path))
                except OSError as e:
                    print(
                        f"Warning: finalize_rust_depfile.py failed to scan {p} for symlinks: {e}",
                        file=sys.stderr,
                    )

        real_unlisted_matched = {
            source
            for source in unlisted_sources
            if any(
                os.path.realpath(source).startswith(p)
                for p in abs_real_prefixes
            )
        }
        unlisted_sources -= real_unlisted_matched

    if unlisted_sources:
        # Overly-specified sources are not treated as an error here; Ninja will
        # still fail if listed sources do not exist.
        for source in unlisted_sources:
            print(
                f"error: source file `{source}` was used during compilation "
                "but not listed in BUILD.gn",
                file=sys.stderr,
            )
        _print_suggested_sources(
            f"actual depfile list from {depfile_path}", actual_sources
        )
        _print_suggested_sources("expected_sources", expected_source_set)

        print(
            f"note: the BUILD.gn file for {label} should have the following:\n",
            file=sys.stderr,
        )

        rust_sources = tuple(
            _build_file_source_path(label, source)
            for source in actual_sources
            if source.endswith(".rs")
        )
        if rust_sources:
            _print_suggested_sources("sources", rust_sources)

        non_rust_sources = tuple(
            _build_file_source_path(label, source)
            for source in actual_sources
            if not source.endswith(".rs")
        )
        if non_rust_sources:
            _print_suggested_sources("inputs", non_rust_sources)

        return 1
    return 0


def _merge_link_depfile_text(
    depfile_text: str,
    link_depfile_text: str,
    depfile_rules: Sequence[tuple[Sequence[str], Sequence[str]]] | None = None,
    cwd: str | None = None,
    source_root: str | None = None,
) -> str:
    """Merges persistent linker dependencies into a rustc depfile.

    Ephemeral files created by rustc for linking (such as temporary `.rcgu.o`
    objects or `/tmp/rustc*` linker scripts) are deleted before rustc exits and
    must be omitted so Ninja does not treat them as missing inputs.
    """
    resolved_cwd = os.path.abspath(os.getcwd() if cwd is None else cwd)
    relativize_roots = (
        (
            resolved_cwd,
            os.path.abspath(os.path.join(resolved_cwd, source_root)),
        )
        if source_root is not None
        else (resolved_cwd,)
    )

    rules = (
        _parse_depfile_rules(depfile_text)
        if depfile_rules is None
        else depfile_rules
    )
    existing_abs: set[str] = set()
    primary_target: str | None = None
    for targets, deps in rules:
        if not deps:
            continue
        if primary_target is None:
            primary_target = targets[0]
        for path in (*targets, *deps):
            existing_abs.add(os.path.abspath(os.path.join(resolved_cwd, path)))

    new_deps: list[str] = []
    for targets, deps in _parse_depfile_rules(link_depfile_text):
        if not deps:
            continue
        for target in targets:
            existing_abs.add(
                os.path.abspath(os.path.join(resolved_cwd, target))
            )
        if primary_target is None:
            _, primary_target = _normalize_dep_path(
                targets[0], resolved_cwd, relativize_roots
            )
        for dep in deps:
            dep_abs, dep_normalized = _normalize_dep_path(
                dep, resolved_cwd, relativize_roots
            )
            # Ephemeral rustc `.rcgu.o` objects are deleted when rustc exits,
            # but another concurrent rustc invocation sharing an output prefix
            # may temporarily have the same `.rcgu.o` path on disk
            # (https://fxbug.dev/590155776), so filter them unconditionally
            # rather than relying solely on os.path.exists.
            if (
                dep_abs in existing_abs
                or dep_normalized.endswith(".rcgu.o")
                or not os.path.exists(dep_abs)
            ):
                continue
            existing_abs.add(dep_abs)
            new_deps.append(dep_normalized)

    if not new_deps or primary_target is None:
        return depfile_text

    if depfile_text and not depfile_text.endswith("\n"):
        prefix = f"{depfile_text}\n"
    else:
        prefix = depfile_text
    escaped_target = _escape_depfile_path(primary_target)
    escaped_deps = " ".join(_escape_depfile_path(dep) for dep in new_deps)
    return f"{prefix}{escaped_target}: {escaped_deps}\n"


_RUSTC_BOOL_TRUE = frozenset({"y", "yes", "on", "true"})
_RUSTC_BOOL_FALSE = frozenset({"n", "no", "off", "false"})


def _rustflags_enable_save_temps(rustflags: Sequence[str]) -> bool:
    """Returns whether rustflags enable rustc's `-C save-temps` option."""
    enabled = False
    i = 0
    n = len(rustflags)
    while i < n:
        arg = rustflags[i]
        i += 1
        if arg == "--":
            break
        if arg in ("-C", "--codegen"):
            if i >= n:
                break
            opt = rustflags[i]
            i += 1
        elif arg.startswith("-C"):
            opt = arg[2:]
        elif arg.startswith("--codegen="):
            opt = arg[len("--codegen=") :]
        else:
            continue
        key, sep, value = opt.partition("=")
        if key.replace("_", "-") != "save-temps":
            continue
        if not sep or value in _RUSTC_BOOL_TRUE:
            enabled = True
        elif value in _RUSTC_BOOL_FALSE:
            enabled = False
    return enabled


def _cleanup_temps_dir(
    temps_dir: pathlib.Path, *, recursive: bool = False
) -> None:
    """Removes a rustc -Ztemps-dir directory if it exists.

    When recursive is False, only an empty directory is removed; missing
    directories (such as on remote RBE builds where rustc only created the
    directory on the worker) and non-empty directories (such as when
    `-C save-temps` intentionally retains intermediate files) are left alone.
    When recursive is True, leftover files inside the directory are removed too.
    """
    if recursive:
        try:
            shutil.rmtree(temps_dir)
        except FileNotFoundError:
            pass
        return
    try:
        temps_dir.rmdir()
    except OSError as e:
        if e.errno not in (errno.ENOENT, errno.ENOTEMPTY, errno.EEXIST):
            raise


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        formatter_class=argparse.RawDescriptionHelpFormatter,
        description=(
            "Verify rustc-emitted depfile sources against BUILD.gn declarations\n"
            "and optionally merge persistent linker dependencies from a linker\n"
            "--dependency-file into the depfile (removing the linker depfile)\n"
            "and remove an empty rustc -Ztemps-dir directory.\n\n"
            "Verification runs against the pre-merge rustc depfile. When\n"
            "--link-depfile is given, ephemeral rustc .rcgu.o objects, linker\n"
            "inputs that no longer exist on disk (such as temporary version\n"
            "scripts), and inputs already recorded in --depfile are omitted."
        ),
    )
    parser.add_argument(
        "--label",
        default=None,
        help="GN target label being checked (required unless --cleanup-temps-on-failure is set).",
    )
    parser.add_argument(
        "--depfile",
        default=None,
        type=pathlib.Path,
        help=(
            "Path to the rustc-emitted depfile to verify and finalize "
            "(required unless --cleanup-temps-on-failure is set)."
        ),
    )
    parser.add_argument(
        "--ignore-prefix",
        action="append",
        default=[],
        help="Path prefix of files to ignore during source verification (may be repeated).",
    )
    parser.add_argument(
        "--ignore-rspfile",
        action="append",
        type=pathlib.Path,
        default=[],
        help="Response file listing exact paths to ignore during verification (may be repeated).",
    )
    parser.add_argument(
        "--sources-file",
        type=pathlib.Path,
        default=None,
        help="Path to file listing expected source file names.",
    )
    parser.add_argument(
        "--link-depfile",
        type=pathlib.Path,
        default=None,
        help="Optional linker-generated depfile to merge into --depfile and remove.",
    )
    parser.add_argument(
        "--source-root",
        default=None,
        help=(
            "Optional checkout root directory. Absolute linker dependency paths "
            "under this directory or the current working directory are rewritten "
            "relative to the current working directory."
        ),
    )
    temps_group = parser.add_mutually_exclusive_group()
    temps_group.add_argument(
        "--cleanup-temps-dir",
        type=pathlib.Path,
        default=None,
        help=(
            "Optional rustc -Ztemps-dir directory to remove if empty after "
            "finalization."
        ),
    )
    temps_group.add_argument(
        "--cleanup-temps-on-failure",
        type=pathlib.Path,
        default=None,
        help=(
            "Failure-only mode: recursively remove this rustc -Ztemps-dir "
            "directory unless the positional rustflags after `--` enable "
            "`-C save-temps`, then exit 0 without depfile finalization."
        ),
    )
    parser.add_argument(
        "expected_sources",
        nargs="*",
        help=(
            "Paths to the expected list of source files, or rustflags after "
            "`--` with --cleanup-temps-on-failure."
        ),
    )
    args = parser.parse_args(argv)

    if args.cleanup_temps_on_failure is not None:
        if not _rustflags_enable_save_temps(args.expected_sources):
            _cleanup_temps_dir(args.cleanup_temps_on_failure, recursive=True)
        return 0

    if args.label is None or args.depfile is None:
        parser.error(
            "--label and --depfile are required unless --cleanup-temps-on-failure is set"
        )

    try:
        label_or_arg_exempt = any(
            args.label.startswith(prefix) for prefix in _EXEMPTION_PREFIXES
        ) or _has_skip_sentinel(args.expected_sources)
        file_sources = (
            tuple(args.sources_file.read_text(encoding="utf-8").splitlines())
            if not label_or_arg_exempt and args.sources_file is not None
            else ()
        )
        verify_exempt = label_or_arg_exempt or _has_skip_sentinel(file_sources)

        if verify_exempt and args.link_depfile is None:
            return 0

        depfile_text = args.depfile.read_text(
            encoding="utf-8", errors="surrogateescape"
        )
        depfile_rules = _parse_depfile_rules(
            depfile_text,
            stop_after_first_non_phony=(args.link_depfile is None),
        )

        if not verify_exempt:
            verify_rc = _verify_sources(
                label=args.label,
                depfile_path=args.depfile,
                depfile_rules=depfile_rules,
                expected_sources=(*args.expected_sources, *file_sources),
                ignore_prefixes=args.ignore_prefix,
                ignore_rspfiles=args.ignore_rspfile,
            )
            if verify_rc != 0:
                return verify_rc

        if args.link_depfile is not None:
            link_depfile_text = args.link_depfile.read_text(
                encoding="utf-8", errors="surrogateescape"
            )
            merged = _merge_link_depfile_text(
                depfile_text,
                link_depfile_text,
                depfile_rules=depfile_rules,
                source_root=args.source_root,
            )
            if merged != depfile_text:
                args.depfile.write_text(
                    merged, encoding="utf-8", errors="surrogateescape"
                )
            args.link_depfile.unlink()

        return 0
    finally:
        if args.cleanup_temps_dir is not None:
            _cleanup_temps_dir(args.cleanup_temps_dir)


if __name__ == "__main__":
    sys.exit(main())
