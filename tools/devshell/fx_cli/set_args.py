# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Argument parsing, nudges, and fint.Static construction for `fx set`.

Imported lazily from fx_builtins/set_cmd.py only when `fx set` runs.
"""

from __future__ import annotations

import argparse
import contextlib
import csv
import dataclasses
import os
import pathlib
import socket
import subprocess
import sys
from collections.abc import Callable, Mapping, Sequence
from typing import TYPE_CHECKING, Any, NoReturn, TextIO

import metadata
import set_prewarm
import set_rbe

# Guard protobuf imports behind TYPE_CHECKING so invalid CLI invocations fail
# fast without paying the ~250 ms protobuf wheel import; construct_static_spec()
# imports tools.integration.fint.{common,set_lib} via import_fint_modules() once
# args validate.
if TYPE_CHECKING:
    from tools.integration.fint.proto import static_pb2

CCACHE_DIR_ENV_VAR = "CCACHE_DIR"
CHECKOUT_DIR_ENV_VAR = "FUCHSIA_DIR"
BUILD_DIR_ENV_VAR = "_FX_BUILD_DIR"
GLOBAL_BUILD_DIR_ENV_VAR = "FUCHSIA_BUILD_DIR_FROM_FX"
SYMLINK_BUILD_DIR = "out/default"
DEFAULT_RBE_MODE = "auto"
DEFAULT_COMPILATION_MODE = "balanced"

# LINT.IfChange(compilation_mode)
_COMPILATION_MODES = ("release", "debug", "balanced", "sanitizer")
# LINT.ThenChange(//tools/integration/fint/set_lib.py:compilation_mode)

# Boolean flags registered with argparse.BooleanOptionalAction (supporting
# --flag, --no-flag, and documented --flag=true / --flag=false syntax such as
# --include-clippy=false and --prewarm=false).
_BOOL_FLAGS: tuple[tuple[str, str, bool | None], ...] = (
    ("skip-local-args", "skip_local_args", False),
    ("verbose", "verbose", False),
    ("include-clippy", "include_clippy", None),
    ("rust-rbe", "enable_rust_rbe", False),
    ("link-rbe", "enable_link_rbe", False),
    ("bazel-rbe", "enable_bazel_rbe", False),
    ("cargo-toml-gen", "cargo_toml_gen", False),
)
# Include "prewarm" so _normalize_bool_equals rewrites --prewarm=true|false to
# --prewarm / --no-prewarm for the mutually exclusive prewarm_group below.
_BOOL_FLAG_NAMES = frozenset(name for name, _, _ in _BOOL_FLAGS) | {"prewarm"}

_CSV_LIST_FLAGS: tuple[tuple[str, str], ...] = (
    ("json-ide-script", "json_ide_scripts"),
    ("with", "target_labels"),
    ("with-host", "host_labels"),
    ("with-test", "test_labels"),
    ("variant", "variants"),
    ("fuzz-with", "fuzz_sanitizers"),
    ("ide", "ide_files"),
    ("assembly-override", "assembly_override_strings"),
)


@dataclasses.dataclass
class SetArgs:
    """Parsed arguments and environment configuration for `fx set`."""

    verbose: bool = False
    fint_params_path: str = ""
    checkout_dir: str = ""
    build_dir: str = ""
    skip_local_args: bool = False
    no_change_env: bool = False
    prewarm: set_prewarm.PrewarmMode = set_prewarm.PrewarmMode.OFF

    board: str = ""
    product: str = ""
    use_ccache: bool = False
    no_ccache: bool = False
    ccache_dir: str = ""

    rbe_mode: str = DEFAULT_RBE_MODE
    enable_rust_rbe: bool = False
    enable_link_rbe: bool = False
    enable_bazel_rbe: bool = False
    enable_cxx_rbe: bool = False

    main_pb_label: str = ""
    include_clippy: bool = True
    compilation_mode: str = DEFAULT_COMPILATION_MODE
    cargo_toml_gen: bool = False

    json_ide_scripts: list[str] = dataclasses.field(default_factory=list)
    target_labels: list[str] = dataclasses.field(default_factory=list)
    host_labels: list[str] = dataclasses.field(default_factory=list)
    test_labels: list[str] = dataclasses.field(default_factory=list)
    variants: list[str] = dataclasses.field(default_factory=list)
    fuzz_sanitizers: list[str] = dataclasses.field(default_factory=list)
    ide_files: list[str] = dataclasses.field(default_factory=list)
    gn_args: list[str] = dataclasses.field(default_factory=list)
    assembly_override_strings: list[str] = dataclasses.field(
        default_factory=list
    )


class _RaisingArgumentParser(argparse.ArgumentParser):
    """ArgumentParser that raises ValueError instead of exiting the process."""

    def error(self, message: str) -> NoReturn:
        raise ValueError(message)


class _CsvExtendAction(argparse.Action):
    """Append CSV-split tokens from a repeatable flag."""

    def __call__(
        self,
        parser: argparse.ArgumentParser,
        namespace: argparse.Namespace,
        values: Any,
        option_string: str | None = None,
    ) -> None:
        del parser, option_string
        raw = str(values)
        if raw:
            getattr(namespace, self.dest).extend(next(csv.reader([raw]), []))


def _parse_bool(name: str, raw: str) -> bool:
    """Parse a case-insensitive true/false boolean flag value."""
    lowered = raw.lower()
    if lowered == "true":
        return True
    if lowered == "false":
        return False
    raise ValueError(
        f'invalid boolean value "{raw}" for "--{name}" (expected true or false)'
    )


def _normalize_bool_equals(args: Sequence[str]) -> list[str]:
    """Rewrite `--flag=true|false` to `--flag` / `--no-flag` for argparse.

    Preserves documented `--flag=true|false` syntax (such as
    `--include-clippy=false` and `--prewarm=false`) alongside native
    `BooleanOptionalAction` `--no-*` flags.
    """
    normalized: list[str] = []
    for idx, token in enumerate(args):
        if token == "--":
            normalized.extend(args[idx:])
            break
        if token.startswith("--") and "=" in token:
            name, raw_val = token[2:].split("=", 1)
            if name in _BOOL_FLAG_NAMES:
                normalized.append(
                    f"--{name}"
                    if _parse_bool(name, raw_val)
                    else f"--no-{name}"
                )
                continue
        normalized.append(token)
    return normalized


def _build_arg_parser() -> _RaisingArgumentParser:
    parser = _RaisingArgumentParser(
        prog="fx set",
        allow_abbrev=False,
        add_help=False,
    )
    parser.set_defaults(
        compilation_mode=DEFAULT_COMPILATION_MODE,
        enable_cxx_rbe=False,
    )
    for name, dest, default in _BOOL_FLAGS:
        parser.add_argument(
            f"--{name}",
            action=argparse.BooleanOptionalAction,
            default=default,
            dest=dest,
        )
    parser.add_argument("--no-change-env", action="store_true", default=False)

    prewarm_group = parser.add_mutually_exclusive_group()
    prewarm_group.add_argument(
        "--prewarm", action="store_true", dest="prewarm", default=None
    )
    prewarm_group.add_argument(
        "--no-prewarm", action="store_false", dest="prewarm", default=None
    )

    ccache_group = parser.add_mutually_exclusive_group()
    ccache_group.add_argument(
        "--ccache", action="store_true", default=False, dest="use_ccache"
    )
    ccache_group.add_argument(
        "--no-ccache", action="store_true", default=False, dest="no_ccache"
    )

    cxx_rbe_group = parser.add_mutually_exclusive_group()
    cxx_rbe_group.add_argument(
        "--cxx-rbe", action="store_true", dest="enable_cxx_rbe"
    )
    cxx_rbe_group.add_argument(
        "--no-cxx-rbe", action="store_false", dest="enable_cxx_rbe"
    )

    parser.add_argument("--dir", default=None, dest="build_dir")
    parser.add_argument("--fint-params-path", default="")
    parser.add_argument("--rbe-mode", default=DEFAULT_RBE_MODE)
    parser.add_argument("--main-pb", default="", dest="main_pb_label")

    mode_group = parser.add_mutually_exclusive_group()
    mode_group.add_argument(
        "--compilation-mode",
        choices=_COMPILATION_MODES,
        dest="compilation_mode",
    )
    for mode in _COMPILATION_MODES:
        mode_group.add_argument(
            f"--{mode}",
            action="store_const",
            const=mode,
            dest="compilation_mode",
        )

    for name, dest in _CSV_LIST_FLAGS:
        parser.add_argument(
            f"--{name}",
            action=_CsvExtendAction,
            default=[],
            dest=dest,
        )
    # Unlike CSV list flags, --args preserves commas inside GN expressions.
    parser.add_argument("--args", action="append", default=[], dest="gn_args")
    parser.add_argument("positionals", nargs="*")
    return parser


def import_fint_modules(
    fuchsia_dir: pathlib.Path | None = None,
) -> tuple[Any, Any]:
    """Lazily import fint (common, set_lib), bootstrapping protobuf once."""
    try:
        from tools.integration.fint import common as fint_common
        from tools.integration.fint import set_lib

        return fint_common, set_lib
    except ImportError:
        pass

    # Prefer absolute() before resolve() so Bazel runfiles stay ahead of the
    # source checkout when invoked via symlinks.
    here = pathlib.Path(__file__)
    candidates: list[pathlib.Path] = [
        here.absolute().parents[3],
        here.resolve().parents[3],
    ]
    if fuchsia_dir is not None:
        candidates.append(fuchsia_dir)
    for root in candidates:
        if (root / "tools" / "integration" / "fint" / "set_lib.py").is_file():
            root_str = str(root)
            if root_str not in sys.path:
                sys.path.insert(0, root_str)
            break

    from tools.integration.fint import common as fint_common
    from tools.integration.fint import set_lib

    return fint_common, set_lib


def is_nudge_on(env: Mapping[str, str], nudge: str) -> bool:
    """Query host-tools/ffx directly for ffx.ui.nudges.<nudge>, defaulting to True."""
    checkout_dir = env.get(CHECKOUT_DIR_ENV_VAR, "")
    if not checkout_dir:
        return True
    active_bdir = metadata.resolve_build_dir(
        pathlib.Path(checkout_dir), env=env
    )
    if active_bdir is None:
        return True
    ffx_bin = active_bdir / "host-tools" / "ffx"
    if not (ffx_bin.is_file() and os.access(ffx_bin, os.X_OK)):
        return True
    try:
        proc = subprocess.run(
            (str(ffx_bin), "config", "get", f"ffx.ui.nudges.{nudge}"),
            cwd=checkout_dir,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            check=False,
        )
    except OSError:
        return True
    if proc.returncode != 0:
        return True
    return proc.stdout.strip().lower() == "true"


def parse_args_and_env(
    args: Sequence[str],
    env: Mapping[str, str],
    *,
    global_dir_set: bool = False,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
    is_internal_hostname_fn: Callable[[str], bool] | None = None,
) -> SetArgs:
    """Parse `fx set` CLI arguments and environment variables."""
    out = sys.stdout if stdout is None else stdout
    err = sys.stderr if stderr is None else stderr

    checkout_dir = env.get(CHECKOUT_DIR_ENV_VAR, "")
    if not checkout_dir:
        raise ValueError(f"{CHECKOUT_DIR_ENV_VAR} env var must be set")
    checkout_path = pathlib.Path(checkout_dir)

    ns = _build_arg_parser().parse_args(_normalize_bool_equals(args))

    if (
        global_dir_set or env.get(GLOBAL_BUILD_DIR_ENV_VAR)
    ) and ns.build_dir is not None:
        raise ValueError(
            "cannot specify --dir both as global flag and as subcommand flag"
        )

    build_dir = (
        ns.build_dir
        if ns.build_dir is not None
        else env.get(BUILD_DIR_ENV_VAR, "")
    )
    if build_dir:
        build_path = pathlib.Path(build_dir)
        if build_path.is_absolute():
            if (
                not build_path.is_relative_to(checkout_path)
                or build_path == checkout_path
            ):
                raise ValueError(
                    f'build dir "{build_dir}" is not under checkout dir '
                    f'"{checkout_dir}"'
                )
            build_dir = str(build_path.relative_to(checkout_path))

    cmd = SetArgs(
        verbose=ns.verbose,
        fint_params_path=ns.fint_params_path,
        checkout_dir=checkout_dir,
        build_dir=build_dir,
        skip_local_args=ns.skip_local_args,
        no_change_env=ns.no_change_env,
        prewarm=set_prewarm.resolve_prewarm_mode(
            ns.prewarm,
            checkout_path,
            env,
            stderr=err,
        ),
        use_ccache=ns.use_ccache,
        no_ccache=ns.no_ccache,
        ccache_dir=env.get(CCACHE_DIR_ENV_VAR, ""),
        rbe_mode=ns.rbe_mode,
        enable_rust_rbe=ns.enable_rust_rbe,
        enable_link_rbe=ns.enable_link_rbe,
        enable_bazel_rbe=ns.enable_bazel_rbe,
        enable_cxx_rbe=ns.enable_cxx_rbe,
        main_pb_label=ns.main_pb_label,
        include_clippy=True if ns.include_clippy is None else ns.include_clippy,
        compilation_mode=ns.compilation_mode,
        cargo_toml_gen=ns.cargo_toml_gen,
        json_ide_scripts=ns.json_ide_scripts,
        target_labels=ns.target_labels,
        host_labels=ns.host_labels,
        test_labels=ns.test_labels,
        variants=ns.variants,
        fuzz_sanitizers=ns.fuzz_sanitizers,
        ide_files=ns.ide_files,
        gn_args=ns.gn_args,
        assembly_override_strings=ns.assembly_override_strings,
    )

    if cmd.prewarm == set_prewarm.PrewarmMode.EXPLICIT:
        unresolved = (
            cmd.main_pb_label
            if set_prewarm.is_unresolved_main_pb(cmd.main_pb_label)
            else ""
        )
        err_msg, _ = set_prewarm.prewarm_flag_conflict(cmd, unresolved)
        if err_msg:
            raise ValueError(err_msg)

    def _unlink_default_symlink_if_needed() -> None:
        if cmd.build_dir == SYMLINK_BUILD_DIR:
            user_path = checkout_path / cmd.build_dir
            if user_path.is_symlink():
                user_path.unlink()

    if cmd.fint_params_path:
        if not cmd.build_dir:
            raise ValueError(
                "build directory must be set (e.g. through --dir) when "
                "--fint-params-path is set"
            )
        _unlink_default_symlink_if_needed()
        return cmd

    if cmd.enable_cxx_rbe and cmd.use_ccache:
        raise ValueError("--cxx-rbe and --ccache are mutually exclusive")

    if not ns.positionals:
        raise ValueError("missing a PRODUCT.BOARD argument")
    if len(ns.positionals) > 1:
        raise ValueError("only one positional PRODUCT.BOARD argument allowed")

    product_dot_board: str = ns.positionals[0]
    parts = product_dot_board.split(".")
    if len(parts) != 2:
        raise ValueError(
            f'unable to parse PRODUCT.BOARD: "{product_dot_board}"'
        )
    cmd.product, cmd.board = parts

    if not cmd.build_dir:
        if any("/" in v for v in cmd.variants):
            raise ValueError(
                "Variant builds cannot be automatically named. "
                "Please specify a directory name with fx --dir"
            )
        name_components = [
            product_dot_board,
            *cmd.variants,
            cmd.compilation_mode,
        ]
        cmd.build_dir = str(pathlib.Path("out") / "-".join(name_components))

    _unlink_default_symlink_if_needed()

    lines = [f"The build directory for this build is {cmd.build_dir}"]

    if ns.include_clippy is None and cmd.variants:
        lines.append(
            "Warning: auto-disabling Clippy due to variant selection "
            "(see https://fxbug.dev/396658029)"
        )
        cmd.include_clippy = False

    hostname = ""
    with contextlib.suppress(OSError):
        hostname = socket.gethostname()

    is_virtual = hostname.endswith("c.googlers.com")
    is_internal = is_virtual or (
        is_internal_hostname_fn is not None
        and is_internal_hostname_fn(hostname)
    )
    if (
        is_internal
        and (os.cpu_count() or 0) < 96
        and is_nudge_on(env, "cpu_cores")
    ):
        verb = "resize" if is_virtual else "upgrade"
        lines.append(
            f"[Nudge] For faster builds, {verb} your machine to at least 96 cores."
        )
        lines.append(
            "(Silence nudge with `ffx config set ffx.ui.nudges.cpu_cores false`)"
        )

    if cmd.compilation_mode == "release" and is_nudge_on(env, "balanced"):
        lines.append(
            "[Nudge] You have set --release, consider --balanced: "
            "https://fuchsia.dev/fuchsia-src/development/build/overview#quick_comparison"
        )
        lines.append(
            "(Silence nudge with `ffx config set ffx.ui.nudges.balanced false`)"
        )

    out.write("\n".join(lines) + "\n")
    return cmd


def fuzzer_variants(sanitizer: str) -> list[str]:
    """Return GN select_variant scopes for enabling a sanitizer on fuzzers."""
    return [
        f'{{variant="{sanitizer}-fuzzer" target_type=["fuzzer_engine"]}}',
        f'{{variant="{sanitizer}-fuzzer" target_type=["executable"]}}',
        f'{{variant="{sanitizer}" label=["//sdk/lib/fdio"]}}',
    ]


def find_gni_file(
    checkout_dir: pathlib.Path,
    dirname: pathlib.Path,
    basename: str,
) -> str:
    """Find <dirname>/<basename>.gni preferring sorted vendor/* overlays."""
    filename = f"{basename}.gni"
    candidates = [
        *sorted((checkout_dir / "vendor").glob(f"*/{dirname}/{filename}")),
        checkout_dir / dirname / filename,
    ]
    for path in candidates:
        if path.is_file():
            return str(path.relative_to(checkout_dir))
    raise FileNotFoundError(f"no such file {filename}")


