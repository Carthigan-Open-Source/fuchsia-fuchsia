# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Dependency-free metadata readers for Fuchsia devshell lib files."""

import contextlib
import dataclasses
import importlib
import os
import pathlib
import platform
import re
import sys
import types
from collections.abc import Mapping
from importlib import resources
from typing import Literal, overload

data: types.ModuleType | None
try:
    data = importlib.import_module("data")
except ImportError:
    data = None

_FEATURE_SPEC_LINE_RE = re.compile(r'^"([^"|]+)\|(enabled|disabled)\|(.*)"$')
_HELP_CATEGORY_RE = re.compile(r"^#### +CATEGORY *= *(.*)$")
_HELP_DEPRECATED_RE = re.compile(r"^#### +DEPRECATED")
_PLATFORM_ASSIGN_RE = re.compile(r'^readonly\s+([A-Z0-9_]+)="([^"]+)"')
_PLATFORM_APPEND_RE = re.compile(r'^(PREBUILT_(?:ALL|TOOL)_PATHS)\+="([^"]+)"')
_PLATFORM_VAR_REF_RE = re.compile(r"\$\{([A-Z0-9_]+)\}")

HELP_HEADER = """\
Run Fuchsia development commands. Must be run from a directory
that is contained in a Platform Source Tree.

  For full help, use `fx help --full`.

  For detailed help on any command, use `fx help <command>`.


host shell extensions: (requires "source scripts/fx-env.sh")
  fx-update-path            Add useful tools to the PATH
  fx-set-prompt             Display the current configuration in the shell prompt
"""

HELP_OPTIONS = """
fx help flags: fx help [OPTION]
  --no-contrib      Hide contrib commands (see //tools/devshell/README.md)
  --deprecated      Do not hide deprecated commands
"""

HELP_CATEGORY_ORDER: tuple[str, ...] = (
    "Source tree",
    "Documentation",
    "Build",
    "Device discovery",
    "Device management",
    "Software delivery",
    "Run, inspect and debug",
    "Other",
)
HELP_CATEGORY_ORDER_SET: frozenset[str] = frozenset(HELP_CATEGORY_ORDER)


@dataclasses.dataclass(frozen=True)
class BuiltinDocSpec:
    """Documentation metadata for a built-in Python fx subcommand."""

    name: str
    category: str
    summary: str
    help_text: str
    source_relpath: str


@dataclasses.dataclass(frozen=True)
class OptionalFeature:
    """Metadata for an fx optional feature (--enable/--disable)."""

    name: str
    default_enabled: bool
    description: tuple[str, ...]


