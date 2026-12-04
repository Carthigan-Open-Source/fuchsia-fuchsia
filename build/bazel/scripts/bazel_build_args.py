# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Core logic for expanding and resolving Bazel actions' command lines."""

import collections
import dataclasses
import json
import os
import re
import shlex
import sys
from collections.abc import Collection, Mapping, Sequence, Set
from typing import Any

from build.bazel.scripts import build_utils

_SCRIPT_DIR = os.path.dirname(__file__)


@dataclasses.dataclass
class ExpandedAction:
    """Models a Bazel action with its fully expanded command-line."""

    action: str  # Action's description
    target: str  # Bazel target label
    configuration: str  # Bazel configuration mnemonic (e.g. k8-fastbuild)
    mnemonic: str  # The action's mnemonic
    args: list[str]  # The command line arguments
    env_vars: list[str] = dataclasses.field(
        default_factory=list
    )  # A list of VARNAME=value strings. This is kept as a list, instead
    # of a dictionary to be as close as possible from the original
    # command-line. This helps debugging problematic cases when multiple
    # entries assign to the same key (e.g. ["FOO=1", "FOO=2"]).
    warnings: list[str] = dataclasses.field(
        default_factory=list
    )  # Warnings encountered during expansion.

    def to_dict(self) -> dict[str, Any]:
        """Serializes the expanded action into a dictionary for JSON output."""
        res = {
            "action": self.action,
            "target": self.target,
            "configuration": self.configuration,
            "mnemonic": self.mnemonic,
            "args": self.args,
        }
        if self.env_vars:
            res["environment"] = self.env_vars
        if self.warnings:
            res["warnings"] = self.warnings
        return res


def get_bazel_expanded_actions(
    bazel_launcher: build_utils.BazelLauncher,
    bazel_execroot: str,
    bazel_target: str,
    config_args: list[str],
    filter_mnemonics: None | list[str] = None,
    read_response_files: bool = False,
) -> list[ExpandedAction]:
    """Return the expanded command-line of all actions used to build a given Bazel target.

    Args:
        bazel_launcher: A BazelLauncher used to run bazel commands.
        bazel_execroot: Absolute path to the Bazel execroot.
        bazel_target: Bazel target label to get the actions for.
        config_args: Additional configuration arguments to pass to Bazel, such as --config=NAME.
        filter_mnemonics: Optional list of mnemonics to filter by. If provided only actions
            whose mnemonic match these values will be included in the returned list.
        read_response_files: Optional flag. When True, the content of response files will be
            read directly from the Bazel execroot and no cqueries will be performed. This requires
            the target to have been built before calling this function to ensure the response
            file's content is correct.

    Returns:
        A list of ExpandedAction objects with the expanded command lines.

    Raises:
        RuntimeError if invoking Bazel failed.
    """
    aquery_args = config_args + ["--output=jsonproto", bazel_target]
    ret = bazel_launcher.run_query("aquery", aquery_args, ignore_errors=False)
    if ret.returncode != 0:
        raise RuntimeError(
            f"ERROR: aquery failed with exit code {ret.returncode}\n\n{ret.stderr}\n"
        )

    aquery_result = parse_aquery_output(ret.stdout, filter_mnemonics)

    # Query ResponseFileContentInfo statically only for actions that do not
    # require disk expansion (i.e. when read_response_files is False and the
    # individual action does not use a Bazel-generated .params file).
    static_response_paths: set[str] = set()
    static_response_path_targets: dict[str, str] = {}
    if not read_response_files:
        for action in aquery_result.actions:
            if not action.uses_bazel_params_file:
                for path in action.build_flags_response_paths:
                    static_response_paths.add(path)
                    static_response_path_targets.setdefault(path, action.target)

    response_contents = (
        query_response_file_contents_from_bazel(
            static_response_paths,
            bazel_launcher,
            config_args,
            bazel_target=bazel_target,
            response_path_targets=static_response_path_targets,
        )
        if static_response_paths
        else ResponseFileContentMap()
    )

    execroot = os.path.realpath(bazel_execroot)

    expanded_actions: list[ExpandedAction] = []
    for action in aquery_result.actions:
        if read_response_files or action.uses_bazel_params_file:
            expanded_result = expand_args_from_disk(
                action.args,
                action.env_vars,
                execroot,
                action_mnemonic=action.mnemonic,
            )
        else:
            expanded_result = expand_args_with_response_contents(
                action.args,
                action.env_vars,
                response_contents,
            )

        # Skip actions that don't have any arguments (e.g. symlink trees).
        if not expanded_result.expanded_args:
            continue

        expanded_actions.append(
            ExpandedAction(
                action=action.name,
                target=action.target,
                configuration=action.config,
                mnemonic=action.mnemonic,
                args=expanded_result.expanded_args,
                env_vars=expanded_result.env_vars,
                warnings=expanded_result.warnings,
            )
        )
    return expanded_actions


