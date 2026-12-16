#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests and parity checks for fx Bash and Zsh shell completions."""

import ast
import dataclasses
import json
import os
import pathlib
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Mapping, Sequence

_BASH_ALLOWED_EXTRA_VARS = frozenset(
    {
        "BASH_REMATCH",
        "COMPREPLY",
        "COMP_CWORD",
        "COMP_WORDS",
    }
)


@dataclasses.dataclass(frozen=True)
class _BashCompletionResult:
    replies: tuple[str, ...]
    leaked_vars: frozenset[str]
    leaked_funcs: frozenset[str]
    stderr: str


def _locate_repo_file(rel_path: str) -> pathlib.Path | None:
    runfiles_dir = os.environ.get("RUNFILES_DIR")
    if runfiles_dir:
        rf_root = pathlib.Path(runfiles_dir)
        for candidate in (
            rf_root / "_main" / rel_path,
            rf_root / rel_path,
        ):
            if candidate.is_file():
                return candidate
    abs_file = pathlib.Path(__file__).absolute()
    for base_file in (abs_file, abs_file.resolve()):
        for parent in base_file.parents:
            candidate = parent / rel_path
            if candidate.is_file():
                return candidate
    env_fdir = os.environ.get("FUCHSIA_DIR")
    if env_fdir:
        candidate = pathlib.Path(env_fdir) / rel_path
        if candidate.is_file():
            return candidate
    return None


def _locate_repo_dir(rel_path: str) -> pathlib.Path | None:
    runfiles_dir = os.environ.get("RUNFILES_DIR")
    if runfiles_dir:
        rf_root = pathlib.Path(runfiles_dir)
        for candidate in (
            rf_root / "_main" / rel_path,
            rf_root / rel_path,
        ):
            if candidate.is_dir():
                return candidate
    abs_file = pathlib.Path(__file__).absolute()
    for base_file in (abs_file, abs_file.resolve()):
        for parent in base_file.parents:
            candidate = parent / rel_path
            if candidate.is_dir():
                return candidate
    env_fdir = os.environ.get("FUCHSIA_DIR")
    if env_fdir:
        candidate = pathlib.Path(env_fdir) / rel_path
        if candidate.is_dir():
            return candidate
    return None


def _require_repo_file(rel_path: str) -> pathlib.Path:
    found = _locate_repo_file(rel_path)
    if found is None:
        raise FileNotFoundError(f"Could not locate required file: {rel_path}")
    return found


def _locate_real_builtins_files() -> tuple[tuple[str, pathlib.Path], ...]:
    """Return (rel_under_fx_cli, path) pairs for real fx_builtins/*.py files."""
    files: list[tuple[str, pathlib.Path]] = []
    pkg_dir = _locate_repo_dir("tools/devshell/fx_cli/fx_builtins")
    if pkg_dir is not None:
        for path in sorted(pkg_dir.glob("*.py")):
            if path.is_file() and not path.name.endswith("_test.py"):
                files.append((f"fx_builtins/{path.name}", path))
    return tuple(files)


def _write_file(
    path: pathlib.Path, content: str, executable: bool = False
) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    if executable:
        path.chmod(
            path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH
        )


def _write_bytes(
    path: pathlib.Path, content: bytes, executable: bool = False
) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(content)
    if executable:
        path.chmod(
            path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH
        )


def _python_launcher() -> str:
    """Return a python3 binary usable when PATH is restricted or PYTHONHOME is unset."""
    sys_py = shutil.which("python3")
    if sys_py:
        return sys_py
    py_path = pathlib.Path(sys.executable).absolute()
    launcher = py_path.parent / "python3"
    if py_path.name.endswith("-real") and launcher.is_file():
        return str(launcher)
    return sys.executable


def _locate_jq_bin() -> str | None:
    """Locate jq from Bazel runfiles (//build/prebuilt/third_party/jq) or PATH."""
    roots: list[pathlib.Path] = []
    runfiles_dir = os.environ.get("RUNFILES_DIR")
    if runfiles_dir:
        rf_root = pathlib.Path(runfiles_dir)
        roots.extend((rf_root / "_main", rf_root))
    abs_file = pathlib.Path(__file__).absolute()
    for base_file in (abs_file, abs_file.resolve()):
        roots.extend(base_file.parents)
    for base in roots:
        jq_pkg = base.joinpath("build", "prebuilt", "third_party", "jq")
        if jq_pkg.is_dir():
            for candidate in sorted(jq_pkg.rglob("jq")):
                if candidate.is_file() and os.access(candidate, os.X_OK):
                    return str(candidate)
    return shutil.which("jq")


def _require_jq_bin() -> str:
    jq_bin = _locate_jq_bin()
    if jq_bin is None:
        raise AssertionError(
            "Could not locate jq via //build/prebuilt/third_party/jq runfiles or PATH"
        )
    return jq_bin


def _parse_delimited_pairs(lines: Sequence[str], sep: str) -> dict[str, str]:
    """Parse `key<sep>value` lines into a dict using str.partition."""
    return {
        k: v for line in lines if line for k, _, v in (line.partition(sep),)
    }


def _create_test_path_dir(
    base_dir: pathlib.Path,
    *,
    include_jq: bool = True,
    include_python3: bool = True,
    dir_name: str | None = None,
) -> pathlib.Path:
    """Create a deterministic PATH directory for hermetic shell completion tests."""
    if dir_name is None:
        dir_name = f"test_bin_jq{int(include_jq)}_py{int(include_python3)}"
    bin_dir = base_dir / dir_name
    bin_dir.mkdir(parents=True, exist_ok=True)
    for tool in (
        "sh",
        "bash",
        "env",
        "readlink",
        "realpath",
        "comm",
        "uname",
        "dirname",
        "pwd",
        "cat",
        "awk",
        "sed",
        "tr",
        "sort",
    ):
        resolved = shutil.which(tool)
        if resolved:
            link = bin_dir / tool
            if not link.exists():
                link.symlink_to(resolved)
    if include_python3:
        py_wrapper = bin_dir / "python3"
        if not py_wrapper.exists():
            _write_file(
                py_wrapper,
                f'#!/bin/sh\nexec {shlex.quote(_python_launcher())} "$@"\n',
                executable=True,
            )
    if include_jq:
        jq_link = bin_dir / "jq"
        if not jq_link.exists():
            jq_link.symlink_to(_require_jq_bin())
    return bin_dir


def _is_builtin_decorator_func(func: ast.expr) -> bool:
    return (isinstance(func, ast.Name) and func.id == "builtin") or (
        isinstance(func, ast.Attribute) and func.attr == "builtin"
    )


