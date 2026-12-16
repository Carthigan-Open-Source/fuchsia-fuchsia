#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Standalone Markdown documentation generator for `fx` subcommands."""

import contextlib
import dataclasses
import gzip
import os
import pathlib
import re
import sys
import tarfile
import tempfile
from collections.abc import Collection, Sequence
from typing import TextIO

sys.dont_write_bytecode = True

_SCRIPT_DIR = pathlib.Path(__file__).absolute().parent
if _SCRIPT_DIR.is_dir() and str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

import metadata  # noqa: E402
import registry  # noqa: E402

HELPDOC_USAGE = """\
usage: fx helpdoc [OPTIONS] OUTPUT_PATH

Create markdown documentation for fx and its subcommands, based on
the same metadata that is used to create the output of `fx help`

    --vendor                  create docs for subcommands in //vendor/*/scripts/devshell.
                                If specified, only vendor docs are documented. There's
                                no way to generate docs for vendor and non-vendor at the
                                same time.
    --toc-prefix URL_PREFIX   use URL_PREFIX instead of "/reference/tools/fx"
                                as an URL prefix in generated _toc.yaml files.
    --escape-jinja            escape jinja tags in fx help text to avoid
                                parsing errors in fuchsia.dev.
    --no-deprecated           do not create docs for deprecated subcommands
    --no-contrib              do not create docs for contrib scripts in //tools/devshell/contrib/*
    --archive                 creates a compressed archive at OUTPUT_PATH.
                                If specified, output will be compressed
                                and OUTPUT_PATH must end with .tgz or .tar.gz.
                                This must be the last option specified before the OUTPUT_PATH
    --depfile DEPFILENAME     creates a depfile for helpdoc generation. Must be run with archive
"""

_CATEGORY_DIR_SEP_RE = re.compile(r"[, .]+")
_MAIN_TABLE_HEADER = (
    "Command | Category | Description\n------- | -------- | -----------\n"
)


@dataclasses.dataclass(frozen=True)
class HelpdocOptions:
    """Parsed CLI options for `fx helpdoc`."""

    output_path: str
    show_vendor: bool = False
    show_contrib: bool = True
    show_deprecated: bool = True
    escape_jinja: bool = False
    archive_output: bool = False
    toc_prefix: str = "/reference/tools/fx"
    depfile: str | None = None


def _is_stderr_tty(stderr: TextIO) -> bool:
    try:
        return stderr.isatty()
    except (AttributeError, OSError, ValueError):
        return False


def _fx_error(msg: str, stderr: TextIO) -> None:
    if _is_stderr_tty(stderr):
        print(f"\033[1;31mERROR:\033[0m {msg}", file=stderr)
    else:
        print(f"ERROR: {msg}", file=stderr)


def _print_help(stdout: TextIO) -> None:
    stdout.write(HELPDOC_USAGE)
    stdout.write("\nFor global options, try `fx help`.\n")


def _escape_md_summary(summary: str) -> str:
    return summary.replace("_", "\\_").replace("*", "\\*").replace("|", "\\|")


def _escape_jinja_text(text: str) -> str:
    # Mix jinja escaping with html escaping to avoid fuchsia.dev parser errors
    # inside fenced code blocks (matches legacy tools/devshell/helpdoc).
    return text.replace("{%", "{{ '{&ZeroWidthSpace;%' }}")


def _normalize_category_dir(category: str) -> str:
    return _CATEGORY_DIR_SEP_RE.sub("_", category).lower()


def _escape_depfile_path(path_str: str) -> str:
    return path_str.replace("\\", "\\\\").replace(" ", "\\ ")


def _default_fuchsia_dir() -> pathlib.Path:
    env_dir = os.environ.get("FUCHSIA_DIR")
    if env_dir:
        return pathlib.Path(env_dir).resolve()
    return pathlib.Path(__file__).resolve().parent.parent.parent.parent