##############################################################################################
##############################################################################################
#####
#####    B U I L D   F L A G S   I M P L E M E N T A T I O N   D E T A I L S
#####

# Constants used to identify the type of actions that require build_flags() response.
# LINT.IfChange(cc_action_kinds)
ACTION_KIND_COMPILE_COMMON = "compile_common"
ACTION_KIND_CPP_COMPILE = "cpp_compile"
ACTION_KIND_C_COMPILE = "c_compile"
ACTION_KIND_CPP_LINK = "cpp_link"

CC_ACTION_KINDS = {
    ACTION_KIND_COMPILE_COMMON,
    ACTION_KIND_CPP_COMPILE,
    ACTION_KIND_C_COMPILE,
    ACTION_KIND_CPP_LINK,
}
# LINT.ThenChange(//build/bazel_sdk/fuchsia_rules_common/build_flags/cc.bzl:cc_action_kinds)

# LINT.IfChange(rust_action_kinds)
ACTION_KIND_RUST_DEFAULT_COMPILE = "rust_default_compile"
ACTION_KIND_RUST_COMPILE = "rust_compile"

RUST_ACTION_KINDS = {
    ACTION_KIND_RUST_DEFAULT_COMPILE,
    ACTION_KIND_RUST_COMPILE,
}
# LINT.ThenChange(//build/bazel_sdk/fuchsia_rules_common/build_flags/rust.bzl:rust_action_kinds)

_CC_RESPONSE_FILE_SUFFIXES = tuple(
    f".{kind}.build_flags" for kind in CC_ACTION_KINDS
)
_RUST_RESPONSE_FILE_SUFFIXES = tuple(
    f".{kind}.build_flags" for kind in RUST_ACTION_KINDS
)
_ALL_BUILD_FLAGS_RESPONSE_SUFFIXES = (
    _CC_RESPONSE_FILE_SUFFIXES + _RUST_RESPONSE_FILE_SUFFIXES
)
_RUST_ENV_FILE_SUFFIXES = (".rustc_env_file.build_flags",)


def _canonicalize_execroot_path(path: str) -> str:
    """Strips any leading prefix before `bazel-out/` so execroot paths match `File.path`."""
    idx = path.find("bazel-out/")
    return path[idx:] if idx > 0 else path


@dataclasses.dataclass(frozen=True)
class ResponseFileContentMap:
    """Exact response and env file contents keyed by Bazel execroot path.

    Populated directly from `ResponseFileContentInfo` providers returned by
    `expand_build_args_json.cquery`. Because keys are exact execpaths
    (`bazel-out/<config_dir>/bin/...`), primary, `-exec-`, and `-ST-`
    transitioned configurations never collide or silently fall back to the
    wrong configuration.
    """

    files: dict[str, list[str]] = dataclasses.field(default_factory=dict)
    env_files: dict[str, list[str]] = dataclasses.field(default_factory=dict)

    def update_from_json(self, data: Mapping[str, Any]) -> None:
        for path, args in data.get("files", {}).items():
            self.files[path] = list(args)
        for path, env_lines in data.get("env_files", {}).items():
            self.env_files[path] = list(env_lines)

    def lookup_file(self, path: str) -> Sequence[str] | None:
        result = self.files.get(path)
        if result is not None:
            return result
        canonical = _canonicalize_execroot_path(path)
        if canonical != path:
            return self.files.get(canonical)
        return None

    def lookup_env_file(self, path: str) -> Sequence[str] | None:
        result = self.env_files.get(path)
        if result is not None:
            return result
        canonical = _canonicalize_execroot_path(path)
        if canonical != path:
            return self.env_files.get(canonical)
        return None