BUILTIN_DOCS: Mapping[str, BuiltinDocSpec] = {
    spec.name: spec
    for spec in (
        BuiltinDocSpec(
            name="get-src-dir",
            category="Build",
            summary='print the Fuchsia source directory (checkout root, aka "//")',
            help_text=(
                "usage: fx get-src-dir\n\n"
                "Prints the root directory of the Fuchsia source checkout.\n"
            ),
            source_relpath="tools/devshell/fx_cli/fx_builtins/workspace.py",
        ),
        BuiltinDocSpec(
            name="get-build-dir",
            category="Build",
            summary="print the current fuchsia build directory",
            help_text="equivalent to `fx exec echo ${FUCHSIA_BUILD_DIR}`\n",
            source_relpath="tools/devshell/fx_cli/fx_builtins/workspace.py",
        ),
        BuiltinDocSpec(
            name="registry",
            category="Source tree",
            summary="Manage fx_host_tools.json command registrations.",
            help_text="usage: fx registry [--help]\n",
            source_relpath="tools/devshell/fx_cli/registry.py",
        ),
        BuiltinDocSpec(
            name="use",
            category="Build",
            summary="re-use a previous build directory set up by `fx set`",
            help_text=(
                "usage: fx use DIR\n"
                "   or: fx --dir DIR use\n"
                "   or: fx use\n\n"
                "Switches further `fx` commands to using a different build directory.\n"
                "This only works if `fx --dir DIR set ...` succeeded previously\n"
                "(and DIR has not been removed since).  The next `fx build` or other\n"
                "such command will now refer to DIR.  The previous build directory is\n"
                "left in place, so you can switch back again with `fx use` later.\n\n"
                "fx use without arguments will list the available build directories, naming\n"
                "the current active build directory (if any).\n\n"
                "fx use with `ffx.ui.mode = tui` set will prompt you to choose a build director.\n"
                "ffx.ui.mode can be set using `ffx config set ffx.ui.mode tui`\n"
                "The UI mode for just fx use can be set with e.g.\n"
                "`ffx config set ffx.ui.overrides.fx-use text`\n"
            ),
            source_relpath="tools/devshell/fx_cli/fx_builtins/use.py",
        ),
        BuiltinDocSpec(
            name="list-boards",
            category="Build",
            summary="list boards available for building",
            help_text=(
                "usage: fx list-boards\n\n"
                "Lists all boards that are available for building. These are names that\n"
                "can be passed to `fx set`\n"
            ),
            source_relpath="tools/devshell/fx_cli/fx_builtins/workspace.py",
        ),
        BuiltinDocSpec(
            name="list-products",
            category="Build",
            summary="list products available for building",
            help_text=(
                "usage: fx list-products\n\n"
                "Lists all products that are available for building. These are names that\n"
                "can be passed to `fx set`\n"
            ),
            source_relpath="tools/devshell/fx_cli/fx_builtins/workspace.py",
        ),
        BuiltinDocSpec(
            name="host-tool",
            category="Run, inspect and debug",
            summary="run a host tool produced by the build",
            help_text=(
                "usage: fx host-tool [--no-build] [--print] TOOLNAME [TOOL_ARGS...]\n\n"
                "This looks for a tool named TOOLNAME in fx_host_tools.json first, then falls\n"
                "back to tool_paths.json, and executes it with the provided TOOL_ARGS.\n"
                "   --no-build       does not attempt to build the tool if it does not exist\n"
                "   --print          print the tool path instead of executing it. TOOL_ARGS\n"
                "                    is ignored, but build behaves the same.\n\n"
                "If the tool is not registered in fx_host_tools.json or known to the GN build\n"
                "graph, a proper message will be printed and the script fails.\n"
                "This script is specially useful for other scripts, via fx-command-run,\n"
                "although it can also be used directly by final users.\n\n"
                "The tool will be built if host-tool is being run interactively or invoked by\n"
                "an agent, otherwise an error will be produced if the tool is missing.\n"
            ),
            source_relpath="tools/devshell/fx_cli/fx_builtins/host_tool.py",
        ),
        BuiltinDocSpec(
            name="vendor",
            category="Other",
            summary="forward commands to vendor/*/scripts/devshell",
            help_text="usage: fx vendor <vendor-dir> [command]\n",
            source_relpath="tools/devshell/fx_cli/fx_builtins/vendor.py",
        ),
        BuiltinDocSpec(
            name="metrics",
            category="Other",
            summary="manage collection of metrics in fx tools",
            help_text=(
                "usage:\n"
                " fx metrics\n"
                "      Show what metrics are collected when enabled\n\n"
                " fx metrics status\n"
                "      Show if metrics collection is enabled or disabled\n\n"
                " fx metrics [--log=LOG_FILE] enable\n"
                "      Enable metrics collection in fx tools\n"
                "      --log=<LOG_FILE>  Log all metrics collected to LOG_FILE for\n"
                "                     debugging purposes. The LOG_FILE setting is persisted\n"
                "                     in a config file in the /tmp filesystem and will be\n"
                "                     reset when the user logs out.\n\n"
                " fx metrics disable\n"
                "      Disable metrics collection in fx tools\n\n"
                "If you opt-in to metrics collection, data will be collected and used by\n"
                "Google in accordance with the Google privacy policy\n"
                "(https://policies.google.com/privacy)\n"
            ),
            source_relpath="tools/devshell/fx_cli/fx_builtins/metrics_cmd.py",
        ),
        BuiltinDocSpec(
            name="set",
            category="Build",
            summary="set up a build directory",
            help_text=(
                "usage: fx set PRODUCT.BOARD [--with GNLABEL1,GNLABEL2,...]\n"
                "              [--release] [--args ARG] [--variant VARIANT]\n"
                "              [--with-test GNLABEL1,GNLABEL2,...]\n"
                "\n"
                "where PRODUCT is an entry from `//products` or `//vendor/*/products` and\n"
                "BOARD is an entry from `//boards` or `//vendor/*/boards`. Use the\n"
                "`fx list-products` and `fx list-boards` commands to see a list of\n"
                "possible products and boards (respectively). See the README.md in those\n"
                "directories for a description of the various options.\n"
                "\n"
                "Use `fx --dir BUILD_DIR set` to specify the build directory. If it begins with\n"
                "`//` or `out/` then it's taken as relative to FUCHSIA_DIR. Otherwise it should\n"
                "be an absolute path or a path relative to the current working directory that\n"
                "winds up in `FUCHSIA_DIR/out`. It defaults to `out/default`.\n"
                "\n"
                "This command stores the location of the build directory in the //.fx-build-dir\n"
                "file, which causes subsequent `fx` commands to use that build directory. Use\n"
                "`fx use` to switch build directories.\n"
                "\n"
                "This is a wrapper around running `gn gen --check=system BUILD_DIR --args ...`.\n"
                "If GN fails with an error, `fx set` does not change anything.\n"
                "\n"
                "optional arguments:\n"
                "  --args                Additional argument to pass to gn.  If the --args\n"
                "                        argument is given multiple times, all the specified\n"
                "                        arguments are passed to gn.\n"
                "                        N.B. Arguments must be expressed using GN's syntax.\n"
                "                        In particular this means that for strings they must\n"
                "                        be quoted with double-quotes, and the quoting must\n"
                "                        survive, for example, the shell. Thus when passing\n"
                "                        an argument that takes a string, pass it with\n"
                "                        something like --args=foo='\"bar\"'. E.g.,\n"
                "                        bash$ fx set core.x64 --args=foo='\"bar\"'\n"
                "                        More complicated arguments, e.g., lists, require\n"
                "                        their own special syntax. See GN documentation\n"
                "                        for the syntax of each kind of argument.\n"
                "  --ccache|--no-ccache  Whether to use ccache during the build. Ccache attempts\n"
                "                        to make builds faster by caching build artifacts.\n"
                "                        Defaults to detecting whether the CCACHE_DIR environment\n"
                "                        variable is set to a directory.\n"
                '  --fuzz-with           Pass a sanitizer name, e.g. "--fuzz-with asan" to\n'
                "                        enable ALL supporting fuzzers.  Use --variant for\n"
                '                        individual fuzzers, e.g. "--variant asan-fuzzer/foo".\n'
                "  --rbe-mode            Use a preset RBE configuration.\n"
                "                        Valid options: auto, off, workstation, cloudtop,\n"
                "                        legacy_default, remote_cache_only, low_bandwidth.\n"
                "                        'auto' chooses one of the other options for you.\n"
                "                        See also build/toolchain/rbe_modes.gni for details.\n"
                "                        Default: auto\n"
                "  --cxx-rbe             If set, use reclient (RBE) to remotely compile and\n"
                "                        cache C++ targets.\n"
                "                        This overrides the C++ setting in --rbe-mode.\n"
                "                        Default: enabled on linux-x64, disabled elsewhere.\n"
                "  --link-rbe            If set, use reclient (RBE) to remotely link and\n"
                "                        cache C++ targets.\n"
                "                        This overrides the linking setting in --rbe-mode.\n"
                "                        Default: disabled\n"
                "  --rust-rbe            If set, use the remote backend (RBE) service for\n"
                "                        building and caching Rust targets.\n"
                "                        This overrides the Rust setting in --rbe-mode.\n"
                "                        Default: disabled\n"
                "  --bazel-rbe           If set, allow bazel to build remotely on RBE.\n"
                "                        This overrides the Bazel setting in --rbe-mode.\n"
                "                        Default: disabled\n"
                "  --ide                 Pass --ide=VALUE to gn when generating to create project\n"
                '                        files usable with that IDE. Useful values include "vs"\n'
                '                        for Visual Studio or "xcode" for Xcode.\n'
                "  --json-ide-script     Pass --json-ide-script=python_script to gn which runs\n"
                "                        the given python script after the JSON project file is\n"
                "                        generated when using --ide json. The path to the project\n"
                "                        file is given as the first argument to the script.\n"
                "                        The script may be a path or a gn label.\n"
                "  --compilation-mode    Sets the `compilation_mode` to the specified value.\n"
                '                        Valid values are "release", "balanced", "debug", and "sanitizer".\n'
                '                        Defaults to "balanced".\n'
                "  --release             Shortcut for `--compilation-mode release`.\n"
                "  --balanced            Shortcut for `--compilation-mode balanced`, which is\n"
                '                        less optimized than `"release"`, but still has some\n'
                "                        optimizations enabled.\n"
                "  --debug               Shortcut for `--compilation-mode debug`.\n"
                "  --sanitizer           Shortcut for `--compilation-mode sanitizer`.\n"
                "  --variant             Selects which runtime variant to use (e.g., asan) by\n"
                "                        passing a `select_variant=[VARIANT*,...]` argument\n"
                "                        to gn that collects all the --variant arguments in\n"
                "                        order. Variants are normal builds in most respects,\n"
                "                        but allow users to test different runtime settings\n"
                "                        for either the whole build or for a specific target.\n"
                "                        This can be specified by passing the variant name\n"
                "                        to this argument (e.g. `--variant asan`) for the\n"
                "                        former, or the variant name and the target name\n"
                "                        separated by a slash (e.g. `--variant asan/my_test`)\n"
                "                        for the latter.\n"
                "  --with GNLABEL        Labels of additional packages to include in the\n"
                "                        'universe' set of available packages. These packages\n"
                "                        can be run ephemerally. Multiple labels can be\n"
                "                        provided delimited by commas or the --with argument\n"
                "                        can be provided multiple times.\n"
                "  --with-test  GNLABEL  Labels of additional tests to include in the build.\n"
                "                        When run by 'fx test', these tests are ephemeral. To\n"
                "                        add host tests, either use '--with-host' qualify the\n"
                "                        the label with the host toolchain, or add a group\n"
                "                        which depends on the host tests in the host\n"
                "                        toolchain.  Multiple labels can be provided delimited\n"
                "                        by commas or the '--with-test' argument can be\n"
                "                        provided multiple times.\n"
                "  --with-host GNLABEL   Labels of additional host-only targets to be\n"
                "                        produced by the build. Multiple labels can be\n"
                "                        provided delimited by commas or the --with-host\n"
                "                        argument can be provided multiple times.\n"
                "  --cargo-toml-gen      Enable generation of Cargo.toml files.\n"
                "  --include-clippy[=true|false]  Run clippy as part of `fx build` (defaults to `true`)\n"
                "  --fint-params-path    Used to specify a path to a fint parameters file, as\n"
                "                        selected by `fx repro`. If set, no other flags that\n"
                "                        influence the build configuration should be set.\n"
                "  --assembly-override   Pairs of ASSEMBLY_TARGET=OVERRIDE_TARGET labels to use\n"
                "                        to define the developer assembly overrides targets to\n"
                "                        use with the given assembly target.  Can be provided\n"
                "                        multiple times with different ASSEMBLY_TARGET labels.\n"
                "                        if the 'ASSEMBLY_TARGET=' portion is omitted, the\n"
                '                        "main" assembly for the product will be assumed.\n'
                "  --main-pb             Build label for the main product bundle to work with.\n"
                "                        Useful for multi-product builds.\n"
                "  --no-change-env       Configure the build graph without modifying global .fx-build-dir\n"
                "                        or out/default symlinks. Keep environment pristine.\n"
                "  --prewarm[=true|false], --no-prewarm\n"
                "                        Materialize a pre-warmed build directory via the checkout's\n"
                "                        prewarm hook (e.g. `fx remote-build pull --lkgb`) when the\n"
                "                        target build directory does not yet contain `build.ninja`.\n"
                "                        Falls back to `gn gen` on a clean miss. Can also be enabled\n"
                "                        via `FX_SET_PREWARM=1` or `.fx/config/prewarm` (overridden\n"
                "                        by `--prewarm=false`, `--no-prewarm`, or `FX_SET_PREWARM=0`).\n"
                "\n"
                "Example:\n"
                "\n"
                "  $ fx set core.x64 --with-test //bundles/tests\n"
                "  -> build directory: out/core.x64\n"
                "     board: //boards/x64.gni\n"
                "     product: //products/core.gni\n"
                "     developer_test_labels: //bundles/tests (all test packages)\n"
            ),
            source_relpath="tools/devshell/fx_cli/fx_builtins/set_cmd.py",
        ),
    )
}


