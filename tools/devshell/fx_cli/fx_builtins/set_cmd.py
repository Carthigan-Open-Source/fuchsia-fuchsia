# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Built-in `fx set` entrypoint.

fx_builtins/__init__.py imports every built-in on every `fx` invocation.
Layer 0/1 helpers (set_args, set_prewarm, set_rbe) and protobuf-backed fint
modules (common, set_lib) are imported lazily inside run_set() after
`--help` and host checks so unrelated `fx` commands and `fx set --help` avoid
~250 ms of protobuf wheel zipimport overhead (plus helper import cost).
"""

from __future__ import annotations

import contextlib
import dataclasses
import os
import pathlib
import signal
import sys
import threading
from collections.abc import Callable, Iterator, Mapping, Sequence
from typing import TYPE_CHECKING, Any, TextIO

from . import common

# Guard helper and proto imports behind TYPE_CHECKING to avoid loading
# set_args/set_prewarm/protobuf (~250 ms warm pycache) on every `fx` call.
if TYPE_CHECKING:
    import set_args
    from tools.integration.fint.proto import context_pb2, static_pb2

_PRODUCT_BUNDLES_FILE = "product_bundles.json"


class _SignalInterrupt(KeyboardInterrupt):
    """Raised on SIGTERM so subprocesses tear down via BaseException handlers."""

    def __init__(self, signum: int) -> None:
        super().__init__()
        self.signum = signum


@dataclasses.dataclass(frozen=True)
class _ProductBundleEntry:
    """Validated entry from product_bundles.json."""

    name: str
    label: str

    @classmethod
    def from_json(
        cls, raw: object, pb_path: pathlib.Path
    ) -> _ProductBundleEntry:
        if not isinstance(raw, dict):
            raise RuntimeError(
                f"failed to parse {pb_path}: expected object entries"
            )
        entry_name = raw.get("name", "")
        if not isinstance(entry_name, str):
            raise RuntimeError(
                f"failed to parse {pb_path}: expected string bundle name"
            )
        label = raw.get("label", "")
        if not isinstance(label, str):
            raise RuntimeError(
                f"failed to parse {pb_path}: expected string bundle label"
            )
        return cls(name=entry_name, label=label)

    @property
    def label_without_toolchain(self) -> str:
        return self.label.split("(", 1)[0]


def _has_help_flag(args: Sequence[str]) -> bool:
    """Return whether -h or --help appears before `--`."""
    for arg in args:
        if arg == "--":
            return False
        if arg in ("-h", "--help"):
            return True
    return False


def _resolve_product_bundle_name(
    checkout_dir: pathlib.Path,
    build_dir: pathlib.Path,
    name: str,
) -> str:
    """Resolve a product bundle name from product_bundles.json to a GN label."""
    import json

    pb_path = checkout_dir / build_dir / _PRODUCT_BUNDLES_FILE
    try:
        bundles = json.loads(pb_path.read_text(encoding="utf-8"))
    except OSError as exc:
        raise RuntimeError(f"failed to read {pb_path}: {exc}") from exc
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"failed to parse {pb_path}: {exc}") from exc

    if not isinstance(bundles, list):
        raise RuntimeError(f"failed to parse {pb_path}: expected a JSON list")

    entries = [_ProductBundleEntry.from_json(raw, pb_path) for raw in bundles]
    for entry in entries:
        if entry.name == name:
            return entry.label_without_toolchain

    available = sorted(entry.name for entry in entries)
    avail_text = "\n  ".join(available)
    raise ValueError(
        f'product bundle "{name}" not found in {pb_path}\n'
        f"Available product bundles:\n  {avail_text}"
    )


def _execute_set(
    args: set_args.SetArgs,
    static_spec: static_pb2.Static,
    context_spec: context_pb2.Context,
    unresolved_main_pb: str,
    *,
    format_args_fn: Callable[..., str],
    fint_set_fn: Callable[..., Any],
    use_fn: Callable[[str], int],
    prewarm_runner: Callable[..., None] | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> None:
    """Execute optional prewarm, single- or two-pass fint set, and `fx use`."""
    import set_prewarm

    out = sys.stdout if stdout is None else stdout
    err = sys.stderr if stderr is None else stderr
    runner = (
        set_prewarm.default_prewarm_runner
        if prewarm_runner is None
        else prewarm_runner
    )

    run_fint_set = True
    if args.prewarm != set_prewarm.PrewarmMode.OFF:
        if set_prewarm.try_prewarm_build_dir(
            args,
            static_spec,
            context_spec,
            unresolved_main_pb,
            format_args_fn,
            runner,
            stdout=out,
            stderr=err,
        ):
            run_fint_set = False

    if run_fint_set:
        if not unresolved_main_pb:
            fint_set_fn(
                static_spec,
                context_spec,
                args.skip_local_args,
                args.assembly_override_strings,
            )
        else:
            # First pass without assembly overrides to emit product_bundles.json.
            fint_set_fn(
                static_spec,
                context_spec,
                args.skip_local_args,
                (),
            )

            label = _resolve_product_bundle_name(
                pathlib.Path(args.checkout_dir),
                pathlib.Path(args.build_dir),
                unresolved_main_pb,
            )
            static_spec.main_pb_label = label

            fint_set_fn(
                static_spec,
                context_spec,
                args.skip_local_args,
                args.assembly_override_strings,
            )

            print(
                f"\n[Tip]: Pass the full label (e.g. `--main-pb {label}`) to "
                "skip the extra gn gen pass, and speed up `fx set`.",
                file=out,
            )

    if not args.no_change_env:
        build_path = pathlib.Path(context_spec.build_dir)
        checkout_path = pathlib.Path(context_spec.checkout_dir)
        rel_build_dir = str(build_path.relative_to(checkout_path, walk_up=True))
        use_rc = use_fn(rel_build_dir)
        if use_rc == 130:
            raise KeyboardInterrupt
        if use_rc == 128 + signal.SIGTERM:
            raise _SignalInterrupt(signal.SIGTERM)
        if use_rc != 0:
            raise RuntimeError(
                f"failed to set build directory: exit status {use_rc}"
            )


@contextlib.contextmanager
def _scoped_env(updates: Mapping[str, str]) -> Iterator[None]:
    """Temporarily apply os.environ updates and restore prior values on exit."""
    previous: dict[str, str | None] = {
        key: os.environ.get(key) for key in updates
    }
    os.environ.update(updates)
    try:
        yield
    finally:
        for key, prev in previous.items():
            if prev is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = prev


@contextlib.contextmanager
def _scoped_sigterm_handler() -> Iterator[None]:
    """Install a SIGTERM handler on the main thread and restore it on exit."""
    if threading.current_thread() is not threading.main_thread():
        yield
        return

    def _handle_sigterm(signum: int, _frame: Any) -> None:
        raise _SignalInterrupt(signum)

    prev_handler = signal.signal(signal.SIGTERM, _handle_sigterm)
    try:
        yield
    finally:
        signal.signal(signal.SIGTERM, prev_handler)


@contextlib.contextmanager
def _scoped_fint_logging(level: int, stream: TextIO) -> Iterator[None]:
    """Configure stdlib logging for tools.integration.fint and restore on exit."""
    import logging

    logger = logging.getLogger("tools.integration.fint")
    prev_level = logger.level
    prev_propagate = logger.propagate
    handler = logging.StreamHandler(stream)
    handler.setFormatter(logging.Formatter("fint %(message)s"))
    logger.addHandler(handler)
    logger.setLevel(level)
    logger.propagate = False
    try:
        yield
    finally:
        logger.removeHandler(handler)
        logger.setLevel(prev_level)
        logger.propagate = prev_propagate


def _normalize_global_dir(
    fuchsia_dir: pathlib.Path, build_dir_override: str
) -> str:
    cleaned = build_dir_override.rstrip("/")
    if cleaned.startswith("//"):
        return str(fuchsia_dir / cleaned.lstrip("/"))
    return cleaned


def run_set(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    build_dir_override: str | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Built-in implementation of `fx set`."""
    out = sys.stdout if stdout is None else stdout
    err = sys.stderr if stderr is None else stderr

    if _has_help_flag(args):
        import metadata

        out.write(metadata.BUILTIN_DOCS["set"].help_text)
        out.write("\nFor global options, try `fx help`.\n")
        return 0

    if sys.platform == "darwin":
        common.fx_error("Building Fuchsia on macOS is not supported.", err)
        return 1

    # Lazy-import set helpers and fint modules after --help/host checks.
    # Zipimporting the vendored protobuf wheel adds ~250 ms warm pycache
    # overhead on linux-x64, so keeping these out of module scope avoids adding
    # latency to unrelated `fx` commands (~104 ms baseline for `fx get-src-dir`)
    # and `fx set --help`.
    import logging
    import subprocess

    import metrics
    import set_args
    import set_prewarm
    import set_rbe

    env = dict(os.environ)
    env[set_args.CHECKOUT_DIR_ENV_VAR] = str(fuchsia_dir)
    if build_dir_override is not None:
        env[set_args.BUILD_DIR_ENV_VAR] = _normalize_global_dir(
            fuchsia_dir, build_dir_override
        )

    try:
        with _scoped_sigterm_handler():
            try:
                parsed = set_args.parse_args_and_env(
                    args,
                    env,
                    global_dir_set=build_dir_override is not None,
                    stdout=out,
                    stderr=err,
                    is_internal_hostname_fn=metrics.is_internal_hostname,
                )
            except (OSError, ValueError) as exc:
                common.fx_error(str(exc), err)
                return 1

            checkout_path = pathlib.Path(parsed.checkout_dir)

            # Record on-demand prebuilt dependencies matching tools/devshell/set's
            # `#### PREBUILTS=${PREBUILT_GN} ${PREBUILT_NINJA} ${PREBUILT_PYTHON3}`.
            platform_vars = common.compute_platform_vars(fuchsia_dir)
            var_map = {**os.environ, **platform_vars}
            prebuilt_items = tuple(
                val
                for name in (
                    "PREBUILT_GN",
                    "PREBUILT_NINJA",
                    "PREBUILT_PYTHON3",
                )
                if (val := var_map.get(name, ""))
            )
            if prebuilt_items:
                try:
                    common.ensure_prebuilts(fuchsia_dir, prebuilt_items)
                except (OSError, ValueError) as exc:
                    common.fx_error(str(exc), err)
                    return 1

            # tools.integration.fint.common imports protobuf_support to bootstrap the
            # vendored protobuf wheel once at module import.
            try:
                fint_common, set_lib = set_args.import_fint_modules(fuchsia_dir)
                from google.protobuf import text_format
                from tools.integration.fint.proto import context_pb2
            except (
                ImportError,
                OSError,
                RuntimeError,
                subprocess.SubprocessError,
            ) as exc:
                common.fx_error(f"Failed to load fint modules: {exc}", err)
                return 1

            log_level = logging.DEBUG if parsed.verbose else logging.ERROR
            env_updates: dict[str, str] = {
                set_args.CHECKOUT_DIR_ENV_VAR: str(fuchsia_dir)
            }
            if parsed.no_change_env:
                env_updates["FX_NO_ENV_SYMLINK"] = "1"

            try:
                with _scoped_env(env_updates):
                    try:
                        can_use_rbe = set_rbe.can_access_rbe(checkout_path)
                    except (OSError, subprocess.SubprocessError):
                        print(
                            "Unable to determine RBE access, assuming False.",
                            file=out,
                        )
                        can_use_rbe = False

                    unresolved_main_pb = ""
                    if set_prewarm.is_unresolved_main_pb(parsed.main_pb_label):
                        unresolved_main_pb = parsed.main_pb_label
                        parsed.main_pb_label = ""

                    if not parsed.fint_params_path:
                        static_spec = set_args.construct_static_spec(
                            checkout_path, parsed, can_use_rbe, stdout=out
                        )
                    else:
                        params_path = pathlib.Path(parsed.fint_params_path)
                        if not params_path.is_absolute():
                            params_path = checkout_path / params_path
                        try:
                            static_spec = fint_common.load_static_spec(
                                params_path
                            )
                        except (OSError, text_format.ParseError) as exc:
                            common.fx_error(
                                f"Failed to load fint params file {params_path}: {exc}",
                                err,
                            )
                            return 1
                        static_spec.gn_args.extend(parsed.gn_args)
                        static_spec = set_rbe.apply_rbe_settings(
                            static_spec, parsed, can_use_rbe, stdout=out
                        )

                    context_spec = context_pb2.Context(
                        checkout_dir=parsed.checkout_dir,
                        build_dir=str(checkout_path / parsed.build_dir),
                    )

                    def _invoke_use(rel_dir: str) -> int:
                        use_builtin = common.BUILTINS["use"]
                        return use_builtin.handler(
                            fuchsia_dir, (rel_dir,), stdout=out, stderr=err
                        )

                    def _invoke_fint_set(*fint_args: Any) -> Any:
                        with contextlib.ExitStack() as stack:
                            if out is not sys.stdout:
                                stack.enter_context(
                                    contextlib.redirect_stdout(out)
                                )
                            if err is not sys.stderr:
                                stack.enter_context(
                                    contextlib.redirect_stderr(err)
                                )
                            return set_lib.run_set(*fint_args)

                    with _scoped_fint_logging(log_level, err):
                        _execute_set(
                            parsed,
                            static_spec,
                            context_spec,
                            unresolved_main_pb,
                            format_args_fn=set_lib.format_args,
                            fint_set_fn=_invoke_fint_set,
                            use_fn=_invoke_use,
                            stdout=out,
                            stderr=err,
                        )

                    # Verify RBE credentials/prerequisites if RBE is enabled. When
                    # --no-change-env is set, point _FX_BUILD_DIR at the newly configured
                    # build directory so tools/devshell/rbe (via fx-build-dir-if-present)
                    # checks it instead of the previously active .fx-build-dir.
                    rbe_build_dir_override: str | None = None
                    rbe_env_updates: dict[str, str] = {}
                    if parsed.no_change_env:
                        rbe_env_updates[
                            set_args.BUILD_DIR_ENV_VAR
                        ] = context_spec.build_dir
                        rbe_build_dir_override = context_spec.build_dir
                    with _scoped_env(rbe_env_updates):
                        return common.dispatch_subcommand(
                            fuchsia_dir,
                            "rbe",
                            ("preflight",),
                            build_dir_override=rbe_build_dir_override,
                            stdout=out,
                            stderr=err,
                        )
            except (set_lib.SetError, ValueError, RuntimeError) as exc:
                common.fx_error(str(exc), err)
                return 1
            except OSError as exc:
                common.fx_error(f"I/O error during fx set: {exc}", err)
                return 1
            except subprocess.SubprocessError as exc:
                common.fx_error(f"Subprocess failed during fx set: {exc}", err)
                return 1
    except _SignalInterrupt as exc:
        return 128 + exc.signum
    except KeyboardInterrupt:
        return 130