##############################################################################################
##############################################################################################
#####
#####    A Q U E R Y   P A R S I N G
#####


def _normalize_path(path: str) -> str:
    """Safely strips shell pwd prefixes from Bazel paths to prevent false positives."""
    if path.startswith("${pwd}/"):
        return path[len("${pwd}/") :]
    return path


# Matches paths in the Bazel execroot containing bazel-out/<config_dir>/bin/.
_BAZEL_OUT_BIN_RE = re.compile(r"bazel-out/([^/]+)/bin/")


def _has_bazel_bin_suffix(path: str, suffixes: tuple[str, ...]) -> bool:
    return _BAZEL_OUT_BIN_RE.search(path) is not None and os.path.basename(
        path
    ).endswith(suffixes)


def is_build_flags_response_path(path: str) -> bool:
    """Returns True if `path` looks like a generated build_flags response file."""
    return _has_bazel_bin_suffix(path, _ALL_BUILD_FLAGS_RESPONSE_SUFFIXES)


def is_build_flags_env_path(path: str) -> bool:
    """Returns True if `path` looks like a generated build_flags env file."""
    return _has_bazel_bin_suffix(path, _RUST_ENV_FILE_SUFFIXES)


def _parse_bazel_label(label: str) -> tuple[str, str, str] | None:
    """Parse a Bazel label into `(repo_name, package, target_name)`.

    Returns None if `label` does not look like a canonical or repo-relative
    Bazel label containing `//`.
    """
    slash_idx = label.find("//")
    if slash_idx < 0:
        return None

    repo_part = label[:slash_idx]
    if repo_part in ("", "@", "@@", "@_main", "@@_main"):
        repo_name = ""
    elif repo_part.startswith("@@"):
        repo_name = repo_part[2:]
    elif repo_part.startswith("@"):
        repo_name = repo_part[1:]
    else:
        return None

    after_slashes = label[slash_idx + 2 :]
    if ":" in after_slashes:
        package, target_name = after_slashes.split(":", 1)
    else:
        package = after_slashes
        target_name = after_slashes.rsplit("/", 1)[-1]
    return (repo_name, package, target_name)


def _split_package_and_target_name(
    repo_rel_path: str,
    repo_name: str,
    target_label: str | None,
) -> tuple[str, str]:
    """Splits `repo_rel_path` into `(package, target_full_name)`."""
    if target_label is not None:
        parsed_target = _parse_bazel_label(target_label)
        if parsed_target is not None:
            t_repo, t_pkg, t_name = parsed_target
            if t_repo == repo_name and "/" in t_name:
                t_pkg_prefix = f"{t_pkg}/" if t_pkg else ""
                t_name_dir_prefix = t_name.rsplit("/", 1)[0] + "/"
                if repo_rel_path.startswith(t_pkg_prefix + t_name_dir_prefix):
                    return (t_pkg, repo_rel_path[len(t_pkg_prefix) :])

    rest = repo_rel_path.split("/")
    return ("/".join(rest[:-1]), rest[-1])