def _parse_args(
    args: Sequence[str], *, stdout: TextIO, stderr: TextIO
) -> tuple[HelpdocOptions | None, int]:
    show_vendor = False
    show_contrib = True
    show_deprecated = True
    escape_jinja = False
    archive_output = False
    toc_prefix = "/reference/tools/fx"
    depfile: str | None = None

    idx = 0
    while idx < len(args):
        arg = args[idx]
        if arg == "--vendor":
            show_vendor = True
            idx += 1
        elif arg == "--toc-prefix":
            if idx + 1 >= len(args):
                _fx_error("Invalid syntax", stderr)
                _print_help(stdout)
                return (None, 1)
            toc_prefix = args[idx + 1]
            idx += 2
        elif arg == "--depfile":
            if idx + 1 >= len(args):
                _fx_error("Invalid syntax", stderr)
                _print_help(stdout)
                return (None, 1)
            depfile = args[idx + 1]
            idx += 2
        elif arg == "--no-deprecated":
            show_deprecated = False
            idx += 1
        elif arg == "--escape-jinja":
            escape_jinja = True
            idx += 1
        elif arg == "--no-contrib":
            show_contrib = False
            idx += 1
        elif arg == "--archive":
            archive_output = True
            idx += 1
        elif arg in ("-h", "--help"):
            _print_help(stdout)
            return (None, 0)
        elif arg.startswith("-"):
            _fx_error(f"Unknown argument {arg}", stderr)
            _print_help(stdout)
            return (None, 1)
        else:
            break

    remaining = args[idx:]
    if len(remaining) != 1:
        _fx_error("No output path specified", stderr)
        _print_help(stdout)
        return (None, 1)

    output_path = remaining[0]
    if archive_output and not output_path.endswith((".tgz", ".tar.gz")):
        _fx_error(
            "OUTPUT_PATH must end with .tgz or .tar.gz if the archive flag is "
            f"specified: {output_path}",
            stderr,
        )
        _print_help(stdout)
        return (None, 1)

    if depfile is not None and not archive_output:
        _fx_error(
            "depfile currently not supported without archive_output", stderr
        )
        _print_help(stdout)
        return (None, 1)

    return (
        HelpdocOptions(
            output_path=output_path,
            show_vendor=show_vendor,
            show_contrib=show_contrib,
            show_deprecated=show_deprecated,
            escape_jinja=escape_jinja,
            archive_output=archive_output,
            toc_prefix=toc_prefix,
            depfile=depfile,
        ),
        0,
    )


def _get_category_title(category: str, vendor: str | None) -> str:
    if vendor is not None:
        return f"{category} fx subcommands for {vendor}"
    return f"{category} fx subcommands"


