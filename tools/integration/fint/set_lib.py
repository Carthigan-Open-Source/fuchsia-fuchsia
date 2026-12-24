# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Core business logic for `fint set`.

Operates directly on the generated protobuf messages in
tools.integration.fint.proto. Importing common bootstraps google.protobuf once
at module load (via protobuf_support); CLI frontends (such as fint_set.py)
import this module lazily when needed.
"""

import enum
import json
import logging
import pathlib
import random
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Callable, Mapping, Sequence

from build.force_clean import force_clean_if_needed
from tools.integration.fint import common, should_build

# Keep common ahead of google.protobuf when isort sorts imports, because common
# bootstraps the vendored protobuf wheel via protobuf_support.
# isort: split

from google.protobuf import json_format
from tools.integration.fint.proto import (
    context_pb2,
    set_artifacts_pb2,
    static_pb2,
)

_logger = logging.getLogger(__name__)

SET_ARTIFACTS_MANIFEST = "set_artifacts.json"

# Known build event services (for set artifacts).
# GN args may name configurations like "sponge_infra", but recipes only need
# to distinguish between the prefixes "sponge" and "resultstore".
_VALID_BUILD_EVENT_SERVICES: tuple[str, ...] = ("sponge", "resultstore")

# Experiments supported by fint.
_SUPPORTED_EXPERIMENTS: tuple[str, ...] = ("use_test_pilot",)

_COMPILATION_MODE_GN_ARG = "compilation_mode"
_TEMP_GO_CACHE_DIRNAME = "fuchsia_go_cache"


# LINT.IfChange(compilation_mode)
class CompilationMode(enum.StrEnum):
    """Valid string values for the `compilation_mode` GN argument."""

    DEBUG = "debug"
    RELEASE = "release"
    BALANCED = "balanced"
    SANITIZER = "sanitizer"


COMPILATION_MODE_MAP: Mapping[
    static_pb2.Static.CompilationMode, CompilationMode
] = {
    static_pb2.Static.COMPILATION_MODE_DEBUG: CompilationMode.DEBUG,
    static_pb2.Static.COMPILATION_MODE_BALANCED: CompilationMode.BALANCED,
    static_pb2.Static.COMPILATION_MODE_RELEASE: CompilationMode.RELEASE,
    static_pb2.Static.COMPILATION_MODE_SANITIZER: CompilationMode.SANITIZER,
}
# LINT.ThenChange(
#   //build/config/compilation_modes.gni:compilation_mode_predicates,
#   //tools/devshell/fx_cli/set_args.py:compilation_mode,
#   //tools/integration/fint/proto/static.proto,
# )


class SetError(RuntimeError):
    """Raised when `fint set` fails, carrying any partial SetArtifacts."""

    def __init__(
        self,
        message: str,
        artifacts: set_artifacts_pb2.SetArtifacts | None = None,
    ) -> None:
        super().__init__(message)
        self.artifacts = artifacts


class _RunGenError(RuntimeError):
    """Internal error from `_run_gen` carrying captured stdout + stderr."""

    def __init__(self, message: str, output: str = "") -> None:
        super().__init__(message)
        self.output = output


def _get_enabled_experiments(
    experiments: Sequence[str],
    *,
    rand_int: Callable[[int], int] = random.randrange,
    supported_experiments: Sequence[str] = _SUPPORTED_EXPERIMENTS,
) -> list[str]:
    """Validate experiment specs and return the randomly enabled subset."""
    enabled: list[str] = []
    for exp in experiments:
        if exp == "":
            raise ValueError("Experiments must be non-empty")
        parts = exp.split(":")
        percentage = 100
        if len(parts) > 2:
            raise ValueError(
                f'Invalid experiment format: "{exp}":\n'
                "Experiments format is <experiment_name>[:<percentage>]. "
                "experiment_names must not contain ':' characters"
            )
        name = parts[0]
        if name not in supported_experiments:
            supported_fmt = " ".join(f'"{s}"' for s in supported_experiments)
            raise ValueError(
                f'unsupported experiment "{name}". Supported experiments: [{supported_fmt}]'
            )
        if len(parts) == 2:
            try:
                percentage = int(parts[1])
            except ValueError as err:
                raise ValueError(
                    f'Invalid experiment format: "{exp}":\n'
                    "Experiments format is <experiment_name>[:<percentage>]. "
                    f"Could not parse percentage: {err}"
                ) from err
        if percentage < 0 or percentage > 100:
            raise ValueError(
                f"invalid experiment percentage {percentage}, must be between 0 and 100"
            )
        if rand_int(100) < percentage:
            enabled.append(name)
    return enabled


def _canonicalize_build_event_service(config_name: str) -> str:
    """Translate a GN build event service config name into its canonical prefix."""
    for service in _VALID_BUILD_EVENT_SERVICES:
        if config_name.startswith(service):
            return service
    return config_name


def _reset_temporary_go_cache_dir() -> None:
    """Remove and recreate the temporary Go cache directory with mode 0700."""
    cache_dir = pathlib.Path(tempfile.gettempdir()) / _TEMP_GO_CACHE_DIRNAME
    if cache_dir.is_dir() and not cache_dir.is_symlink():
        shutil.rmtree(cache_dir)
    else:
        cache_dir.unlink(missing_ok=True)
    cache_dir.mkdir(mode=0o700, parents=True, exist_ok=True)


def _to_gn_value(value: bool | str | Sequence[str]) -> str:
    """Convert a Python bool, str, or sequence of str to a GN literal.

    - bool -> "true" / "false"
    - "{...}" -> passed through unmodified as a GN scope
    - other str -> wrapped in double quotes with \\, ", $ escaped
    - sequence of str -> "[elem1,elem2]"
    """
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, str):
        if value.startswith("{") and value.endswith("}"):
            return value
        escaped = (
            value.replace("\\", "\\\\").replace('"', '\\"').replace("$", "\\$")
        )
        return f'"{escaped}"'
    if isinstance(value, Sequence) and not isinstance(
        value, (bytes, bytearray)
    ):
        elements = [_to_gn_value(element) for element in value]
        return f"[{','.join(elements)}]"
    raise TypeError(f"unsupported arg value type {type(value).__name__}")


def _append_gn_arg(
    varlist: list[str], name: str, value: bool | str | Sequence[str]
) -> None:
    varlist.append(f"{name}={_to_gn_value(value)}")


def gen_args(
    static_spec: static_pb2.Static,
    context_spec: context_pb2.Context,
    skip_local_args: bool = True,
    assembly_overrides_strings: Sequence[str] = (),
    enabled_experiments: Sequence[str] = (),
) -> list[str]:
    """Generate the unformatted list of args.gn lines for a fint spec pair."""
    checkout_path = pathlib.Path(context_spec.checkout_dir)
    vars_map: dict[str, bool | str | list[str]] = {}
    target_lists: dict[str, list[str]] = {}
    imports: list[str] = []

    if static_spec.target_arch == static_pb2.Static.ARCH_UNSPECIFIED:
        if not static_spec.board:
            raise ValueError("target_arch must be set if board is not")
    else:
        vars_map["target_cpu"] = common.enum_name_or_number(
            static_pb2.Static.Arch, static_spec.target_arch
        ).lower()

    if context_spec.clang_toolchain_dir:
        vars_map["clang_prefix"] = str(
            pathlib.Path(context_spec.clang_toolchain_dir) / "bin"
        )
    if context_spec.gcc_toolchain_dir:
        vars_map["gcc_tool_dir"] = str(
            pathlib.Path(context_spec.gcc_toolchain_dir) / "bin"
        )
    if context_spec.rust_toolchain_dir:
        vars_map["rustc_prefix"] = str(
            pathlib.Path(context_spec.rust_toolchain_dir)
        )
    if context_spec.rust_bindgen_dir:
        vars_map["rust_bindgen_prefix"] = str(
            pathlib.Path(context_spec.rust_bindgen_dir)
        )
    if context_spec.crubit_dir:
        vars_map["crubit_prefix"] = str(pathlib.Path(context_spec.crubit_dir))

    if static_spec.rust_rbe_enable:
        vars_map["rust_rbe_enable"] = True
    if static_spec.cxx_rbe_enable:
        vars_map["cxx_rbe_enable"] = True
    if static_spec.link_rbe_enable:
        vars_map["link_rbe_enable"] = True
    if static_spec.bazel_rbe_enable:
        vars_map["enable_bazel_remote_rbe"] = True
    if static_spec.disable_xattr_for_rbe:
        vars_map["disable_xattr_for_rbe"] = True

    if "use_test_pilot" in enabled_experiments:
        vars_map["use_test_pilot"] = True

    if static_spec.product:
        basename = pathlib.Path(static_spec.product).name
        vars_map["build_info_product"] = basename.split(".", 1)[0]
        imports.append(static_spec.product)

    if static_spec.board:
        basename = pathlib.Path(static_spec.board).name
        vars_map["build_info_board"] = basename.split(".", 1)[0]
        imports.append(static_spec.board)

    if static_spec.main_pb_label:
        vars_map["main_pb_label"] = static_spec.main_pb_label

    if context_spec.sdk_id:
        vars_map["sdk_id"] = context_spec.sdk_id

    if context_spec.release_version:
        vars_map["build_info_version"] = context_spec.release_version

    if static_spec.test_durations_file:
        test_durations_file = static_spec.test_durations_file
        durations_path = checkout_path / test_durations_file
        try:
            if durations_path.is_dir():
                raise IsADirectoryError(
                    f"{durations_path} is directory, not a file"
                )
            exists = durations_path.exists()
        except OSError as err:
            raise OSError(
                f"failed to check if TestDurationsFile exists: {err}"
            ) from err
        if not exists:
            test_durations_file = static_spec.default_test_durations_file
        elif static_spec.default_test_durations_file:
            vars_map[
                "default_test_durations_file"
            ] = static_spec.default_test_durations_file
        vars_map["test_durations_file"] = test_durations_file

    target_labels = [
        *static_spec.target_labels,
        *static_spec.universe_packages,
        *static_spec.hermetic_test_packages,
        *static_spec.test_packages,
        *static_spec.e2e_test_labels,
        *static_spec.developer_test_labels,
    ]
    target_lists["host_labels"] = [
        *static_spec.host_labels,
        *static_spec.host_test_labels,
    ]
    target_lists["target_labels"] = target_labels
    target_lists["build_only_labels"] = list(static_spec.build_only_labels)

    if static_spec.variants:
        vars_map["select_variant"] = list(static_spec.variants)

    if context_spec.collect_coverage and context_spec.changed_files:
        vars_map["profile_source_files"] = [
            f"//{f.path}" for f in context_spec.changed_files
        ]
        dont_profile: list[str] = []
        vars_map["dont_profile_source_files"] = dont_profile

    if context_spec.pgo_profile_path:
        vars_map["pgo_profile_path"] = str(
            pathlib.Path(context_spec.pgo_profile_path)
        )

    if static_spec.use_temporary_go_cache:
        vars_map["gocache_dir"] = str(
            pathlib.Path(tempfile.gettempdir()) / _TEMP_GO_CACHE_DIRNAME
        )

    import_args: list[str] = []
    compile_args: list[str] = ["\n\n# Compilation args:"]
    var_args: list[str] = ["\n\n# Basic args:"]
    target_list_args: list[str] = ["\n\n# Target lists:"]
    local_args: list[str] = []
    overrides_args: list[str] = []

    if (
        static_spec.compilation_mode
        == static_pb2.Static.COMPILATION_MODE_UNSPECIFIED
    ):
        raise ValueError("compilation_mode is unspecified or invalid")
    compilation_mode = COMPILATION_MODE_MAP.get(static_spec.compilation_mode)
    if compilation_mode is None:
        raw_name = common.enum_name_or_number(
            static_pb2.Static.CompilationMode, static_spec.compilation_mode
        )
        raise ValueError(f"unknown compilation_mode value: {raw_name}")
    _append_gn_arg(
        compile_args, _COMPILATION_MODE_GN_ARG, str(compilation_mode)
    )

    for key, val in vars_map.items():
        _append_gn_arg(var_args, key, val)

    for arg in static_spec.gn_args:
        if arg.startswith("import("):
            import_args.append(arg)
        elif "+=" in arg:
            target_list_args.append(arg)
        else:
            var_args.append(arg)
    var_args.sort()

    for key, list_val in target_lists.items():
        _append_gn_arg(target_list_args, key, list_val)
    target_list_args.sort()

    for import_path in imports:
        import_args.append(f'import("//{import_path}")')
    import_args.sort()

    if not skip_local_args:
        local_args_path = checkout_path / "local" / "args.gn"
        try:
            local_args_contents = local_args_path.read_text(
                encoding="utf-8", newline=""
            )
        except FileNotFoundError:
            _logger.info("No local args available.")
        else:
            _logger.info("Including local args from %s.", local_args_path)
            local_args.append(f"\n\n# Local args from {local_args_path}:")
            local_args.append(local_args_contents)

    assembly_overrides: dict[str, str] = {}
    main_target_overrides_label = ""
    for override_string in assembly_overrides_strings:
        pair = override_string.split("=")
        if len(pair) == 1:
            if main_target_overrides_label != "":
                raise ValueError(
                    "Only one overrides target can be set for the main assembly.  "
                    f"Found '{main_target_overrides_label}' and '{override_string}'."
                )
            main_target_overrides_label = override_string
        elif len(pair) != 2:
            raise ValueError(
                "assembly overrides must be a single OVERRIDE_TARGET label or "
                "in ASSEMBLY_TARGET=OVERRIDE_TARGET pairs"
            )
        else:
            if pair[0] in assembly_overrides:
                raise ValueError(
                    "Only one override target can be provided for each "
                    f"assembly target: {pair[0]}"
                )
            assembly_overrides[pair[0]] = pair[1]

    if main_target_overrides_label != "":
        overrides_args.append(
            f"\n\nproduct_assembly_overrides_label = {_to_gn_value(main_target_overrides_label)}"
        )
    overrides_args.append("\n\nproduct_assembly_overrides = [")
    for assembly_target, override_target in assembly_overrides.items():
        overrides_args.append("{")
        overrides_args.append(f"assembly = {_to_gn_value(assembly_target)}")
        overrides_args.append(f"overrides = {_to_gn_value(override_target)}")
        overrides_args.append("},")
    overrides_args.append("]")

    return [
        *import_args,
        *compile_args,
        *var_args,
        *target_list_args,
        *overrides_args,
        *local_args,
        "\n",
    ]


def _gn_format(
    gn_path: pathlib.Path,
    args: Sequence[str],
    *,
    env: Mapping[str, str] | None = None,
) -> str:
    """Format GN argument lines with `gn format --stdin`."""
    unformatted = "\n".join(args)
    try:
        result = subprocess.run(
            [str(gn_path), "format", "--stdin"],
            input=unformatted,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=env,
            check=True,
        )
    except (subprocess.CalledProcessError, OSError) as err:
        # `gn format --stdin` writes parse errors to stdout rather than stderr.
        details: list[str] = []
        if isinstance(err, subprocess.CalledProcessError):
            if s := (err.stdout or "").strip():
                details.append(s)
            if s := (err.stderr or "").strip():
                details.append(s)
        if details:
            joined = "\n".join(details)
            raise RuntimeError(f"gn format failed: {err}: {joined}") from err
        raise RuntimeError(f"gn format failed: {err}") from err
    return result.stdout


def _format_args_impl(
    static_spec: static_pb2.Static,
    context_spec: context_pb2.Context,
    host: common.HostProperties,
    skip_local_args: bool = True,
    assembly_overrides_strings: Sequence[str] = (),
) -> str:
    """Compute and GN-format args.gn without mutating build_dir or temp dirs."""
    if not context_spec.checkout_dir:
        raise ValueError("checkout_dir must be set")
    enabled_experiments = _get_enabled_experiments(static_spec.experiments)
    args = gen_args(
        static_spec,
        context_spec,
        skip_local_args=skip_local_args,
        assembly_overrides_strings=assembly_overrides_strings,
        enabled_experiments=enabled_experiments,
    )
    gn = pathlib.Path(context_spec.checkout_dir) / host.gn_relative_path
    return _gn_format(gn, args)


def format_args(
    static_spec: static_pb2.Static,
    context_spec: context_pb2.Context,
    skip_local_args: bool = True,
    assembly_overrides_strings: Sequence[str] = (),
) -> str:
    """Compute and GN-format args.gn without running `gn gen` or mutating disk."""
    host = common.HostProperties.detect_supported()
    # Omit PYTHONPYCACHEPREFIX pointing into build_dir so format_args never
    # writes inside context_spec.build_dir.
    return _format_args_impl(
        static_spec,
        context_spec,
        host,
        skip_local_args=skip_local_args,
        assembly_overrides_strings=assembly_overrides_strings,
    )


def _run_gen(
    static_spec: static_pb2.Static,
    context_spec: context_pb2.Context,
    host: common.HostProperties,
    gn_trace_path: str,
    args: Sequence[str],
    *,
    env: Mapping[str, str] | None = None,
    is_tty: bool | None = None,
) -> str:
    """Format and write args.gn, then execute build/regenerator.

    Returns captured stdout + stderr on success, or raises `_RunGenError`
    carrying any captured stdout + stderr on failure.
    """
    gn = pathlib.Path(context_spec.checkout_dir) / host.gn_relative_path
    try:
        formatted_args = _gn_format(gn, args, env=env)
    except (RuntimeError, OSError) as err:
        _logger.warning("gn format failed, using unformatted args: %s", err)
        formatted_args = "\n".join(args)

    _logger.info("GN args:\n%s\n", formatted_args)

    args_gn_path = pathlib.Path(context_spec.build_dir) / "args.gn"
    try:
        args_gn_path.parent.mkdir(parents=True, exist_ok=True)
        args_gn_path.write_text(formatted_args, encoding="utf-8", newline="")
    except OSError as err:
        raise _RunGenError(f"failed to write args.gn: {err}") from err

    regen_cmd = [
        str(pathlib.Path(context_spec.checkout_dir) / "build" / "regenerator"),
        "--fuchsia-dir",
        context_spec.checkout_dir,
        "--fuchsia-build-dir",
        context_spec.build_dir,
    ]
    if sys.stdout.isatty() if is_tty is None else is_tty:
        regen_cmd.append("--color")
    if gn_trace_path:
        regen_cmd.append(f"--gn-tracelog={gn_trace_path}")
    if not static_spec.export_rust_project:
        regen_cmd.append("--no-export-rust-project")
    for ide_file in static_spec.ide_files:
        regen_cmd.append(f"--gn-ide={ide_file}")
    for script in static_spec.json_ide_scripts:
        regen_cmd.append(f"--gn-json-ide-script={script}")

    # `gn gen` writes errors to stdout, while regenerator post-GN steps write
    # errors to stderr, so capture both (stdout followed by stderr).
    try:
        stdout_str, stderr_str = common.run_streaming(regen_cmd, env=env)
    except subprocess.CalledProcessError as err:
        raise _RunGenError(
            f'error running "{regen_cmd[0]}": exit status {err.returncode}',
            output=(err.stdout or "") + (err.stderr or ""),
        ) from err
    except OSError as err:
        raise _RunGenError(f'error running "{regen_cmd[0]}": {err}') from err
    return stdout_str + stderr_str


def _validate_context_dirs(context_spec: context_pb2.Context) -> None:
    if not context_spec.checkout_dir:
        raise ValueError("checkout_dir must be set")
    if not context_spec.build_dir:
        raise ValueError("build_dir must be set")


def _force_clean_if_needed(
    context_spec: context_pb2.Context,
    host: common.HostProperties,
    *,
    env: dict[str, str],
) -> None:
    """Clobber build_dir in-process if new force-clean fences are present."""
    if not pathlib.Path(context_spec.build_dir).exists():
        return
    force_clean_if_needed.force_clean_if_needed(
        gn_bin=str(
            pathlib.Path(context_spec.checkout_dir) / host.gn_relative_path
        ),
        checkout_dir=context_spec.checkout_dir,
        build_dir=context_spec.build_dir,
        cwd=context_spec.checkout_dir,
        env=env,
    )


def _set_impl(
    static_spec: static_pb2.Static,
    context_spec: context_pb2.Context,
    host: common.HostProperties,
    skip_local_args: bool = True,
    assembly_overrides_strings: Sequence[str] = (),
    *,
    env: Mapping[str, str] | None = None,
    is_tty: bool | None = None,
) -> set_artifacts_pb2.SetArtifacts:
    """Run args generation, regenerator, and optional `gn analyze`."""
    _validate_context_dirs(context_spec)

    enabled_experiments = _get_enabled_experiments(static_spec.experiments)
    args = gen_args(
        static_spec,
        context_spec,
        skip_local_args=skip_local_args,
        assembly_overrides_strings=assembly_overrides_strings,
        enabled_experiments=enabled_experiments,
    )
    if static_spec.use_temporary_go_cache:
        _reset_temporary_go_cache_dir()

    comp_mode_name = common.enum_name_or_number(
        static_pb2.Static.CompilationMode, static_spec.compilation_mode
    )
    target_arch_name = common.enum_name_or_number(
        static_pb2.Static.Arch, static_spec.target_arch
    )
    artifacts = set_artifacts_pb2.SetArtifacts(
        metadata=set_artifacts_pb2.SetArtifacts.Metadata(
            board=static_spec.board,
            compilation_mode=comp_mode_name.removeprefix(
                "COMPILATION_MODE_"
            ).lower(),
            product=static_spec.product,
            target_arch=target_arch_name.lower(),
            variants=static_spec.variants,
        ),
        build_event_service=_canonicalize_build_event_service(
            static_spec.build_event_service
        ),
        build_event_service_ninja=_canonicalize_build_event_service(
            static_spec.build_event_service_ninja
        ),
        # True if any toolchain uses reclient/reproxy. Bazel+RBE does not.
        enable_rbe=(
            static_spec.rust_rbe_enable
            or static_spec.cxx_rbe_enable
            or static_spec.link_rbe_enable
        ),
        experiment_specs=static_spec.experiments,
        enabled_experiments=enabled_experiments,
    )

    if context_spec.artifact_dir:
        artifacts.gn_trace_path = str(
            pathlib.Path(context_spec.artifact_dir) / "gn_trace.json"
        )

    try:
        _run_gen(
            static_spec,
            context_spec,
            host,
            artifacts.gn_trace_path,
            args,
            env=env,
            is_tty=is_tty,
        )
    except _RunGenError as err:
        artifacts.failure_summary = err.output
        raise SetError(str(err), artifacts=artifacts) from err

    if context_spec.artifact_dir and static_spec.skip_if_unaffected:
        try:
            sb = should_build.should_build(
                context_spec.build_dir,
                context_spec.checkout_dir,
                host,
                [f.path for f in context_spec.changed_files],
                env=env,
            )
        except (RuntimeError, OSError, subprocess.CalledProcessError) as err:
            raise SetError(str(err), artifacts=artifacts) from err
        artifacts.skip_build = not sb

    return artifacts


def run_set(
    static_spec: static_pb2.Static,
    context_spec: context_pb2.Context,
    skip_local_args: bool = True,
    assembly_overrides_strings: Sequence[str] = (),
) -> set_artifacts_pb2.SetArtifacts:
    """Run force-clean, `gn gen` (via build/regenerator), and optional analysis.

    Returns SetArtifacts on success, or raises `SetError` carrying any partial
    `artifacts` on failure (defaulting an empty `failure_summary` to
    `str(err)`).
    """
    try:
        _validate_context_dirs(context_spec)
        host = common.HostProperties.detect_supported()
        env = common.build_subprocess_env(context_spec)
        _force_clean_if_needed(context_spec, host, env=env)
        return _set_impl(
            static_spec,
            context_spec,
            host,
            skip_local_args=skip_local_args,
            assembly_overrides_strings=assembly_overrides_strings,
            env=env,
        )
    except SetError as err:
        if err.artifacts is not None and not err.artifacts.failure_summary:
            err.artifacts.failure_summary = str(err)
        raise
    except (
        ValueError,
        RuntimeError,
        OSError,
        subprocess.SubprocessError,
    ) as err:
        raise SetError(str(err)) from err


def set_artifacts_to_json(
    artifacts: set_artifacts_pb2.SetArtifacts | None,
) -> str:
    """Serialize SetArtifacts to JSONPB with snake_case names and defaults."""
    pb = set_artifacts_pb2.SetArtifacts() if artifacts is None else artifacts
    serialized = json_format.MessageToJson(
        pb,
        always_print_fields_with_no_presence=True,
        preserving_proto_field_name=True,
    )
    if not pb.HasField("metadata"):
        # Proto3 message fields have explicit presence, so MessageToJson omits
        # unset `metadata`; emit null explicitly for downstream consumers.
        data = json.loads(serialized)
        data["metadata"] = None
        serialized = json.dumps(data, indent=2)
    return serialized + "\n"