def infer_provider_label_from_response_path(
    path: str,
    target_label: str | None = None,
) -> tuple[str, str] | None:
    """Infer `(label, config_dir)` of the target providing `ResponseFileContentInfo`.

    For C++ response files (`_cc_response_file_internal`), the response file
    target itself provides `ResponseFileContentInfo`. For Rust response files,
    the parent `.final_build_flags` target provides `ResponseFileContentInfo`.

    When `target_label` is provided and its target name contains `/` (for
    example `//pkg:foo.actual/foo`), its package boundary is used to avoid
    splitting the target name into a nonexistent subpackage.

    Returns None if `path` is not a recognized generated build_flags response file.
    """
    match = _BAZEL_OUT_BIN_RE.search(path)
    if match is None:
        return None

    config_dir = match.group(1)
    rel_path = path[match.end() :]

    if rel_path.startswith("external/"):
        parts = rel_path.split("/")
        if len(parts) < 3:
            return None
        repo_name = parts[1]
        repo_rel_path = "/".join(parts[2:])
    else:
        repo_name = ""
        repo_rel_path = rel_path

    package, target_full_name = _split_package_and_target_name(
        repo_rel_path, repo_name, target_label
    )

    for suffix in _CC_RESPONSE_FILE_SUFFIXES:
        if target_full_name.endswith(suffix):
            base = target_full_name.removesuffix(suffix)
            if not base:
                return None
            return (f"@@{repo_name}//{package}:{target_full_name}", config_dir)

    for suffix in _RUST_RESPONSE_FILE_SUFFIXES + _RUST_ENV_FILE_SUFFIXES:
        if target_full_name.endswith(suffix):
            base = target_full_name.removesuffix(suffix)
            if not base:
                return None
            return (
                f"@@{repo_name}//{package}:{base}.final_build_flags",
                config_dir,
            )

    return None


@dataclasses.dataclass(frozen=True)
class ParsedAction:
    """Models a single parsed action from aquery."""

    name: str
    target: str
    config: str
    mnemonic: str
    args: list[str]
    env_vars: dict[str, str]
    build_flags_response_paths: frozenset[str] = frozenset()
    uses_bazel_params_file: bool = False


@dataclasses.dataclass(frozen=True)
class ParsedAqueryResult:
    """The result of parsing aquery outputs."""

    actions: list[ParsedAction]

    @staticmethod
    def new_empty() -> "ParsedAqueryResult":
        """Create a new ParsedAqueryResult with empty values."""
        return ParsedAqueryResult([])

    @property
    def response_paths(self) -> Set[str]:
        """Return all recognized build_flags response file paths across parsed actions."""
        paths: set[str] = set()
        for action in self.actions:
            paths.update(action.build_flags_response_paths)
        return paths


def parse_aquery_output(
    aquery_output: str,
    filter_mnemonics: list[str] | None = None,
) -> ParsedAqueryResult:
    """Parses raw aquery output and extracts commands and response file references.

    Args:
        aquery_output: The raw string output from a 'bazel aquery --output=jsonproto' command.
        filter_mnemonics: Optional list of mnemonic names to filter actions early.

    Returns:
        A ParsedAqueryResult value.
    """
    start_idx = aquery_output.find("{")
    end_idx = aquery_output.rfind("}")
    if start_idx < 0 or end_idx < 0 or start_idx > end_idx:
        return ParsedAqueryResult.new_empty()

    try:
        data = json.loads(aquery_output[start_idx : end_idx + 1])
        targets_map = {t["id"]: t["label"] for t in data.get("targets", [])}
        configs_map = {
            c["id"]: c["mnemonic"] for c in data.get("configuration", [])
        }
    except Exception as e:
        print(f"ERROR: Failed to parse aquery jsonproto: {e}", file=sys.stderr)
        return ParsedAqueryResult.new_empty()

    actions: list[ParsedAction] = []

    for action in data.get("actions", []):
        action_mnemonic = action.get("mnemonic", "Unknown Mnemonic")
        if filter_mnemonics and action_mnemonic not in filter_mnemonics:
            continue

        target_id = action.get("targetId", 0)
        action_target = targets_map.get(target_id, "Unknown Target")

        config_id = action.get("configurationId", 0)
        action_config = configs_map.get(config_id, "Unknown Configuration")

        cmd_args = action.get("arguments", [])
        action_name = f"action '{action_mnemonic} on {action_target}'"

        env_vars: dict[str, str] = {
            item["key"]: item["value"]
            for item in action.get("environmentVariables", [])
            if "value" in item
        }

        action_response_paths: set[str] = set()
        action_uses_params = False
        for i, arg in enumerate(cmd_args):
            if arg == "--env-file" and i + 1 < len(cmd_args):
                env_path = _normalize_path(cmd_args[i + 1])
                if is_build_flags_env_path(env_path):
                    action_response_paths.add(env_path)
            elif arg.startswith("--env-file="):
                env_path = _normalize_path(arg.removeprefix("--env-file="))
                if is_build_flags_env_path(env_path):
                    action_response_paths.add(env_path)
            elif arg.startswith("@"):
                path = _normalize_path(arg[1:])
                if is_build_flags_response_path(path):
                    action_response_paths.add(path)
                elif ".params" in os.path.basename(path):
                    action_uses_params = True

        actions.append(
            ParsedAction(
                name=action_name,
                target=action_target,
                config=action_config,
                mnemonic=action_mnemonic,
                args=cmd_args,
                env_vars=env_vars,
                build_flags_response_paths=frozenset(action_response_paths),
                uses_bazel_params_file=action_uses_params,
            )
        )

    return ParsedAqueryResult(actions=actions)