def normalize_build_dir(
    fuchsia_dir: pathlib.Path, raw: str
) -> pathlib.Path | None:
    """Normalize a build directory path matching vars.sh:_fx-normalize-build-dir."""
    cleaned = raw.strip().rstrip("/")
    if not cleaned:
        return None
    if cleaned.startswith("//"):
        return fuchsia_dir / cleaned.lstrip("/")
    candidate = pathlib.Path(cleaned)
    return candidate if candidate.is_absolute() else fuchsia_dir / candidate


def find_lib_file(
    fuchsia_dir: pathlib.Path | None, filename: str
) -> pathlib.Path | None:
    """Locate a file under tools/devshell/lib relative to fuchsia_dir or this module."""
    if fuchsia_dir is not None:
        candidate = fuchsia_dir / "tools" / "devshell" / "lib" / filename
        if candidate.is_file():
            return candidate
    rel_candidate = (
        pathlib.Path(__file__).resolve().parent.parent / "lib" / filename
    )
    if rel_candidate.is_file():
        return rel_candidate
    return None


def read_lib_text(fuchsia_dir: pathlib.Path | None, filename: str) -> str:
    """Read UTF-8 text from a devshell lib file, falling back to packaged data."""
    path = find_lib_file(fuchsia_dir, filename)
    if path is not None:
        with contextlib.suppress(OSError):
            return path.read_text(encoding="utf-8", errors="replace")
    if data is not None:
        with contextlib.suppress(FileNotFoundError, OSError, TypeError):
            with resources.files(data).joinpath(filename).open(
                "r", encoding="utf-8"
            ) as f:
                return f.read()
    return ""