def construct_static_spec(
    checkout_dir: pathlib.Path,
    args: SetArgs,
    can_use_rbe: bool,
    *,
    stdout: TextIO | None = None,
) -> static_pb2.Static:
    """Build a fint.Static protobuf message from parsed SetArgs."""
    _, set_lib = import_fint_modules(checkout_dir)
    from tools.integration.fint.proto import static_pb2

    product_path: str | None = None
    for subdir in (pathlib.Path("products"), pathlib.Path("products/tests")):
        with contextlib.suppress(FileNotFoundError):
            product_path = find_gni_file(checkout_dir, subdir, args.product)
            break
    if product_path is None:
        raise ValueError(f'no such product "{args.product}"')

    try:
        board_path = find_gni_file(
            checkout_dir, pathlib.Path("boards"), args.board
        )
    except FileNotFoundError as exc:
        raise ValueError(f'no such board: "{args.board}"') from exc

    mode_map: dict[str, static_pb2.Static.CompilationMode] = {
        mode.value: proto_mode
        for proto_mode, mode in set_lib.COMPILATION_MODE_MAP.items()
    }
    compilation_mode = mode_map[args.compilation_mode]

    variants = list(args.variants)
    for sanitizer in args.fuzz_sanitizers:
        variants.extend(fuzzer_variants(sanitizer))

    gn_args = list(args.gn_args)
    if args.include_clippy:
        gn_args.append("include_clippy=true")

    host_labels = list(args.host_labels)
    if args.cargo_toml_gen:
        host_labels.append("//build/rust:cargo_toml_gen")

    static_spec = static_pb2.Static(
        board=board_path,
        product=product_path,
        main_pb_label=args.main_pb_label,
        compilation_mode=compilation_mode,
        target_labels=[*args.target_labels, *args.test_labels],
        host_labels=host_labels,
        variants=variants,
        gn_args=gn_args,
        rust_rbe_enable=args.enable_rust_rbe,
        link_rbe_enable=args.enable_link_rbe,
        bazel_rbe_enable=args.enable_bazel_rbe,
        ide_files=list(args.ide_files),
        json_ide_scripts=list(args.json_ide_scripts),
        export_rust_project=True,
    )
    return set_rbe.apply_rbe_settings(
        static_spec,
        args,
        can_use_rbe,
        stdout=stdout,
    )