##############################################################################################
##############################################################################################
#####
#####    A R G U M E N T   E X P A N S I O N
#####


@dataclasses.dataclass(frozen=True)
class ArgumentsExpansionResult:
    """Models the result of expanding command line arguments dynamically."""

    expanded_args: list[str]  # Expanded command-line arguments.
    env_vars: list[str]  # A list of "VARNAME=value" strings.
    warnings: list[str]  # Warnings encountered during expansion.


_RUST_TOOL_BASENAMES = frozenset(
    ("rustc", "clippy-driver", "rustdoc", "process_wrapper")
)


def _is_rust_mnemonic(mnemonic: str) -> bool:
    return mnemonic == "Clippy" or mnemonic.startswith("Rust")


def _is_multiline_response_file(
    normalized_path: str, is_rust_action: bool
) -> bool:
    """Returns True if a response file is written in Bazel's multiline format.

    `rustc` always parses `@file` arguments one argument per line verbatim
    without POSIX shell splitting, while C++ compilers shell-split `@file`.
    """
    basename = os.path.basename(normalized_path)
    if basename.endswith(_CC_RESPONSE_FILE_SUFFIXES):
        return False
    if basename.endswith(_RUST_RESPONSE_FILE_SUFFIXES):
        return True
    return is_rust_action