def load_agent_env_vars(
    fuchsia_dir: pathlib.Path | None = None,
) -> tuple[str, ...]:
    """Read agent environment variable names from agents.txt and agent_session_ids.txt."""
    seen: set[str] = set()
    env_vars: list[str] = []
    for filename in ("agents.txt", "agent_session_ids.txt"):
        if (
            fuchsia_dir is not None
            and find_lib_file(fuchsia_dir, filename) is None
        ):
            text = read_lib_text(None, filename)
        else:
            text = read_lib_text(fuchsia_dir, filename)
        for raw_line in text.splitlines():
            var = raw_line.strip()
            if var and not var.startswith("#") and var not in seen:
                seen.add(var)
                env_vars.append(var)
    return tuple(env_vars)


def load_optional_features_meta(
    fuchsia_dir: pathlib.Path | None = None,
) -> tuple[OptionalFeature, ...]:
    """Parse optional features metadata from tools/devshell/lib/fx-optional-features.sh."""
    if (
        fuchsia_dir is not None
        and find_lib_file(fuchsia_dir, "fx-optional-features.sh") is None
    ):
        text = read_lib_text(None, "fx-optional-features.sh")
    else:
        text = read_lib_text(fuchsia_dir, "fx-optional-features.sh")
    grouped: dict[str, tuple[bool, list[str]]] = {}
    in_spec = False
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if line.startswith("_FX_OPTIONAL_FEATURES_SPEC=("):
            grouped.clear()
            in_spec = True
            continue
        if in_spec:
            if line.startswith(")"):
                in_spec = False
                continue
            m = _FEATURE_SPEC_LINE_RE.match(line)
            if m:
                name, state_str, desc_line = m.groups()
                default_en = state_str == "enabled"
                if name not in grouped:
                    grouped[name] = (default_en, [desc_line])
                else:
                    grouped[name][1].append(desc_line)
    return tuple(
        OptionalFeature(
            name=name,
            default_enabled=default_en,
            description=tuple(desc_lines),
        )
        for name, (default_en, desc_lines) in grouped.items()
    )