class _HelpdocGenerator:
    """Stateful generator producing fx markdown documentation and optional depfile."""

    def __init__(
        self,
        fuchsia_dir: pathlib.Path,
        base_out: pathlib.Path,
        options: HelpdocOptions,
        *,
        stdout: TextIO,
    ) -> None:
        self._fuchsia_dir = fuchsia_dir
        self._base_out = base_out
        self._options = options
        self._stdout = stdout
        self._categories: set[str] = set()
        self._initialized_categories: set[str] = set()
        self._dep_paths: set[pathlib.Path] = set()

    @property
    def dep_paths(self) -> Collection[pathlib.Path]:
        return frozenset(self._dep_paths)

    def _record_dep(self, path: pathlib.Path) -> None:
        if self._options.depfile is not None and path.is_file():
            self._dep_paths.add(path)

    def _maybe_add_category(self, category: str, vendor: str | None) -> str:
        norm_cat = _normalize_category_dir(category)
        cat_dir = self._base_out / norm_cat
        cat_dir.mkdir(parents=True, exist_ok=True)
        toc_path = cat_dir / "_toc.yaml"
        cat_readme = cat_dir / "README.md"
        if norm_cat not in self._initialized_categories:
            toc_path.write_text("toc:\n", encoding="utf-8")
            cat_readme.write_text(
                f"# {_get_category_title(category, vendor)}\n\n"
                "Command | Description\n"
                "------- | -----------\n",
                encoding="utf-8",
            )
            self._initialized_categories.add(norm_cat)
        return norm_cat

    def _emit_command_doc(
        self,
        *,
        cmd_name: str,
        category: str,
        deprecated: bool,
        escaped_summary: str,
        rel_path: str,
        help_body: str,
        vendor: str | None,
    ) -> None:
        resolved_cat = category if category else "Other"
        if deprecated and not self._options.show_deprecated:
            return

        norm_cat = self._maybe_add_category(resolved_cat, vendor)
        self._categories.add(resolved_cat)

        deprecated_str = "DEPRECATED! " if deprecated else ""
        summary = f"{deprecated_str}{escaped_summary}"
        cmd_url = f"cmd/{cmd_name}.md"
        cat_url = f"{norm_cat}/README.md"

        rendered_help = (
            _escape_jinja_text(help_body)
            if self._options.escape_jinja
            else help_body
        )
        if rendered_help and not rendered_help.endswith("\n"):
            rendered_help += "\n"

        title = (
            f"# {deprecated_str}fx vendor {vendor} {cmd_name}"
            if vendor is not None
            else f"# {deprecated_str}fx {cmd_name}"
        )
        md_parts = [
            f"{title}\n\n",
            f"{summary}\n\n",
            "~~~~none\n",
            rendered_help,
            "\n~~~~\n",
        ]
        if vendor is None:
            md_parts.append(
                f"\n[{cmd_name} source code](https://cs.opensource.google/fuchsia/fuchsia/+/main:{rel_path})\n"
            )
        (self._base_out / cmd_url).write_text(
            "".join(md_parts), encoding="utf-8"
        )

        with (self._base_out / norm_cat / "README.md").open(
            "a", encoding="utf-8"
        ) as f:
            f.write(f"[{cmd_name}](../{cmd_url}) | {summary}\n")

        with (self._base_out / "index.md").open("a", encoding="utf-8") as f:
            f.write(
                f"[{cmd_name}]({cmd_url}) | [{resolved_cat}]({cat_url}) | {summary}\n"
            )

        with (self._base_out / norm_cat / "_toc.yaml").open(
            "a", encoding="utf-8"
        ) as f:
            f.write(
                f'- title: "{deprecated_str}{cmd_name}"\n'
                f"  path: {self._options.toc_prefix}/{cmd_url}\n"
            )

    def _emit_registered_entry(
        self, entry: registry.RegistryEntry, vendor: str | None
    ) -> None:
        category = metadata.normalize_category_name(
            entry.category, default="Other"
        )
        escaped_summary = _escape_md_summary(entry.summary)
        extracted_help: str | None
        if entry.is_script and entry.script:
            rel_path = entry.script.removeprefix("@//").removeprefix("//")
            script_abs = self._fuchsia_dir / rel_path
            self._record_dep(script_abs)
            extracted_help = (
                metadata.extract_command_help_text(
                    script_abs, fallback_no_help=False
                )
                if script_abs.is_file()
                else None
            )
        else:
            clean_target = (
                (entry.target or "").removeprefix("@//").removeprefix("//")
            )
            pkg_dir = clean_target.split(":", 1)[0]
            rel_path = f"{pkg_dir}/BUILD.bazel"
            extracted_help = None

        help_body = (
            extracted_help
            if extracted_help is not None
            else (
                f"usage: fx vendor {vendor} {entry.name} [--help]\n"
                if vendor is not None
                else f"usage: fx {entry.name} [--help]\n"
            )
        )

        self._emit_command_doc(
            cmd_name=entry.name,
            category=category,
            deprecated=entry.deprecated,
            escaped_summary=escaped_summary,
            rel_path=rel_path,
            help_body=help_body,
            vendor=vendor,
        )

    def _emit_legacy_file(
        self, legacy_path: pathlib.Path, vendor: str | None
    ) -> None:
        print(f"Processing {legacy_path.name}", file=self._stdout)
        cmd_name = legacy_path.name.removesuffix(".fx")
        (
            raw_summary,
            parsed_cat,
            is_deprecated,
        ) = metadata.parse_legacy_help_metadata(legacy_path)
        category = parsed_cat if parsed_cat is not None else "Other"
        escaped_summary = _escape_md_summary(
            raw_summary if raw_summary is not None else ""
        )
        rel_path = pathlib.PurePosixPath(
            os.path.relpath(str(legacy_path), str(self._fuchsia_dir))
        ).as_posix()
        help_body = metadata.extract_command_help_text(
            legacy_path, fallback_no_help=True
        )
        self._emit_command_doc(
            cmd_name=cmd_name,
            category=category,
            deprecated=is_deprecated,
            escaped_summary=escaped_summary,
            rel_path=rel_path,
            help_body=help_body,
            vendor=vendor,
        )

    def _emit_builtin_doc(self, spec: metadata.BuiltinDocSpec) -> None:
        print(f"Processing {spec.name}", file=self._stdout)
        category = metadata.normalize_category_name(
            spec.category, default="Other"
        )
        escaped_summary = _escape_md_summary(spec.summary)
        help_body = (
            spec.help_text
            if spec.help_text
            else f"usage: fx {spec.name} [--help]\n"
        )
        self._emit_command_doc(
            cmd_name=spec.name,
            category=category,
            deprecated=False,
            escaped_summary=escaped_summary,
            rel_path=spec.source_relpath,
            help_body=help_body,
            vendor=None,
        )

    def _handle_directory(
        self, directory: pathlib.Path, section: str, vendor: str | None
    ) -> None:
        reg_skip_names: set[str] = set()
        reg_skip_scripts: set[pathlib.Path] = set()
        reg_rows: dict[str, registry.RegistryEntry] = {}
        legacy_files: dict[str, pathlib.Path] = {}
        builtin_rows: dict[str, metadata.BuiltinDocSpec] = {}
        all_names: set[str] = set()

        reg_file = (
            self._fuchsia_dir
            / "vendor"
            / vendor
            / "scripts"
            / "devshell"
            / "fx_host_tools.json"
            if vendor is not None
            else self._fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        )
        if reg_file.is_file():
            self._record_dep(reg_file)
            source_label = f"vendor/{vendor}" if vendor is not None else "core"
            reg_entries = registry.load_registry_file(
                reg_file, source_label=source_label
            )
            for entry in reg_entries.values():
                reg_skip_names.add(entry.name)
                if entry.is_script and entry.script:
                    clean_script = entry.script.removeprefix(
                        "@//"
                    ).removeprefix("//")
                    script_abs = self._fuchsia_dir / clean_script
                    reg_skip_scripts.add(script_abs)
                    with contextlib.suppress(OSError):
                        reg_skip_scripts.add(script_abs.resolve())
                if section == "contrib" and not entry.contrib:
                    continue
                if section == "main" and entry.contrib:
                    continue
                if (
                    section == "vendor"
                    and not self._options.show_contrib
                    and entry.contrib
                ):
                    continue
                reg_rows[entry.name] = entry
                all_names.add(entry.name)

        if directory.is_dir():
            dir_entries: list[pathlib.Path]
            try:
                dir_entries = sorted(directory.iterdir(), key=lambda p: p.name)
            except OSError:
                dir_entries = []
            for entry_path in dir_entries:
                try:
                    if not entry_path.is_file():
                        continue
                except OSError:
                    continue
                self._record_dep(entry_path)
                is_fx_meta = entry_path.name.endswith(".fx")
                if not (is_fx_meta or os.access(entry_path, os.X_OK)):
                    continue
                base_cmd = entry_path.name.removesuffix(".fx")
                if not base_cmd:
                    continue
                if base_cmd in reg_skip_names or entry_path in reg_skip_scripts:
                    continue
                with contextlib.suppress(OSError):
                    if entry_path.resolve() in reg_skip_scripts:
                        continue
                if base_cmd not in legacy_files or is_fx_meta:
                    legacy_files[base_cmd] = entry_path
                    all_names.add(base_cmd)

        if section == "main":
            for spec in metadata.BUILTIN_DOCS.values():
                if (
                    spec.name not in reg_skip_names
                    and spec.name not in legacy_files
                ):
                    builtin_rows[spec.name] = spec
                    all_names.add(spec.name)

        for cmd_name in sorted(all_names):
            if cmd_name in reg_rows:
                self._emit_registered_entry(reg_rows[cmd_name], vendor)
            elif cmd_name in legacy_files:
                self._emit_legacy_file(legacy_files[cmd_name], vendor)
            elif cmd_name in builtin_rows:
                self._emit_builtin_doc(builtin_rows[cmd_name])

    def _create_main_toc(self) -> None:
        lines = [
            "toc:\n",
            "- title: Overview\n",
            f"  path: {self._options.toc_prefix}/index.md\n",
            "- title: fx command\n",
            f"  path: {self._options.toc_prefix}/fx.md\n",
        ]
        for category in sorted(self._categories):
            print(f"Processing category {category}", file=self._stdout)
            norm_cat = _normalize_category_dir(category)
            (self._base_out / norm_cat).mkdir(parents=True, exist_ok=True)
            lines.append(f'- title: "{category} commands"\n')
            lines.append(
                f"  path: {self._options.toc_prefix}/{norm_cat}/README.md\n"
            )
            lines.append("  section:\n")
            lines.append(
                f"  - include: {self._options.toc_prefix}/{norm_cat}/_toc.yaml\n"
            )
        (self._base_out / "_toc.yaml").write_text(
            "".join(lines), encoding="utf-8"
        )

    def generate(self) -> None:
        for rel_runtime in (
            "tools/devshell/helpdoc",
            "tools/devshell/fx_cli/helpdoc.py",
            "tools/devshell/fx_cli/metadata.py",
            "tools/devshell/fx_cli/registry.py",
            "tools/devshell/lib/fx-optional-features.sh",
        ):
            self._record_dep(self._fuchsia_dir / rel_runtime)

        (self._base_out / "cmd").mkdir(parents=True, exist_ok=True)

        (self._base_out / "index.md").write_text(
            "# fx - Fuchsia development commands\n"
            "\n"
            "`fx` is the entry-point for a set of subcommands that make many tasks related to Fuchsia development easier.\n"
            "\n"
            "It contains a large number of subcommands. Run `fx help` to see all the available subcommands.\n"
            "If you use bash or zsh as a shell, source `scripts/fx-env.sh`  \n"
            "to get some auto-completion.\n"
            "\n"
            "Also see the [global options and flags](fx.md) that affect all subcommands.\n"
            "\n"
            "# fx subcommands\n",
            encoding="utf-8",
        )

        redacted_help = metadata.format_redacted_fx_help(self._fuchsia_dir)
        (self._base_out / "fx.md").write_text(
            "## fx command\n"
            "\n"
            "For help with specific subcommands, see [Overview page](index.md).\n"
            "\n"
            "```none\n"
            f"{redacted_help}"
            "```\n"
            "\n"
            "[fx source code](https://cs.opensource.google/fuchsia/fuchsia/+/main:scripts/fx)\n",
            encoding="utf-8",
        )

        if self._options.show_vendor:
            vendor_root = self._fuchsia_dir / "vendor"
            if vendor_root.is_dir():
                vendor_dirs: Sequence[pathlib.Path]
                try:
                    vendor_dirs = tuple(
                        sorted(vendor_root.iterdir(), key=lambda p: p.name)
                    )
                except OSError:
                    vendor_dirs = ()
                for vendor_dir in vendor_dirs:
                    devshell_dir = vendor_dir / "scripts" / "devshell"
                    if vendor_dir.is_dir() and devshell_dir.is_dir():
                        vendor_name = vendor_dir.name
                        with (self._base_out / "index.md").open(
                            "a", encoding="utf-8"
                        ) as f:
                            f.write(
                                f"\n## {vendor_name} subcommands\n\n"
                                f"{_MAIN_TABLE_HEADER}"
                            )
                        self._handle_directory(
                            devshell_dir, "vendor", vendor_name
                        )
        else:
            with (self._base_out / "index.md").open("a", encoding="utf-8") as f:
                f.write(
                    "\n## Main subcommands\n\n"
                    "Subcommands that are part of the [fx workflow](/docs/development/build/fx.md).\n\n"
                    f"{_MAIN_TABLE_HEADER}"
                )
            self._handle_directory(
                self._fuchsia_dir / "tools" / "devshell", "main", None
            )
            contrib_dir = self._fuchsia_dir / "tools" / "devshell" / "contrib"
            if self._options.show_contrib and contrib_dir.is_dir():
                with (self._base_out / "index.md").open(
                    "a", encoding="utf-8"
                ) as f:
                    f.write(
                        "\n## Contrib subcommands\n\n"
                        "Subcommands that have been contributed by project members that have other levels of support, ownership, or both.\n"
                        "The [OWNERS file](https://cs.opensource.google/fuchsia/fuchsia/+/main:tools/devshell/contrib/OWNERS) in the\n"
                        "contrib directory provides a pointer to the member that supports each script.\n\n"
                        f"{_MAIN_TABLE_HEADER}"
                    )
                self._handle_directory(contrib_dir, "contrib", None)

        self._create_main_toc()