def expand_args_from_disk(
    args: list[str],
    env_vars: dict[str, str],
    execroot: str,
    action_mnemonic: str = "",
) -> ArgumentsExpansionResult:
    """Recursively expand standard response files and Rust env files from disk iteratively.

    Args:
        args: The raw command line arguments list to expand.
        env_vars: The dictionary of environment variables to use for expansion.
        execroot: Absolute path to Bazel's execution root.
        action_mnemonic: Optional Bazel action mnemonic (used to distinguish Rust
            multiline `.params` actions from C++ actions cleanly).

    Returns:
        An ArgumentsExpansionResult dataclass containing expanded arguments, environment
        variable overrides, and warnings.
    """
    expanded: list[str] = []
    env_list = [f"{k}={v}" for k, v in env_vars.items()]
    warnings: list[str] = []
    is_rust_action = (
        _is_rust_mnemonic(action_mnemonic)
        if action_mnemonic
        else any(
            os.path.basename(a) in _RUST_TOOL_BASENAMES
            for a in args
            if not a.startswith(("-", "@"))
        )
    )

    work_queue: collections.deque[str | tuple[str, str]] = collections.deque(
        args
    )
    active_path: list[str] = []

    def detect_path_cycle(item: str, abs_path: str) -> bool:
        """Return true if a path cycle is detected."""
        if abs_path not in active_path:
            return False

        cycle_idx = active_path.index(abs_path)
        cycle_path = [
            os.path.relpath(p, execroot) for p in active_path[cycle_idx:]
        ] + [os.path.relpath(abs_path, execroot)]
        cycle_str = " -> ".join(cycle_path)
        warnings.append(f"Cycle detected in response file {item}: {cycle_str}")
        return True

    while work_queue:
        item = work_queue.popleft()

        if isinstance(item, tuple) and item[0] == "POP_MARKER":
            pop_path = item[1]
            assert (
                active_path
            ), f"Unexpected POP_MARKER for {item[1]} with empty stack!"
            assert (
                active_path[-1] == pop_path
            ), f"Unexpected POP_MARKER for {item[1]}, expected {active_path[-1]}"
            active_path.pop()
            continue

        assert isinstance(item, str)

        # Handle --env-file <path> and --env-file=<path> for Rust actions
        is_eq_env_file = item.startswith("--env-file=")
        if item == "--env-file" or is_eq_env_file:
            if is_eq_env_file:
                env_path = item.removeprefix("--env-file=")
                preserved_args: tuple[str, ...] = (item,)
            else:
                if not work_queue:
                    expanded.append(item)
                    continue

                raw_env_path = work_queue.popleft()
                if not isinstance(raw_env_path, str):
                    work_queue.appendleft(item)
                    work_queue.appendleft(raw_env_path)
                    continue

                env_path = raw_env_path
                preserved_args = (item, env_path)

            normalized_path = _normalize_path(env_path)
            abs_path = os.path.join(execroot, normalized_path)

            if detect_path_cycle(env_path, abs_path):
                expanded.extend(preserved_args)
                continue

            if os.path.isfile(abs_path):
                try:
                    with open(abs_path, "r") as f:
                        envs = [line.strip() for line in f if line.strip()]
                        env_list.extend(envs)
                except Exception as e:
                    warnings.append(
                        f"Failed to read env file {env_path} from disk: {e}"
                    )
                    expanded.extend(preserved_args)
            else:
                warnings.append(
                    f"Rust environment file {env_path} was not found on disk. "
                    f"This script requires build outputs to expand arguments. "
                    f"Please build the target first (using 'fx build') and re-run this script."
                )
                expanded.extend(preserved_args)
            continue

        # Handle @path response files recursively
        if item.startswith("@"):
            path = item[1:]
            normalized_path = _normalize_path(path)
            abs_path = os.path.join(execroot, normalized_path)

            if detect_path_cycle(item, abs_path):
                expanded.append(item)
                continue

            if os.path.isfile(abs_path):
                try:
                    is_multiline = _is_multiline_response_file(
                        normalized_path, is_rust_action
                    )
                    with open(abs_path, "r") as f:
                        nested_args = []
                        for raw_line in f:
                            if is_multiline:
                                line = raw_line.rstrip("\r\n")
                                if line:
                                    nested_args.append(line)
                            else:
                                line = raw_line.strip()
                                if line:
                                    nested_args.extend(shlex.split(line))

                    work_queue.appendleft(("POP_MARKER", abs_path))
                    for nested_arg in reversed(nested_args):
                        work_queue.appendleft(nested_arg)
                    active_path.append(abs_path)
                    continue
                except OSError as e:
                    warnings.append(
                        f"Failed to read parameter file {item} from disk: {e}"
                    )
            else:
                warnings.append(
                    f"Parameter file {item} was not found on disk. "
                    f"This script requires build outputs to expand arguments. "
                    f"Please build the target first (using 'fx build') and re-run this script."
                )
        expanded.append(item)

    return ArgumentsExpansionResult(
        expanded_args=expanded, env_vars=env_list, warnings=warnings
    )


##############################################################################################
##############################################################################################
#####
#####    C Q U E R I E S   F O R   R E S P O N S E   F I L E   C O N T E N T S
#####

# Path to the .cquery file used by query_response_file_contents_from_bazel.
_EXPAND_BUILD_ARGS_JSON_CQUERY_PATH = os.path.join(
    _SCRIPT_DIR, "../starlark/expand_build_args_json.cquery"
)

_AQUERY_ONLY_FUNCS = frozenset(("mnemonic", "inputs", "outputs"))


def _skip_quoted(expr: str, idx: int) -> int:
    """Advance past a single- or double-quoted string literal in `expr`."""
    quote = expr[idx]
    idx += 1
    while idx < len(expr):
        if expr[idx] == "\\" and idx + 1 < len(expr):
            idx += 2
            continue
        if expr[idx] == quote:
            return idx + 1
        idx += 1
    return idx