def is_feature_enabled(
    feature: str,
    default_enabled: bool,
    *,
    env: Mapping[str, str] | None = None,
) -> bool:
    """Return True if an fx optional feature is currently enabled."""
    env_map = os.environ if env is None else env
    env_name = f"FUCHSIA_DISABLED_{feature}"
    if env_name not in env_map:
        return default_enabled
    return env_map[env_name] != "1"


def format_global_options(
    cmd_name: str,
    fuchsia_dir: pathlib.Path,
    *,
    env: Mapping[str, str] | None = None,
) -> str:
    """Render the Global fx options block shared by `fx help` and `helpdoc`."""
    lines = [
        "",
        f"Global fx options: fx [OPTION] {cmd_name} ...",
        "  --dir=BUILD_DIR                  Path to the build directory to use when running COMMAND.",
        "  -t|--target DEVICE[:SSH_PORT]    Target a specific device.",
        "                                   DEVICE may be a Fuchsia device name to be resolved using",
        "                                   ffx or an IP address.",
        "                                   An IPv4 address must be specified directly, while an IPv6",
        "                                   need to be surrounded by brackets.",
        "                                   SSH_PORT, if specified, will be used for all commands",
        "                                   that rely on SSH to connect to the device instead of the",
        "                                   default SSH port (22).",
        '                                   Note: See "fx help set-device" for more help and to set',
        "                                   the default device for a BUILD_DIR.",
        "  -i                               Iterative mode. Repeat the command whenever a file is",
        "                                   modified under your Fuchsia directory, not including",
        "                                   out/.",
        "  -x                               Print commands and their arguments as they are executed.",
        "  -xx                              Print extra logging of the fx tool itself (implies -x)",
        "  --no-build                       Skip building registered Bazel/GN host tools; fail if missing.",
        "  --build                          Force building registered Bazel host tools on invocation.",
        "  --invoker=INVOKER                Override the command invoker for metrics and logging.",
    ]
    features = load_optional_features_meta(fuchsia_dir)
    if features:
        lines.append(
            "  --enable|disable=FEATURE  Enable or disable a feature (non-persistent). Valid features:"
        )
        indent = "      "
        for feat in features:
            default_str = "enabled" if feat.default_enabled else "disabled"
            current_str = (
                "enabled"
                if is_feature_enabled(feat.name, feat.default_enabled, env=env)
                else "disabled"
            )
            lines.append(f"{indent}{feat.name}")
            lines.append(
                f"{indent}{indent}(default={default_str}, current={current_str})"
            )
            for dline in feat.description:
                lines.append(f"{indent}{indent}{dline}")
    return "\n".join(lines) + "\n"