def _normalize_tarinfo(tarinfo: tarfile.TarInfo) -> tarfile.TarInfo:
    """Normalize TarInfo metadata so generated archives are deterministic."""
    tarinfo.uid = 0
    tarinfo.gid = 0
    tarinfo.mtime = 0
    tarinfo.uname = ""
    tarinfo.gname = ""
    tarinfo.mode = 0o755 if tarinfo.isdir() else 0o644
    tarinfo.pax_headers = {}
    return tarinfo


def _write_tar_archive(
    temp_root: pathlib.Path, archive_path: pathlib.Path, stdout: TextIO
) -> None:
    archive_path.parent.mkdir(parents=True, exist_ok=True)
    helpdoc_root = temp_root / "helpdoc"
    paths_to_add: list[pathlib.Path] = [helpdoc_root]
    for root_str, dirnames, filenames in os.walk(helpdoc_root):
        dirnames.sort()
        filenames.sort()
        root_path = pathlib.Path(root_str)
        for dirname in dirnames:
            paths_to_add.append(root_path / dirname)
        for filename in filenames:
            paths_to_add.append(root_path / filename)

    tmp_fd, tmp_name = tempfile.mkstemp(
        prefix=f".{archive_path.name}.",
        suffix=".tmp",
        dir=archive_path.parent,
    )
    tmp_path = pathlib.Path(tmp_name)
    printed_arcnames: list[str] = ["./"]
    try:
        with os.fdopen(tmp_fd, "wb") as raw_f:
            with gzip.GzipFile(
                filename="", mode="wb", fileobj=raw_f, mtime=0
            ) as gz_f:
                with tarfile.open(fileobj=gz_f, mode="w") as tar:
                    tar.add(
                        temp_root,
                        arcname="./",
                        recursive=False,
                        filter=_normalize_tarinfo,
                    )
                    for item in paths_to_add:
                        rel = item.relative_to(temp_root).as_posix()
                        arcname = f"./{rel}"
                        tar.add(
                            item,
                            arcname=arcname,
                            recursive=False,
                            filter=_normalize_tarinfo,
                        )
                        printed_arcnames.append(arcname)
        os.replace(tmp_path, archive_path)
    except BaseException:
        with contextlib.suppress(OSError):
            tmp_path.unlink()
        raise

    for arcname in printed_arcnames:
        print(arcname, file=stdout)