def _unwrap_aquery_target_expr(expr: str) -> str:
    """Strips aquery-only `mnemonic`/`inputs`/`outputs` wrappers for cquery."""
    s = expr.strip()
    n = len(s)
    out: list[str] = []
    i = 0
    while i < n:
        ch = s[i]
        if ch in ("'", '"'):
            end = _skip_quoted(s, i)
            out.append(s[i:end])
            i = end
            continue

        prev_is_ident = i > 0 and (s[i - 1].isalnum() or s[i - 1] in "_:/-.")
        arg_start: int | None = None
        if not prev_is_ident:
            for func in _AQUERY_ONLY_FUNCS:
                if s.startswith(func, i):
                    j = i + len(func)
                    while j < n and s[j].isspace():
                        j += 1
                    if j < n and s[j] == "(":
                        arg_start = j + 1
                        break

        if arg_start is None:
            out.append(ch)
            i += 1
            continue

        j = arg_start
        while j < n and s[j].isspace():
            j += 1

        if j < n and s[j] in ("'", '"'):
            j = _skip_quoted(s, j)
        else:
            while j < n and s[j] not in (",", ")"):
                j += 1

        while j < n and s[j].isspace():
            j += 1

        if j >= n or s[j] != ",":
            out.append(ch)
            i += 1
            continue

        inner_start = j + 1
        j = inner_start
        depth = 1
        while j < n and depth > 0:
            if s[j] in ("'", '"'):
                j = _skip_quoted(s, j)
                continue
            if s[j] == "(":
                depth += 1
            elif s[j] == ")":
                depth -= 1
                if depth == 0:
                    break
            j += 1

        if depth != 0:
            out.append(ch)
            i += 1
            continue

        inner_unwrapped = _unwrap_aquery_target_expr(s[inner_start:j])
        call_end = j + 1
        if i == 0 and call_end == n:
            return inner_unwrapped
        out.append(f"({inner_unwrapped})")
        i = call_end

    return "".join(out)


def _quote_query_label(label: str) -> str:
    """Quote a label as a single Bazel query word (safe for `+` in names)."""
    if "'" not in label:
        return f"'{label}'"
    if '"' not in label:
        return f'"{label}"'
    raise ValueError(
        f"Cannot quote Bazel label for query, it contains both ' and \": {label}"
    )


def _run_response_content_cquery(
    cquery_expr: str,
    bazel_launcher: build_utils.BazelLauncher,
    config_args: Sequence[str],
    result: ResponseFileContentMap,
) -> None:
    cquery_file = os.path.realpath(_EXPAND_BUILD_ARGS_JSON_CQUERY_PATH)
    print("Running cquery for response files flags ...", file=sys.stderr)
    cquery_args = [
        "--output=starlark",
        f"--starlark:file={cquery_file}",
        "--consistent_labels",
    ]
    cquery_args.extend(config_args)
    cquery_args.append(cquery_expr)

    ret = bazel_launcher.run_query("cquery", cquery_args, ignore_errors=False)
    if ret.returncode != 0:
        raise RuntimeError(f"Error running bazel cquery:\n\n{ret.stderr}\n")

    for line in ret.stdout.splitlines():
        line = line.strip()
        if line.startswith("{") and line.endswith("}"):
            try:
                data = json.loads(line)
                if data:
                    result.update_from_json(data)
            except json.JSONDecodeError as e:
                raise RuntimeError(
                    f"Error parsing JSON line: {line}, error: {e}"
                ) from e


def _is_non_primary_config_dir(config_dir: str) -> bool:
    return (
        "-ST-" in config_dir
        or "-exec-" in config_dir
        or config_dir.endswith("-exec")
    )