def format_redacted_fx_help(
    fuchsia_dir: pathlib.Path,
    *,
    env: Mapping[str, str] | None = None,
) -> str:
    """Render the redacted fx help text embedded in `helpdoc`'s `fx.md`."""
    intro_lines: list[str] = []
    for line in HELP_HEADER.splitlines():
        intro_lines.append(line)
        if not line:
            break
    return (
        "\n".join(intro_lines)
        + HELP_OPTIONS
        + format_global_options("", fuchsia_dir, env=env)
    )


def is_text_file(path: pathlib.Path) -> bool:
    """Return True if path is readable and contains no NUL bytes in its header."""
    try:
        with path.open("rb") as f:
            chunk = f.read(4096)
        return b"\x00" not in chunk
    except OSError:
        return False


def normalize_category_name(
    category: str | None, *, default: str = "unknown category"
) -> str:
    """Normalize a devshell category heading to sentence case."""
    if not category:
        return default
    return category[0].upper() + category[1:].lower()


def parse_legacy_help_metadata(
    file_path: pathlib.Path,
) -> tuple[str | None, str | None, bool]:
    """Extract (summary, normalized_category, deprecated) from a legacy script or .fx file."""
    if not is_text_file(file_path):
        return (None, None, False)
    try:
        raw_lines = file_path.read_text(
            encoding="utf-8", errors="replace"
        ).splitlines()
    except OSError:
        return (None, None, False)
    summary: str | None = None
    category: str | None = None
    deprecated = False
    for line in raw_lines:
        if summary is None and line.startswith("### ") and line[4:]:
            summary = line[4:]
            continue
        if (
            category is None
            and (match := _HELP_CATEGORY_RE.match(line)) is not None
        ):
            # Match awk's FS = " *= *" taking the second field.
            raw_cat = match.group(1).split("=", 1)[0].strip()
            if raw_cat:
                category = normalize_category_name(raw_cat)
            continue
        if _HELP_DEPRECATED_RE.match(line) is not None:
            deprecated = True
    return (summary, category, deprecated)