def _extract_builtins_via_ast(builtins_py: pathlib.Path) -> tuple[str, ...]:
    """Parse @builtin("...") and @<mod>.builtin("...") names via Python's AST."""
    tree = ast.parse(builtins_py.read_text(encoding="utf-8"))
    names = []
    for node in ast.walk(tree):
        if not isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            continue
        for dec in node.decorator_list:
            if (
                isinstance(dec, ast.Call)
                and _is_builtin_decorator_func(dec.func)
                and dec.args
                and isinstance(dec.args[0], ast.Constant)
                and isinstance(dec.args[0].value, str)
            ):
                names.append(dec.args[0].value)
    return tuple(names)


def _extract_builtin_patterns(script_text: str) -> Mapping[str, str]:
    """Extract the four @builtin line-matcher regexes from a shell script."""
    keys = ("pat_inline", "pat_open", "pat_arg", "pat_blank_or_comment")
    patterns = {}
    for key in keys:
        match = re.search(rf"local {key}='((?:[^']|'\\'')*)'", script_text)
        if match is None:
            raise AssertionError(f"Missing pattern assignment for {key}")
        patterns[key] = match.group(1).replace("'\\''", "'")
    return patterns


def _compile_posix_ere(pattern: str) -> re.Pattern[str]:
    """Compile a POSIX ERE pattern (translating [:space:]) to a Python regex."""
    return re.compile(pattern.replace("[[:space:]]", r"[ \t\r\n\f\v]"))


def _parse_builtins_with_shell_patterns(
    builtins_py: pathlib.Path,
    patterns: Mapping[str, str],
) -> tuple[str, ...]:
    """Emulate the shell @builtin line-scanner using the extracted regexes."""
    pat_inline = _compile_posix_ere(patterns["pat_inline"])
    pat_open = _compile_posix_ere(patterns["pat_open"])
    pat_arg = _compile_posix_ere(patterns["pat_arg"])
    pat_blank_or_comment = _compile_posix_ere(patterns["pat_blank_or_comment"])

    found = []
    in_builtin = False
    for line in builtins_py.read_text(encoding="utf-8").splitlines():
        if not in_builtin and "builtin(" not in line:
            continue
        name = ""
        m_inline = pat_inline.search(line)
        if m_inline is not None:
            name = m_inline.group(2)
            in_builtin = False
        elif pat_open.search(line) is not None:
            in_builtin = True
        elif in_builtin:
            if pat_blank_or_comment.search(line) is not None:
                continue
            m_arg = pat_arg.search(line)
            if m_arg is not None:
                name = m_arg.group(1)
            in_builtin = False
        if name:
            found.append(name)
    return tuple(found)


def _extract_zsh_registry_snippets(
    zsh_fx_text: str,
) -> tuple[str, tuple[str, ...], str]:
    """Extract the embedded jq filter, python3 flags, and python3 snippet from _fx."""
    jq_match = re.search(
        r"jq -r '([^\n]+)' \"\$\{reg_file\}\"",
        zsh_fx_text,
    )
    if jq_match is None:
        raise AssertionError(
            "Could not find jq filter in scripts/zsh-completion/_fx"
        )

    py_match = re.search(
        r'"\$\{py_bin\}" ([^\n\']+) -c \'(import json, sys\n.*?)\' "\$\{reg_file\}"',
        zsh_fx_text,
        re.DOTALL,
    )
    if py_match is None:
        raise AssertionError(
            "Could not find python3 fallback snippet in scripts/zsh-completion/_fx"
        )
    return (
        jq_match.group(1),
        tuple(shlex.split(py_match.group(1))),
        py_match.group(2),
    )


def _extract_case_branch(script_text: str, branch: str) -> str:
    """Extract the body of a shell `case` branch `<branch>) ... ;;`."""
    match = re.search(
        rf"(?m)^[ \t]*{re.escape(branch)}\)[ \t]*\n(.*?)^[ \t]*;;[ \t]*$",
        script_text,
        re.DOTALL,
    )
    if match is None:
        raise AssertionError(
            f"Could not find `{branch})` case branch in script"
        )
    return match.group(1)


def _run_bash_completion(
    tree_root: pathlib.Path,
    comp_words: Sequence[str],
    comp_cword: int,
    *,
    posix: bool = False,
    extra_env: Mapping[str, str] | None = None,
    clear_build_dir_env: bool = True,
    cwd: pathlib.Path | None = None,
) -> _BashCompletionResult:
    words_literal = " ".join(shlex.quote(w) for w in comp_words)
    script = f"""
source {shlex.quote(str(tree_root / "scripts" / "fx-env.sh"))}
_before_vars="$(compgen -v | sort)"
_before_funcs="$(declare -F | awk '{{print $3}}' | sort)"
COMP_WORDS=({words_literal})
COMP_CWORD={comp_cword}
__fx
_after_vars="$(compgen -v | sort)"
_after_funcs="$(declare -F | awk '{{print $3}}' | sort)"
printf '===REPLIES===\\n'
for _item in "${{COMPREPLY[@]}}"; do
  printf '%s\\n' "${{_item}}"
done
printf '===LEAKED_VARS===\\n'
comm -13 <(printf '%s\\n' "${{_before_vars}}") <(printf '%s\\n' "${{_after_vars}}")
printf '===LEAKED_FUNCS===\\n'
comm -13 <(printf '%s\\n' "${{_before_funcs}}") <(printf '%s\\n' "${{_after_funcs}}")
"""
    if posix:
        # Process substitution <(...) is disabled in POSIX mode, so avoid comm <(...)
        # when testing bash -o posix.
        script = f"""
source {shlex.quote(str(tree_root / "scripts" / "fx-env.sh"))}
COMP_WORDS=({words_literal})
COMP_CWORD={comp_cword}
__fx
printf '===REPLIES===\\n'
for _item in "${{COMPREPLY[@]}}"; do
  printf '%s\\n' "${{_item}}"
done
printf '===LEAKED_VARS===\\n'
printf '===LEAKED_FUNCS===\\n'
"""

    base_env = {
        k: v
        for k, v in os.environ.items()
        if not (
            clear_build_dir_env and k in ("FUCHSIA_BUILD_DIR", "FUCHSIA_DIR")
        )
    }
    if extra_env is not None:
        env = base_env | dict(extra_env)
    else:
        env = base_env
    if extra_env is None or "PATH" not in extra_env:
        default_bin = _create_test_path_dir(
            tree_root.parent, include_jq=True, include_python3=True
        )
        env["PATH"] = str(default_bin)

    bash_cmd = (
        ["bash", "-o", "posix", "-c", script]
        if posix
        else ["bash", "-c", script]
    )
    proc = subprocess.run(
        bash_cmd,
        cwd=str(cwd if cwd is not None else tree_root),
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )

    sections: dict[str, list[str]] = {
        "REPLIES": [],
        "LEAKED_VARS": [],
        "LEAKED_FUNCS": [],
    }
    current: str | None = None
    for line in proc.stdout.splitlines():
        if line == "===REPLIES===":
            current = "REPLIES"
        elif line == "===LEAKED_VARS===":
            current = "LEAKED_VARS"
        elif line == "===LEAKED_FUNCS===":
            current = "LEAKED_FUNCS"
        elif current is not None:
            sections[current].append(line)

    leaked_vars = frozenset(
        v
        for v in sections["LEAKED_VARS"]
        if v
        and v not in _BASH_ALLOWED_EXTRA_VARS
        and not v.startswith("_before_")
        and not v.startswith("_after_")
        and v != "_item"
    )
    leaked_funcs = frozenset(f for f in sections["LEAKED_FUNCS"] if f)
    return _BashCompletionResult(
        replies=tuple(sections["REPLIES"]),
        leaked_vars=leaked_vars,
        leaked_funcs=leaked_funcs,
        stderr=proc.stderr,
    )