def query_response_file_contents_from_bazel(
    response_paths: Collection[str],
    bazel_launcher: build_utils.BazelLauncher,
    config_args: Sequence[str],
    bazel_target: str | None = None,
    response_path_targets: Mapping[str, str] | None = None,
) -> ResponseFileContentMap:
    """Runs cquery to fetch exact `ResponseFileContentInfo` maps statically.

    When all referenced response files belong to the primary (non-transitioned,
    non-exec) configuration, queries only their direct provider labels via
    `set(...)`. When any path belongs to a `-ST-` transitioned or `-exec-`
    configuration (or when direct `set(...)` fails or leaves any path
    unresolved), queries
    `filter("[.](build_flags|final_build_flags)$", deps(<target>))` so exact
    transitioned/exec `File.path` entries are returned without colliding with
    the primary configuration.
    """
    result = ResponseFileContentMap()
    if not response_paths:
        return result

    direct_labels: set[str] = set()
    needs_deps_query = False
    for path in response_paths:
        target_label = (
            response_path_targets.get(path)
            if response_path_targets is not None
            else None
        )
        inferred = infer_provider_label_from_response_path(
            path, target_label=target_label
        )
        if inferred is None:
            needs_deps_query = True
            continue
        label, config_dir = inferred
        if _is_non_primary_config_dir(config_dir):
            needs_deps_query = True
        else:
            direct_labels.add(label)

    if needs_deps_query and bazel_target is not None:
        unwrapped = _unwrap_aquery_target_expr(bazel_target)
        _run_response_content_cquery(
            f'filter("[.](build_flags|final_build_flags)$", deps(({unwrapped})))',
            bazel_launcher,
            config_args,
            result,
        )
        return result

    direct_query_failed = False
    if direct_labels:
        quoted_labels = " ".join(
            _quote_query_label(label) for label in sorted(direct_labels)
        )
        try:
            _run_response_content_cquery(
                f"set({quoted_labels})",
                bazel_launcher,
                config_args,
                result,
            )
        except RuntimeError:
            if bazel_target is None:
                raise
            direct_query_failed = True

    # Fallback when direct label inference failed or missed any path (e.g.,
    # target names containing '/' such as subtarget paths).
    if bazel_target is not None and (
        direct_query_failed
        or any(
            result.lookup_file(p) is None and result.lookup_env_file(p) is None
            for p in response_paths
        )
    ):
        unwrapped = _unwrap_aquery_target_expr(bazel_target)
        _run_response_content_cquery(
            f'filter("[.](build_flags|final_build_flags)$", deps(({unwrapped})))',
            bazel_launcher,
            config_args,
            result,
        )

    return result


def expand_args_with_response_contents(
    args: Sequence[str],
    env_vars: Mapping[str, str],
    response_contents: ResponseFileContentMap,
) -> ArgumentsExpansionResult:
    """Expand command line arguments statically using `ResponseFileContentInfo` maps.

    Args:
        args: The raw command line arguments list to expand.
        env_vars: The dictionary of environment variables to use for expansion.
        response_contents: Exact execpath -> flags/env map from cquery.

    Returns:
        An ArgumentsExpansionResult containing expanded args, env vars, and warnings.
    """
    expanded: list[str] = []
    env_list = [f"{k}={v}" for k, v in env_vars.items()]
    warnings: list[str] = []

    skip_next = False
    for i, arg in enumerate(args):
        if skip_next:
            skip_next = False
            continue

        is_eq_env_file = arg.startswith("--env-file=")
        if is_eq_env_file or (arg == "--env-file" and i + 1 < len(args)):
            if is_eq_env_file:
                env_path = _normalize_path(arg.removeprefix("--env-file="))
                preserved_args: tuple[str, ...] = (arg,)
            else:
                env_path = _normalize_path(args[i + 1])
                preserved_args = (arg, args[i + 1])
                skip_next = True

            resolved_env = response_contents.lookup_env_file(env_path)
            if resolved_env is not None:
                env_list.extend(resolved_env)
            elif is_build_flags_env_path(env_path):
                warnings.append(
                    f"Could not resolve Rust env vars for {env_path} via cquery."
                )
                expanded.extend(preserved_args)
            else:
                warnings.append(
                    f"Environment file {env_path} cannot be expanded with queries."
                )
                expanded.extend(preserved_args)
            continue

        if arg.startswith("@"):
            path = _normalize_path(arg[1:])
            resolved_flags = response_contents.lookup_file(path)
            if resolved_flags is not None:
                expanded.extend(resolved_flags)
            elif is_build_flags_response_path(path):
                expanded.append(arg)
                warnings.append(
                    f"Could not resolve flags for custom response file {arg} via cquery."
                )
            else:
                expanded.append(arg)
                warnings.append(
                    f"Standard parameter file {arg} cannot be expanded with queries. "
                )
        else:
            expanded.append(arg)

    return ArgumentsExpansionResult(
        expanded_args=expanded, env_vars=env_list, warnings=warnings
    )