@overload
def extract_command_help_text(
    script_path: pathlib.Path,
    *,
    build_dir_str: str | None = None,
    fallback_no_help: Literal[True] = True,
) -> str:
    ...


@overload
def extract_command_help_text(
    script_path: pathlib.Path,
    *,
    build_dir_str: str | None = None,
    fallback_no_help: Literal[False],
) -> str | None:
    ...


def extract_command_help_text(
    script_path: pathlib.Path,
    *,
    build_dir_str: str | None = None,
    fallback_no_help: bool = True,
) -> str | None:
    """Extract `## ` documentation comments from a script (matching fx-print-command-help)."""
    try:
        raw_lines = script_path.read_text(
            encoding="utf-8", errors="replace"
        ).splitlines()
    except OSError:
        if fallback_no_help:
            cmd_name = script_path.name.removesuffix(".fx")
            return f"No help found. Try `fx {cmd_name} -h`\n"
        return None
    if not any(line.startswith("## ") for line in raw_lines):
        if fallback_no_help:
            cmd_name = script_path.name.removesuffix(".fx")
            return f"No help found. Try `fx {cmd_name} -h`\n"
        return None
    doc_lines: list[str] = []
    for line in raw_lines:
        if line.startswith("## "):
            text = line[3:]
        elif line == "##":
            text = ""
        else:
            continue
        if build_dir_str is not None:
            text = text.replace("_FX_BUILD_DIR", build_dir_str)
        doc_lines.append(text)
    return "\n".join(doc_lines) + "\n"