def _run_zsh_helper(
    tree_root: pathlib.Path,
    zsh_bin: str,
    helper_call: str,
    *,
    extra_env: Mapping[str, str] | None = None,
) -> tuple[str, ...]:
    """Load helper functions from _fx (without invoking final _fx) and run helper_call."""
    zsh_fx_path = tree_root / "scripts" / "zsh-completion" / "_fx"
    lines = zsh_fx_path.read_text(encoding="utf-8").splitlines()
    # Strip the trailing `_fx` auto-invocation so we can test helpers standalone.
    while lines and not lines[-1].strip():
        lines.pop()
    if lines and lines[-1].strip() == "_fx":
        lines.pop()
    helper_script = "\n".join(lines) + "\n" + helper_call + "\n"

    base_env = {
        k: v
        for k, v in os.environ.items()
        if k not in ("FUCHSIA_BUILD_DIR", "FUCHSIA_DIR")
    }
    if extra_env is not None:
        env = base_env | dict(extra_env)
    else:
        env = base_env
    if extra_env is None or "PATH" not in extra_env:
        default_bin = _create_test_path_dir(
            tree_root.parent, include_jq=True, include_python3=True
        )
        env["PATH"] = str(default_bin)

    proc = subprocess.run(
        [zsh_bin, "-f", "-c", helper_script],
        cwd=str(tree_root),
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    return tuple(line for line in proc.stdout.splitlines() if line)


class FxCompletionsTest(unittest.TestCase):
    def setUp(self) -> None:
        self._fx_env_sh = _require_repo_file("scripts/fx-env.sh")
        self._zsh_fx = _require_repo_file("scripts/zsh-completion/_fx")
        self._zsh_fx_vendor = _require_repo_file(
            "scripts/zsh-completion/_fx_vendor"
        )
        self._real_registry = _require_repo_file(
            "tools/devshell/fx_host_tools.json"
        )
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self._tmp_path = pathlib.Path(self._tmp.name)

    def _create_synthetic_tree(self) -> pathlib.Path:
        root = self._tmp_path / "fuchsia"
        root.mkdir(parents=True, exist_ok=True)
        _write_file(root / ".fx-root", "")

        # Copy real completion scripts into synthetic checkout.
        (root / "scripts" / "zsh-completion").mkdir(parents=True, exist_ok=True)
        shutil.copy2(self._fx_env_sh, root / "scripts" / "fx-env.sh")
        shutil.copy2(self._zsh_fx, root / "scripts" / "zsh-completion" / "_fx")
        shutil.copy2(
            self._zsh_fx_vendor,
            root / "scripts" / "zsh-completion" / "_fx_vendor",
        )
        _write_file(
            root / "tools" / "devshell" / "lib" / "vars.sh",
            'DEBUGINFOD_URLS=""\n',
        )

        # Decoy scripts at paths reachable if vendor "." or ".." were not rejected.
        _write_file(
            root / "scripts" / "devshell" / "decoy-parent",
            "#!/bin/bash\n### Decoy parent traversal script\n",
            executable=True,
        )
        _write_file(
            root / "vendor" / "scripts" / "devshell" / "decoy-dot",
            "#!/bin/bash\n### Decoy dot traversal script\n",
            executable=True,
        )

        # Core devshell & contrib scripts and .fx files.
        _write_file(
            root / "tools" / "devshell" / "core-exec",
            "#!/bin/bash\n### Core executable script\n",
            executable=True,
        )
        _write_file(
            root / "tools" / "devshell" / "core-meta.fx",
            "### Core fx metadata tool\n",
            executable=False,
        )
        _write_file(
            root / "tools" / "devshell" / "core-exec-meta.fx",
            "### Executable fx metadata tool\n",
            executable=True,
        )
        _write_file(
            root / "tools" / "devshell" / "not-executable",
            "### Should not be completed\n",
            executable=False,
        )
        (root / "tools" / "devshell" / "subdir").mkdir(
            parents=True, exist_ok=True
        )

        _write_file(
            root / "tools" / "devshell" / "contrib" / "contrib-exec",
            "#!/bin/bash\n### Contrib executable\n",
            executable=True,
        )
        _write_file(
            root / "tools" / "devshell" / "contrib" / "contrib-meta.fx",
            "### Contrib metadata\n",
            executable=False,
        )
        _write_file(
            root / "tools" / "devshell" / "contrib" / "dup-tool",
            "#!/bin/bash\n### Generic wrapper summary\n",
            executable=True,
        )
        _write_file(
            root / "tools" / "devshell" / "contrib" / "dup-tool.fx",
            "### Specific dup-tool metadata summary\n",
            executable=False,
        )
        _write_file(
            root / "tools" / "devshell" / "contrib" / "wrapper-only",
            "#!/bin/bash\n### Wrapper fallback summary\n",
            executable=True,
        )
        _write_file(
            root / "tools" / "devshell" / "contrib" / "wrapper-only.fx",
            "#### CATEGORY=Other\n",
            executable=False,
        )

        # Core fx_host_tools.json.
        _write_file(
            root / "tools" / "devshell" / "fx_host_tools.json",
            json.dumps(
                {
                    "core-reg-tool": {
                        "category": "Build",
                        "summary": 'Core registered tool (aka "quoted")',
                        "target": "//tools/core:core_reg_tool",
                    },
                    "core-shorthand": "//tools/core:shorthand",
                    "get-src-dir": {
                        "category": "Build",
                        "summary": 'print the Fuchsia source directory (checkout root, aka "//")',
                        "script": "//tools/devshell/host_tools/get_src_dir/get_src_dir.sh",
                    },
                    "shared-override": {
                        "category": "Other",
                        "summary": "Core registry summary",
                        "target": "//tools/core:shared_override",
                    },
                },
                indent=4,
            )
            + "\n",
        )

        # Vendor acme: scripts, .fx, contrib, and fx_host_tools.json.
        acme_ds = root / "vendor" / "acme" / "scripts" / "devshell"
        _write_file(
            acme_ds / "vendor-exec",
            "#!/bin/bash\n### Vendor executable\n",
            executable=True,
        )
        _write_file(
            acme_ds / "shared-override",
            "#!/bin/bash\n### Vendor legacy override summary\n",
            executable=True,
        )
        _write_file(
            acme_ds / "vendor-meta.fx",
            "### Vendor fx metadata\n",
            executable=False,
        )
        _write_file(
            acme_ds / "vendor-readme.txt",
            "Not a command\n",
            executable=False,
        )
        (acme_ds / "lib").mkdir(parents=True, exist_ok=True)
        _write_file(
            acme_ds / "contrib" / "vendor-contrib-exec",
            "#!/bin/bash\n### Vendor contrib exec\n",
            executable=True,
        )
        _write_file(
            acme_ds / "contrib" / "vendor-contrib-meta.fx",
            "### Vendor contrib fx\n",
            executable=False,
        )
        _write_file(
            acme_ds / "contrib" / "vendor-exec",
            "#!/bin/bash\n### Duplicate vendor contrib exec\n",
            executable=True,
        )
        _write_file(
            acme_ds / "fx_host_tools.json",
            json.dumps(
                {
                    "vendor-reg-tool": {
                        "category": "Build",
                        "summary": "Vendor registered tool",
                        "target": "//vendor/acme/tools:vendor_reg_tool",
                    },
                    "vendor-shorthand": "//vendor/acme/tools:shorthand",
                    "vendor-exec": {
                        "category": "Other",
                        "summary": "Vendor registry override",
                        "script": "//vendor/acme/scripts/devshell/vendor-exec",
                    },
                },
                indent=4,
            )
            + "\n",
        )

        # Malformed vendor registry must not break core or other vendor completions.
        broken_ds = root / "vendor" / "broken" / "scripts" / "devshell"
        _write_file(broken_ds / "fx_host_tools.json", "{invalid json")

        # Vendor directory without scripts/devshell must not be suggested.
        (root / "vendor" / "empty").mkdir(parents=True, exist_ok=True)

        # Python built-ins package covering single-line, single-quoted, kwargs, multiline, and comment.
        _write_file(
            root
            / "tools"
            / "devshell"
            / "fx_cli"
            / "fx_builtins"
            / "workspace.py",
            """
# @builtin("commented-builtin")
@builtin("get-src-dir")
def run_get_src_dir():
    return 0

@common.builtin('single-quoted-builtin')
def run_single():
    return 0

@common.builtin("help", can_handle=_can_handle_help_directly)
def run_help():
    return 0

@common.builtin(
    # Leading comment inside decorator

    "multiline-builtin",
    can_handle=_can_handle_multiline,
)
def run_multiline():
    return 0
""".lstrip(),
        )

        # Build directory with host-tools (including binary & symlink) and legacy tools/.
        build_dir = root / "out" / "test_build"
        _write_file(root / ".fx-build-dir", "  out/test_build/  \n")
        host_tool_bin = build_dir / "host-tools" / "unannotated-host-tool"
        _write_bytes(
            host_tool_bin, b"\x7fELF\x00\x01\x02binary", executable=True
        )
        (build_dir / "host-tools" / "symlink-host-tool").symlink_to(
            host_tool_bin
        )
        _write_file(
            build_dir / "host-tools" / "core-reg-tool",
            "#!/bin/bash\n",
            executable=True,
        )
        _write_file(
            build_dir / "host-tools" / "not-exec.json",
            "{}\n",
            executable=False,
        )
        (build_dir / "host-tools" / "templates").mkdir(
            parents=True, exist_ok=True
        )
        _write_file(
            build_dir / "tools" / "legacy-build-tool",
            "#!/bin/bash\n",
            executable=True,
        )
        return root

    def _create_split_builtins_tree(
        self, name: str = "split_builtins"
    ) -> tuple[pathlib.Path, set[str]]:
        split_root = self._tmp_path / name
        (split_root / "scripts" / "zsh-completion").mkdir(
            parents=True, exist_ok=True
        )
        shutil.copy2(self._fx_env_sh, split_root / "scripts" / "fx-env.sh")
        shutil.copy2(
            self._zsh_fx, split_root / "scripts" / "zsh-completion" / "_fx"
        )
        _write_file(split_root / ".fx-root", "")
        _write_file(
            split_root / "tools" / "devshell" / "lib" / "vars.sh",
            'DEBUGINFOD_URLS=""\n',
        )

        pkg_dir = split_root / "tools" / "devshell" / "fx_cli" / "fx_builtins"
        _write_file(
            pkg_dir / "__init__.py",
            "from . import common, workspace, vendor\n",
        )
        _write_file(
            pkg_dir / "common.py",
            "def builtin(name: str):\n    return lambda fn: fn\n",
        )
        # Trailing unclosed `@common.builtin(` at EOF must not bleed into next file.
        _write_file(
            pkg_dir / "a_edge.py",
            '@common.builtin("edge-ok")\ndef run_edge():\n    return 0\n\n@common.builtin(\n',
        )
        _write_file(
            pkg_dir / "b_workspace.py",
            """"module docstring must not be parsed as builtin"\n"""
            """
# @common.builtin("pkg-commented")
@my_builtin("pkg-wrong-decorator")
def not_a_builtin():
    return 0

@common.builtin("pkg-inline")
def run_pkg_inline():
    return 0

@common.builtin('pkg-single')
def run_pkg_single():
    return 0

@common.builtin(
    # Leading comment inside decorator

    "pkg-multiline",
    category="Build",
)
def run_pkg_multiline():
    return 0

@fx_builtins.common.builtin("pkg-nested")
def run_pkg_nested():
    return 0
""".lstrip(),
        )
        _write_file(
            pkg_dir / "vendor.py",
            """
@builtin("pkg-unqualified")
def run_pkg_unqualified():
    return 0

@common.builtin("pkg-inline")
def run_pkg_dup():
    return 0
""".lstrip(),
        )
        _write_file(
            pkg_dir / "vendor_test.py",
            """
@common.builtin("pkg-test-only")
def run_pkg_test_only():
    return 0
""".lstrip(),
        )

        expected_pkg_builtins = {
            "edge-ok",
            "pkg-inline",
            "pkg-single",
            "pkg-multiline",
            "pkg-nested",
            "pkg-unqualified",
        }
        return split_root, expected_pkg_builtins

    def _stage_real_checkout_tree(
        self, name: str = "real_parity"
    ) -> tuple[
        pathlib.Path,
        dict[str, str],
        tuple[tuple[str, pathlib.Path], ...],
        set[str],
    ]:
        real_registry_data = json.loads(
            self._real_registry.read_text(encoding="utf-8")
        )
        self.assertIsInstance(real_registry_data, dict)
        expected_summaries: dict[str, str] = {
            str(k): (str(v.get("summary", "")) if isinstance(v, dict) else "")
            for k, v in real_registry_data.items()
        }
        self.assertTrue(expected_summaries)

        root = self._tmp_path / name
        (root / "scripts" / "zsh-completion").mkdir(parents=True, exist_ok=True)
        shutil.copy2(self._fx_env_sh, root / "scripts" / "fx-env.sh")
        shutil.copy2(self._zsh_fx, root / "scripts" / "zsh-completion" / "_fx")
        shutil.copy2(
            self._zsh_fx_vendor,
            root / "scripts" / "zsh-completion" / "_fx_vendor",
        )
        _write_file(root / ".fx-root", "")
        _write_file(
            root / "tools" / "devshell" / "lib" / "vars.sh",
            'DEBUGINFOD_URLS=""\n',
        )
        (root / "tools" / "devshell").mkdir(parents=True, exist_ok=True)
        shutil.copy2(
            self._real_registry,
            root / "tools" / "devshell" / "fx_host_tools.json",
        )

        real_builtins_files = _locate_real_builtins_files()
        self.assertTrue(
            real_builtins_files,
            "Expected fx_builtins/*.py in runfiles/checkout",
        )
        expected_builtin_names: set[str] = set()
        for rel_under_fx_cli, src_path in real_builtins_files:
            dst_path = root / "tools" / "devshell" / "fx_cli" / rel_under_fx_cli
            dst_path.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src_path, dst_path)
            expected_builtin_names.update(_extract_builtins_via_ast(src_path))
        self.assertTrue(expected_builtin_names)
        return (
            root,
            expected_summaries,
            real_builtins_files,
            expected_builtin_names,
        )

    def test_bash_top_level_completion_and_hygiene(self) -> None:
        tree = self._create_synthetic_tree()
        res = _run_bash_completion(tree, ("fx", ""), 1)

        self.assertEqual(res.stderr, "")
        self.assertEqual(res.leaked_vars, frozenset())
        self.assertEqual(res.leaked_funcs, frozenset())
        self.assertEqual(len(res.replies), len(set(res.replies)))

        expected = {
            # Core devshell & contrib
            "core-exec",
            "core-meta",
            "core-exec-meta",
            "contrib-exec",
            "contrib-meta",
            "dup-tool",
            "wrapper-only",
            # Vendor devshell & contrib
            "vendor-exec",
            "shared-override",
            "vendor-meta",
            "vendor-contrib-exec",
            "vendor-contrib-meta",
            # Core & vendor fx_host_tools.json
            "core-reg-tool",
            "core-shorthand",
            "get-src-dir",
            "vendor-reg-tool",
            "vendor-shorthand",
            # Python built-ins
            "single-quoted-builtin",
            "help",
            "multiline-builtin",
            # Build dir host-tools & tools
            "unannotated-host-tool",
            "symlink-host-tool",
            "legacy-build-tool",
        }
        self.assertEqual(set(res.replies), expected)
        for excluded in (
            "not-executable",
            "subdir",
            "vendor-readme.txt",
            "lib",
            "contrib",
            "fx_host_tools.json",
            "commented-builtin",
            "not-exec.json",
            "templates",
            "core-meta.fx",
            "vendor-meta.fx",
            "decoy-parent",
            "decoy-dot",
        ):
            self.assertNotIn(excluded, res.replies)

        # Verify jq-only fast path (without python3 or fuchsia-vendored-python) discovers all tools.
        jq_only_bin = _create_test_path_dir(
            self._tmp_path, include_jq=True, include_python3=False
        )
        res_jq_only = _run_bash_completion(
            tree, ("fx", ""), 1, extra_env={"PATH": str(jq_only_bin)}
        )
        self.assertEqual(res_jq_only.stderr, "")
        self.assertEqual(set(res_jq_only.replies), expected)

    def test_bash_prefix_filtering_and_dot_fx_boundary(self) -> None:
        tree = self._create_synthetic_tree()

        res_core = _run_bash_completion(tree, ("fx", "core-"), 1)
        self.assertEqual(
            set(res_core.replies),
            {
                "core-exec",
                "core-meta",
                "core-exec-meta",
                "core-reg-tool",
                "core-shorthand",
            },
        )

        # Typing "core-meta." must not match "core-meta" after stripping ".fx".
        res_dot = _run_bash_completion(tree, ("fx", "core-meta."), 1)
        self.assertEqual(res_dot.replies, ())

    def test_bash_build_dir_variants(self) -> None:
        tree = self._create_synthetic_tree()

        # GN-style //out/... path in .fx-build-dir.
        _write_file(tree / ".fx-build-dir", "//out/test_build/\n")
        res_gn = _run_bash_completion(tree, ("fx", "unannotated-"), 1)
        self.assertEqual(res_gn.replies, ("unannotated-host-tool",))

        # Absolute path in FUCHSIA_BUILD_DIR overrides .fx-build-dir.
        alt_build = self._tmp_path / "abs_build"
        _write_file(
            alt_build / "host-tools" / "alt-host-tool",
            "#!/bin/bash\n",
            executable=True,
        )
        res_env = _run_bash_completion(
            tree,
            ("fx", "alt-"),
            1,
            extra_env={"FUCHSIA_BUILD_DIR": str(alt_build)},
            clear_build_dir_env=False,
        )
        self.assertEqual(res_env.replies, ("alt-host-tool",))

        # No .fx-build-dir and no FUCHSIA_BUILD_DIR cleanly omits host-tools.
        (tree / ".fx-build-dir").unlink()
        res_none = _run_bash_completion(tree, ("fx", "unannotated-"), 1)
        self.assertEqual(res_none.replies, ())
        self.assertEqual(res_none.stderr, "")

    def test_bash_vendor_completion_and_hygiene(self) -> None:
        tree = self._create_synthetic_tree()

        # COMP_CWORD == 2: only vendors with vendor/*/scripts/devshell.
        res_vendors = _run_bash_completion(tree, ("fx", "vendor", ""), 2)
        self.assertEqual(res_vendors.stderr, "")
        self.assertEqual(res_vendors.leaked_vars, frozenset())
        self.assertEqual(res_vendors.leaked_funcs, frozenset())
        self.assertEqual(set(res_vendors.replies), {"acme", "broken"})
        self.assertNotIn("empty", res_vendors.replies)

        # Unmatched prefix returns empty, not literal glob.
        res_none = _run_bash_completion(tree, ("fx", "vendor", "zzz"), 2)
        self.assertEqual(res_none.replies, ())

        # COMP_CWORD == 3: scripts, .fx, contrib/, and vendor fx_host_tools.json.
        res_acme = _run_bash_completion(tree, ("fx", "vendor", "acme", ""), 3)
        self.assertEqual(res_acme.stderr, "")
        self.assertEqual(res_acme.leaked_vars, frozenset())
        self.assertEqual(res_acme.leaked_funcs, frozenset())
        self.assertEqual(len(res_acme.replies), len(set(res_acme.replies)))
        self.assertEqual(
            set(res_acme.replies),
            {
                "vendor-exec",
                "shared-override",
                "vendor-meta",
                "vendor-contrib-exec",
                "vendor-contrib-meta",
                "vendor-reg-tool",
                "vendor-shorthand",
            },
        )

        # Path traversal in vendor name (".", "..", "../tools") is rejected.
        for bad_vendor in (".", "..", "../tools"):
            res_traversal = _run_bash_completion(
                tree, ("fx", "vendor", bad_vendor, ""), 3
            )
            self.assertEqual(res_traversal.stderr, "")
            self.assertEqual(res_traversal.replies, ())

    def test_bash_python3_fallback_without_jq(self) -> None:
        tree = self._create_synthetic_tree()

        # Plant a shadowing json.py in CWD to ensure inline Python registry readers
        # isolate both python3 and scripts/fuchsia-vendored-python from CWD imports.
        hostile_cwd = self._tmp_path / "hostile_cwd"
        _write_file(
            hostile_cwd / "json.py",
            'raise RuntimeError("CWD json.py shadowed stdlib")\n',
        )

        # 1. System python3 fallback (no jq on PATH).
        no_jq_bin = _create_test_path_dir(
            self._tmp_path, include_jq=False, include_python3=True
        )
        # 2. Vendored python fallback (neither jq nor python3 on PATH).
        _write_file(
            tree / "scripts" / "fuchsia-vendored-python",
            f'#!/bin/bash\nexec {shlex.quote(_python_launcher())} "$@"\n',
            executable=True,
        )
        vendored_only_bin = _create_test_path_dir(
            self._tmp_path, include_jq=False, include_python3=False
        )

        for label, bin_dir in (
            ("python3", no_jq_bin),
            ("fuchsia-vendored-python", vendored_only_bin),
        ):
            with self.subTest(fallback=label):
                env = {"PATH": str(bin_dir)}
                res_top = _run_bash_completion(
                    tree, ("fx", ""), 1, extra_env=env, cwd=hostile_cwd
                )
                self.assertEqual(res_top.stderr, "")
                for reg_tool in (
                    "core-reg-tool",
                    "core-shorthand",
                    "get-src-dir",
                    "shared-override",
                    "vendor-reg-tool",
                    "vendor-shorthand",
                ):
                    self.assertIn(reg_tool, res_top.replies)

                res_vendor = _run_bash_completion(
                    tree,
                    ("fx", "vendor", "acme", ""),
                    3,
                    extra_env=env,
                    cwd=hostile_cwd,
                )
                self.assertEqual(res_vendor.stderr, "")
                self.assertIn("vendor-reg-tool", res_vendor.replies)
                self.assertIn("vendor-shorthand", res_vendor.replies)

    def test_bash_posix_mode(self) -> None:
        tree = self._create_synthetic_tree()
        res_top = _run_bash_completion(tree, ("fx", "core-"), 1, posix=True)
        self.assertEqual(res_top.stderr, "")
        self.assertIn("core-reg-tool", res_top.replies)
        self.assertIn("core-exec", res_top.replies)

        res_vendor = _run_bash_completion(
            tree, ("fx", "vendor", "acme", "vendor-reg"), 3, posix=True
        )
        self.assertEqual(res_vendor.stderr, "")
        self.assertEqual(res_vendor.replies, ("vendor-reg-tool",))

    def test_zsh_registry_and_builtin_extractors(self) -> None:
        tree = self._create_synthetic_tree()
        zsh_fx_text = self._zsh_fx.read_text(encoding="utf-8")
        bash_fx_text = self._fx_env_sh.read_text(encoding="utf-8")

        # Verify embedded jq and python3 registry parsers in _fx agree on synthetic
        # registries and remain isolated from a shadowing json.py in CWD.
        jq_filter, py_flags, py_snippet = _extract_zsh_registry_snippets(
            zsh_fx_text
        )
        py_bin = _python_launcher()
        jq_bin = _require_jq_bin()

        hostile_cwd = self._tmp_path / "zsh_hostile_cwd"
        _write_file(
            hostile_cwd / "json.py",
            'raise RuntimeError("CWD json.py shadowed stdlib")\n',
        )

        registry_cases: Sequence[tuple[pathlib.Path, Mapping[str, str]]] = (
            (
                tree / "tools" / "devshell" / "fx_host_tools.json",
                {
                    "core-reg-tool": 'Core registered tool (aka "quoted")',
                    "core-shorthand": "",
                    "get-src-dir": (
                        'print the Fuchsia source directory (checkout root, aka "//")'
                    ),
                    "shared-override": "Core registry summary",
                },
            ),
            (
                tree
                / "vendor"
                / "acme"
                / "scripts"
                / "devshell"
                / "fx_host_tools.json",
                {
                    "vendor-reg-tool": "Vendor registered tool",
                    "vendor-shorthand": "",
                    "vendor-exec": "Vendor registry override",
                },
            ),
            (
                tree
                / "vendor"
                / "broken"
                / "scripts"
                / "devshell"
                / "fx_host_tools.json",
                {},
            ),
        )
        for reg_path, expected_map in registry_cases:
            py_proc = subprocess.run(
                [py_bin, *py_flags, "-c", py_snippet, str(reg_path)],
                cwd=str(hostile_cwd),
                capture_output=True,
                text=True,
                check=True,
            )
            py_parsed = _parse_delimited_pairs(
                py_proc.stdout.splitlines(), "\t"
            )
            self.assertEqual(py_parsed, expected_map)

            jq_proc = subprocess.run(
                [jq_bin, "-r", jq_filter, str(reg_path)],
                capture_output=True,
                text=True,
                check=False,
            )
            jq_parsed = _parse_delimited_pairs(
                jq_proc.stdout.splitlines(), "\t"
            )
            self.assertEqual(jq_parsed, expected_map)

        # Verify Bash and Zsh @builtin line-matcher regexes are identical and match AST ground truth.
        bash_patterns = _extract_builtin_patterns(bash_fx_text)
        zsh_patterns = _extract_builtin_patterns(zsh_fx_text)
        self.assertEqual(bash_patterns, zsh_patterns)

        synthetic_builtins = (
            tree
            / "tools"
            / "devshell"
            / "fx_cli"
            / "fx_builtins"
            / "workspace.py"
        )
        expected_builtins = _extract_builtins_via_ast(synthetic_builtins)
        self.assertEqual(
            _parse_builtins_with_shell_patterns(
                synthetic_builtins, zsh_patterns
            ),
            expected_builtins,
        )

    def test_zsh_vendor_args_state_shifts_vendor_before_normal(self) -> None:
        zsh_bin = shutil.which("zsh")
        if zsh_bin:
            tree = self._create_synthetic_tree()
            vendor_path = tree / "scripts" / "zsh-completion" / "_fx_vendor"
            zsh_script = f"""
_test_fx_vendor_args() {{
  emulate -L zsh
  local fuchsia_dir={shlex.quote(str(tree))}
  local -a words=("acme" "vendor-exec" "--flag" "hello world")
  local CURRENT=4
  _arguments() {{
    state="args"
    line=("acme" "vendor-exec")
  }}
  _normal() {{
    print -r -- "CURRENT=${{CURRENT}}"
    print -r -- "WORDS_START"
    print -r -l -- "${{words[@]}}"
  }}
  source {shlex.quote(str(vendor_path))}
}}
_test_fx_vendor_args
"""
            proc = subprocess.run(
                [zsh_bin, "-f", "-c", zsh_script],
                cwd=str(tree),
                capture_output=True,
                text=True,
                check=True,
            )
            stdout = proc.stdout
        else:
            args_body = _extract_case_branch(
                self._zsh_fx_vendor.read_text(encoding="utf-8"), "args"
            )
            bash_script = f"""
words=("acme" "vendor-exec" "--flag" "hello world")
CURRENT=4
shift() {{
  if [[ $# -eq 1 && "$1" == "words" ]]; then
    words=("${{words[@]:1}}")
  elif [[ $# -eq 2 && "$2" == "words" ]]; then
    words=("${{words[@]:$1}}")
  else
    builtin shift "$@"
  fi
}}
_normal() {{
  printf 'CURRENT=%s\\n' "${{CURRENT}}"
  printf 'WORDS_START\\n'
  printf '%s\\n' "${{words[@]}}"
}}
{args_body}
"""
            proc = subprocess.run(
                ["bash", "-c", bash_script],
                capture_output=True,
                text=True,
                check=True,
            )
            stdout = proc.stdout

        lines = stdout.splitlines()
        self.assertGreaterEqual(
            len(lines), 2, f"Expected _normal output, got: {stdout!r}"
        )
        self.assertEqual(lines[0], "CURRENT=3")
        self.assertEqual(lines[1], "WORDS_START")
        self.assertEqual(lines[2:], ["vendor-exec", "--flag", "hello world"])

    def test_builtins_discovery_split_package_and_empty_dir(self) -> None:
        # 1. Split fx_builtins/*.py package with multiline, qualified, duplicate,
        # unclosed-EOF, non-decorator, and *_test.py edge cases.
        split_root, expected_pkg_builtins = self._create_split_builtins_tree()
        pkg_dir = split_root / "tools" / "devshell" / "fx_cli" / "fx_builtins"

        res_split = _run_bash_completion(split_root, ("fx", ""), 1)
        self.assertEqual(res_split.stderr, "")
        self.assertEqual(res_split.leaked_vars, frozenset())
        self.assertEqual(res_split.leaked_funcs, frozenset())
        self.assertEqual(len(res_split.replies), len(set(res_split.replies)))
        self.assertEqual(set(res_split.replies), expected_pkg_builtins)
        for excluded in (
            "pkg-commented",
            "pkg-wrong-decorator",
            "pkg-test-only",
            "module docstring must not be parsed as builtin",
        ):
            self.assertNotIn(excluded, res_split.replies)

        res_split_posix = _run_bash_completion(
            split_root, ("fx", "pkg-"), 1, posix=True
        )
        self.assertEqual(res_split_posix.stderr, "")
        self.assertEqual(
            set(res_split_posix.replies),
            expected_pkg_builtins - {"edge-ok"},
        )

        # Verify Zsh regex patterns match AST ground truth across split package files.
        zsh_patterns = _extract_builtin_patterns(
            self._zsh_fx.read_text(encoding="utf-8")
        )
        non_test_py = [
            p
            for p in sorted(pkg_dir.glob("*.py"))
            if not p.name.endswith("_test.py") and p.name != "a_edge.py"
        ]
        ast_found = {
            name
            for py_file in non_test_py
            for name in _extract_builtins_via_ast(py_file)
        }
        pattern_found = {
            name
            for py_file in non_test_py
            for name in _parse_builtins_with_shell_patterns(
                py_file, zsh_patterns
            )
        }
        self.assertEqual(pattern_found, ast_found)
        self.assertEqual(pattern_found, expected_pkg_builtins - {"edge-ok"})

        # 2. Empty fx_builtins/ directory (no .py files).
        empty_root = self._tmp_path / "empty_builtins"
        (empty_root / "scripts").mkdir(parents=True, exist_ok=True)
        shutil.copy2(self._fx_env_sh, empty_root / "scripts" / "fx-env.sh")
        _write_file(empty_root / ".fx-root", "")
        _write_file(
            empty_root / "tools" / "devshell" / "lib" / "vars.sh",
            'DEBUGINFOD_URLS=""\n',
        )
        (empty_root / "tools" / "devshell" / "fx_cli" / "fx_builtins").mkdir(
            parents=True, exist_ok=True
        )
        for posix_mode in (False, True):
            res_empty = _run_bash_completion(
                empty_root, ("fx", ""), 1, posix=posix_mode
            )
            self.assertEqual(res_empty.stderr, "")
            self.assertEqual(res_empty.replies, ())
            self.assertEqual(res_empty.leaked_vars, frozenset())
            self.assertEqual(res_empty.leaked_funcs, frozenset())

        # 3. Missing fx_builtins/ directory cleanly yields empty completions.
        (empty_root / "tools" / "devshell" / "fx_cli" / "fx_builtins").rmdir()
        res_missing = _run_bash_completion(empty_root, ("fx", ""), 1)
        self.assertEqual(res_missing.stderr, "")
        self.assertEqual(res_missing.replies, ())
        self.assertEqual(res_missing.leaked_vars, frozenset())
        self.assertEqual(res_missing.leaked_funcs, frozenset())

    def test_real_checkout_registry_and_builtins_parity(self) -> None:
        (
            root,
            expected_summaries,
            real_builtins_files,
            expected_builtin_names,
        ) = self._stage_real_checkout_tree()
        expected_reg_keys = set(expected_summaries.keys())

        # Verify Bash discovers all real registered tools and built-ins.
        res_bash = _run_bash_completion(root, ("fx", ""), 1)
        self.assertEqual(res_bash.stderr, "")
        self.assertEqual(len(res_bash.replies), len(set(res_bash.replies)))
        self.assertTrue(expected_reg_keys.issubset(set(res_bash.replies)))
        self.assertTrue(expected_builtin_names.issubset(set(res_bash.replies)))

        # Verify Zsh registry extractors (python3 + jq) discover every real tool & summary.
        zsh_fx_text = self._zsh_fx.read_text(encoding="utf-8")
        jq_filter, py_flags, py_snippet = _extract_zsh_registry_snippets(
            zsh_fx_text
        )
        py_proc = subprocess.run(
            [
                _python_launcher(),
                *py_flags,
                "-c",
                py_snippet,
                str(self._real_registry),
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        py_parsed = _parse_delimited_pairs(py_proc.stdout.splitlines(), "\t")
        self.assertEqual(py_parsed, expected_summaries)

        jq_bin = _require_jq_bin()
        jq_proc = subprocess.run(
            [jq_bin, "-r", jq_filter, str(self._real_registry)],
            capture_output=True,
            text=True,
            check=True,
        )
        jq_parsed = _parse_delimited_pairs(jq_proc.stdout.splitlines(), "\t")
        self.assertEqual(jq_parsed, expected_summaries)

        zsh_patterns = _extract_builtin_patterns(zsh_fx_text)
        parsed_builtins = {
            name
            for _, src_path in real_builtins_files
            for name in _parse_builtins_with_shell_patterns(
                src_path, zsh_patterns
            )
        }
        self.assertEqual(parsed_builtins, expected_builtin_names)

    def test_zsh_live_completion_parity(self) -> None:
        zsh_bin = shutil.which("zsh")
        if not zsh_bin:
            self.skipTest("zsh binary is not installed in PATH")

        # 1. Synthetic tree parity (jq + python3, python3-only, and vendored-python).
        tree = self._create_synthetic_tree()
        _write_file(
            tree / "scripts" / "fuchsia-vendored-python",
            f'#!/bin/bash\nexec {shlex.quote(_python_launcher())} "$@"\n',
            executable=True,
        )
        _write_file(
            tree / "json.py",
            'raise RuntimeError("CWD json.py shadowed stdlib")\n',
        )
        bash_top = _run_bash_completion(tree, ("fx", ""), 1)
        bash_vendor = _run_bash_completion(
            tree, ("fx", "vendor", "acme", ""), 3
        )
        for extra_env in (
            None,
            {
                "PATH": str(
                    _create_test_path_dir(
                        self._tmp_path, include_jq=False, include_python3=True
                    )
                )
            },
            {
                "PATH": str(
                    _create_test_path_dir(
                        self._tmp_path, include_jq=False, include_python3=False
                    )
                )
            },
        ):
            zsh_top = _run_zsh_helper(
                tree,
                zsh_bin,
                f'__fx_collect_commands {shlex.quote(str(tree))} ""',
                extra_env=extra_env,
            )
            zsh_map = _parse_delimited_pairs(zsh_top, ":")
            self.assertEqual(len(zsh_top), len(zsh_map))
            # Zsh preserves gn/ninja fallbacks and skips legacy $build_dir/tools/.
            self.assertEqual(
                set(zsh_map.keys()) - {"gn", "ninja"},
                set(bash_top.replies) - {"legacy-build-tool"},
            )
            self.assertEqual(
                zsh_map["core-reg-tool"],
                'Core registered tool (aka "quoted")',
            )
            self.assertEqual(zsh_map["core-shorthand"], "")
            # Vendor legacy script takes precedence over core registry entry.
            self.assertEqual(
                zsh_map["shared-override"], "Vendor legacy override summary"
            )
            self.assertEqual(
                zsh_map["dup-tool"], "Specific dup-tool metadata summary"
            )
            self.assertEqual(
                zsh_map["wrapper-only"], "Wrapper fallback summary"
            )
            self.assertEqual(zsh_map["help"], "built-in fx command")
            self.assertEqual(zsh_map["gn"], "invoke the gn command")
            self.assertEqual(zsh_map["ninja"], "invoke the ninja command")
            self.assertEqual(zsh_map["unannotated-host-tool"], "")

            zsh_vendor = _run_zsh_helper(
                tree,
                zsh_bin,
                f"__fx_collect_vendor_commands {shlex.quote(str(tree))} acme",
                extra_env=extra_env,
            )
            zsh_vendor_map = _parse_delimited_pairs(zsh_vendor, ":")
            self.assertEqual(
                set(zsh_vendor_map.keys()), set(bash_vendor.replies)
            )
            self.assertEqual(
                zsh_vendor_map["vendor-reg-tool"], "Vendor registered tool"
            )
            for bad_vendor in (".", "..", "../tools"):
                zsh_bad = _run_zsh_helper(
                    tree,
                    zsh_bin,
                    f"__fx_collect_vendor_commands {shlex.quote(str(tree))} {shlex.quote(bad_vendor)}",
                    extra_env=extra_env,
                )
                self.assertEqual(zsh_bad, ())

        # 2. _fx_vendor interactive states (vendor, command, args).
        vendor_script = tree / "scripts" / "zsh-completion" / "_fx_vendor"
        zsh_vendors = _run_zsh_helper(
            tree,
            zsh_bin,
            f"""
_test_vendor_state() {{
  local fuchsia_dir={shlex.quote(str(tree))}
  _arguments() {{ state="vendor"; }}
  _describe() {{ print -r -l -- "${{(@P)4}}"; }}
  source {shlex.quote(str(vendor_script))}
}}
_test_vendor_state
""",
        )
        self.assertEqual(set(zsh_vendors), {"acme", "broken"})

        zsh_vendor_cmds = _run_zsh_helper(
            tree,
            zsh_bin,
            f"""
_test_command_state() {{
  local fuchsia_dir={shlex.quote(str(tree))}
  _arguments() {{ state="command"; line=("acme"); }}
  _describe() {{ print -r -l -- "${{(@P)4}}"; }}
  source {shlex.quote(str(vendor_script))}
}}
_test_command_state
""",
        )
        self.assertEqual(
            set(_parse_delimited_pairs(zsh_vendor_cmds, ":").keys()),
            set(bash_vendor.replies),
        )

        # 3. Split fx_builtins/ package discovery.
        split_root, expected_pkg_builtins = self._create_split_builtins_tree(
            "split_builtins_zsh"
        )
        zsh_split = _run_zsh_helper(
            split_root,
            zsh_bin,
            f'__fx_collect_commands {shlex.quote(str(split_root))} ""',
        )
        zsh_split_map = _parse_delimited_pairs(zsh_split, ":")
        self.assertEqual(
            set(zsh_split_map.keys()) - {"gn", "ninja"},
            expected_pkg_builtins,
        )

        # 4. Real checkout parity.
        (
            real_root,
            expected_summaries,
            _,
            expected_builtin_names,
        ) = self._stage_real_checkout_tree("real_parity_zsh")
        zsh_entries = _run_zsh_helper(
            real_root,
            zsh_bin,
            f'__fx_collect_commands {shlex.quote(str(real_root))} ""',
        )
        zsh_real_map = _parse_delimited_pairs(zsh_entries, ":")
        for k, summary in expected_summaries.items():
            self.assertEqual(zsh_real_map.get(k), summary)
        self.assertTrue(
            expected_builtin_names.issubset(set(zsh_real_map.keys()))
        )


if __name__ == "__main__":
    unittest.main()