def _write_depfile(
    depfile_path: pathlib.Path,
    archive_target: str,
    fuchsia_dir: pathlib.Path,
    dep_paths: Collection[pathlib.Path],
    cwd: pathlib.Path,
) -> None:
    resolved_fdir = fuchsia_dir.resolve()
    resolved_cwd = cwd.resolve()
    rel_deps: set[str] = set()
    for dep in dep_paths:
        if not dep.is_file():
            continue
        try:
            rel_from_fdir = dep.relative_to(fuchsia_dir)
            canonical_dep = resolved_fdir / rel_from_fdir
        except ValueError:
            canonical_dep = dep.resolve()
        rel_str = pathlib.PurePosixPath(
            os.path.relpath(str(canonical_dep), str(resolved_cwd))
        ).as_posix()
        rel_deps.add(rel_str)

    depfile_path.parent.mkdir(parents=True, exist_ok=True)
    escaped_target = _escape_depfile_path(archive_target)
    if rel_deps:
        deps_str = " ".join(_escape_depfile_path(p) for p in sorted(rel_deps))
        content = f"{escaped_target}: {deps_str}\n"
    else:
        content = f"{escaped_target}:\n"
    depfile_path.write_text(content, encoding="utf-8")


def main(
    argv: Sequence[str] | None = None,
    *,
    fuchsia_dir: pathlib.Path | None = None,
    cwd: pathlib.Path | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Run `fx helpdoc` and return an exit status."""
    args = sys.argv[1:] if argv is None else argv
    out = sys.stdout if stdout is None else stdout
    err = sys.stderr if stderr is None else stderr

    options, parse_rc = _parse_args(args, stdout=out, stderr=err)
    if options is None:
        return parse_rc

    resolved_fdir = (
        fuchsia_dir if fuchsia_dir is not None else _default_fuchsia_dir()
    )
    effective_cwd = pathlib.Path.cwd() if cwd is None else cwd

    try:
        if options.archive_output:
            with tempfile.TemporaryDirectory() as tmp_dir_str:
                tmp_root = pathlib.Path(tmp_dir_str)
                base_out = tmp_root / "helpdoc"
                base_out.mkdir(parents=True, exist_ok=True)
                generator = _HelpdocGenerator(
                    resolved_fdir, base_out, options, stdout=out
                )
                generator.generate()
                archive_path = pathlib.Path(options.output_path)
                if not archive_path.is_absolute():
                    archive_path = effective_cwd / archive_path
                _write_tar_archive(tmp_root, archive_path, out)
                if options.depfile is not None:
                    depfile_path = pathlib.Path(options.depfile)
                    if not depfile_path.is_absolute():
                        depfile_path = effective_cwd / depfile_path
                    _write_depfile(
                        depfile_path,
                        options.output_path,
                        resolved_fdir,
                        generator.dep_paths,
                        effective_cwd,
                    )
            return 0

        base_out = pathlib.Path(options.output_path)
        if not base_out.is_absolute():
            base_out = effective_cwd / base_out
        base_out.mkdir(parents=True, exist_ok=True)
        generator = _HelpdocGenerator(
            resolved_fdir, base_out, options, stdout=out
        )
        generator.generate()
        return 0
    except registry.RegistryError as exc:
        print(f"ERROR: {exc}", file=err)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