def resolve_build_dir(
    fuchsia_dir: pathlib.Path,
    build_dir_override: str | None = None,
    *,
    env: Mapping[str, str] | None = None,
) -> pathlib.Path | None:
    """Resolve the active Fuchsia build directory without invoking bash."""
    env_map = os.environ if env is None else env
    for raw in (
        build_dir_override,
        env_map.get("_FX_BUILD_DIR"),
        env_map.get("FUCHSIA_BUILD_DIR"),
    ):
        if (
            raw is not None
            and (normalized := normalize_build_dir(fuchsia_dir, raw))
            is not None
        ):
            return normalized
    fx_build_dir_file = fuchsia_dir / ".fx-build-dir"
    if fx_build_dir_file.is_file():
        try:
            lines = fx_build_dir_file.read_text(encoding="utf-8").splitlines()
        except (OSError, UnicodeDecodeError):
            return None
        if lines:
            return normalize_build_dir(fuchsia_dir, lines[0])
    return None


def _parse_platform_vars(
    text: str,
    fuchsia_dir: pathlib.Path,
    host_os: str,
    host_cpu: str,
) -> Mapping[str, str]:
    host_platform = f"{host_os}-{host_cpu}"
    env_vars: dict[str, str] = {
        "FUCHSIA_DIR": str(fuchsia_dir),
        "HOST_OS": host_os,
        "HOST_CPU": host_cpu,
        "HOST_PLATFORM": host_platform,
    }
    appended: dict[str, list[str]] = {
        "PREBUILT_ALL_PATHS": [],
        "PREBUILT_TOOL_PATHS": [],
    }
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if (m_assign := _PLATFORM_ASSIGN_RE.match(line)) is not None:
            var_name, val_template = m_assign.groups()
            if var_name.startswith("PREBUILT_"):
                env_vars[var_name] = _PLATFORM_VAR_REF_RE.sub(
                    lambda m: env_vars.get(m.group(1), ""), val_template
                )
            continue
        if (m_append := _PLATFORM_APPEND_RE.match(line)) is not None:
            var_name, val_template = m_append.groups()
            appended[var_name].append(
                _PLATFORM_VAR_REF_RE.sub(
                    lambda m: env_vars.get(m.group(1), ""), val_template
                )
            )
    for var_name, parts in appended.items():
        if parts:
            env_vars[var_name] = "".join(parts)
    return env_vars


def compute_platform_vars(fuchsia_dir: pathlib.Path) -> Mapping[str, str]:
    """Compute platform and PREBUILT_* variables from tools/devshell/lib/platform.sh."""
    host_os = "mac" if sys.platform == "darwin" else "linux"
    machine = platform.machine()
    host_cpu = "arm64" if machine in ("aarch64", "arm64") else "x64"
    text = read_lib_text(fuchsia_dir, "platform.sh")
    initial_parsed: Mapping[str, str] = (
        _parse_platform_vars(text, fuchsia_dir, host_os, host_cpu)
        if text
        else {}
    )
    if initial_parsed.get("PREBUILT_ALL_PATHS"):
        parsed = initial_parsed
    elif fallback_text := read_lib_text(None, "platform.sh"):
        fallback_parsed = _parse_platform_vars(
            fallback_text, fuchsia_dir, host_os, host_cpu
        )
        parsed = {**fallback_parsed, **initial_parsed}
    else:
        parsed = initial_parsed
    if not parsed:
        return {
            "FUCHSIA_DIR": str(fuchsia_dir),
            "HOST_OS": host_os,
            "HOST_CPU": host_cpu,
            "HOST_PLATFORM": f"{host_os}-{host_cpu}",
        }
    return parsed


def compute_prebuilt_all_paths(fuchsia_dir: pathlib.Path) -> str:
    """Compute the colon-separated PREBUILT_ALL_PATHS list from tools/devshell/lib/platform.sh."""
    return compute_platform_vars(fuchsia_dir).get("PREBUILT_ALL_PATHS", "")
