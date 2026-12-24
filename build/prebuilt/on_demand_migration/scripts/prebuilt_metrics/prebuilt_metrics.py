#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Audits CIPD prebuilt pin inputs and probes Bazel/GN cache invalidation."""

import argparse
import contextlib
import dataclasses
import json
import os
import pathlib
import platform
import shlex
import signal
import stat
import subprocess
import sys
import tempfile
from collections.abc import Iterator, Mapping, Sequence
from typing import Any

import parsers

_DEFAULT_BAZEL_TARGETS = (
    "//build/prebuilt/third_party/ffmpeg:license_text",
    "//build/prebuilt/third_party/tzres:meta_zones",
    "//build/prebuilt/third_party/jq:jq",
)
_PROBE_XML_MARKER = b"\n<!-- prebuilt_metrics unrelated snapshot probe -->\n"
_PROBE_PIN_MARKER = b"# prebuilt_metrics target roll probe\n"


@dataclasses.dataclass(frozen=True)
class _ProbeContext:
    fuchsia_dir: pathlib.Path
    build_dir: pathlib.Path
    bazel_launcher: pathlib.Path
    bazel_config: str
    bazel_targets: Sequence[str]
    work_dir: pathlib.Path
    expected_actions: int


def _default_host_tag() -> str:
    system = platform.system().lower()
    os_name = "mac" if system == "darwin" else system
    match platform.machine().lower():
        case "x86_64" | "amd64":
            arch = "x64"
        case "aarch64" | "arm64":
            arch = "arm64"
        case machine:
            arch = machine
    return f"{os_name}-{arch}"


def _find_fuchsia_dir(explicit: pathlib.Path | None) -> pathlib.Path:
    if explicit is not None:
        return explicit.resolve()
    if env_dir := os.environ.get("FUCHSIA_DIR"):
        return pathlib.Path(env_dir).resolve()
    current = pathlib.Path(__file__).resolve().parent
    for candidate in (current, *current.parents):
        if (candidate / ".jiri_root").is_dir():
            return candidate
    raise ValueError("Could not locate Fuchsia checkout; pass --fuchsia-dir.")


def _find_build_dir(
    fuchsia_dir: pathlib.Path, explicit: pathlib.Path | None
) -> pathlib.Path:
    if explicit is not None:
        if explicit.is_absolute():
            return explicit.resolve()
        return (fuchsia_dir / explicit).resolve()
    fx_build_dir_file = fuchsia_dir / ".fx-build-dir"
    if not fx_build_dir_file.is_file():
        raise ValueError("Missing .fx-build-dir; pass --build-dir.")
    rel_build_dir = fx_build_dir_file.read_text(encoding="utf-8").strip()
    if not rel_build_dir:
        raise ValueError("Empty .fx-build-dir; pass --build-dir.")
    return (fuchsia_dir / rel_build_dir).resolve()


def _find_bazel_launcher(
    fuchsia_dir: pathlib.Path, build_dir: pathlib.Path
) -> pathlib.Path:
    top_dir_file = fuchsia_dir / "build" / "bazel" / "config" / "bazel_top_dir"
    if not top_dir_file.is_file():
        raise ValueError(f"Missing Bazel top-dir config at {top_dir_file}.")
    rel_top_dir = top_dir_file.read_text(encoding="utf-8").strip()
    if not rel_top_dir:
        raise ValueError(f"Empty Bazel top-dir config at {top_dir_file}.")
    # Keep the symlink path unresolved so wrapper.bazel.sh locates its sibling
    # bazel.sh.config inside the build directory.
    launcher = build_dir / rel_top_dir / "bazel"
    if not launcher.is_file():
        raise ValueError(
            f"Missing Bazel launcher at {launcher}; run `fx gen` first."
        )
    return launcher


def _atomic_write_bytes(
    path: pathlib.Path,
    data: bytes,
    mode: int,
    timestamps_ns: tuple[int, int] | None = None,
) -> None:
    fd, tmp_name = tempfile.mkstemp(
        prefix=f".{path.name}.", suffix=".tmp", dir=path.parent
    )
    tmp_path = pathlib.Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
        os.chmod(tmp_path, mode)
        if timestamps_ns is not None:
            os.utime(tmp_path, ns=timestamps_ns)
        os.replace(tmp_path, path)
    except BaseException:
        tmp_path.unlink(missing_ok=True)
        raise


@contextlib.contextmanager
def _temporarily_append(path: pathlib.Path, suffix: bytes) -> Iterator[None]:
    original_bytes = path.read_bytes()
    original_stat = path.stat()
    mode = stat.S_IMODE(original_stat.st_mode)
    prev_sigterm = None
    if hasattr(signal, "SIGTERM"):

        def _handle_sigterm(_signum: int, _frame: object) -> None:
            signal.signal(signal.SIGTERM, signal.SIG_IGN)
            raise SystemExit(143)

        try:
            prev_sigterm = signal.signal(signal.SIGTERM, _handle_sigterm)
        except ValueError:
            # signal.signal() can only be registered from the main thread.
            pass

    replaced = False
    try:
        _atomic_write_bytes(path, original_bytes + suffix, mode)
        replaced = True
        yield
    finally:
        try:
            if prev_sigterm is not None:
                signal.signal(signal.SIGTERM, signal.SIG_IGN)
            if replaced:
                _atomic_write_bytes(
                    path,
                    original_bytes,
                    mode,
                    timestamps_ns=(
                        original_stat.st_atime_ns,
                        original_stat.st_mtime_ns,
                    ),
                )
        finally:
            if prev_sigterm is not None:
                signal.signal(signal.SIGTERM, prev_sigterm)


def _format_command_error(
    cmd: Sequence[str], proc: subprocess.CompletedProcess[str]
) -> str:
    details = "\n".join(
        part for part in (proc.stderr.strip(), proc.stdout.strip()) if part
    )
    message = (
        f"Command failed with exit code {proc.returncode}: {shlex.join(cmd)}"
    )
    return f"{message}\n{details}" if details else message


def _run_command(
    cmd: Sequence[str], cwd: pathlib.Path, check: bool = True
) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        env=os.environ | {"FUCHSIA_DIR": str(cwd)},
        capture_output=True,
        check=False,
        text=True,
    )
    if check and proc.returncode != 0:
        raise RuntimeError(_format_command_error(cmd, proc))
    return proc


def _run_fx(
    fuchsia_dir: pathlib.Path, fx_args: Sequence[str], check: bool = True
) -> subprocess.CompletedProcess[str]:
    return _run_command(
        (str(fuchsia_dir / "scripts" / "fx"), *fx_args),
        cwd=fuchsia_dir,
        check=check,
    )


def _refresh_pins_if_present(
    fuchsia_dir: pathlib.Path, build_dir: pathlib.Path
) -> bool:
    pin_script = fuchsia_dir / "build" / "prebuilt" / "cipd_prebuilt_pins.py"
    pins_dir = build_dir / "regenerator_outputs" / "cipd_prebuilt_pins"
    if not pin_script.is_file() or not pins_dir.is_dir():
        return False
    _run_command(
        (
            str(fuchsia_dir / "scripts" / "fuchsia-vendored-python"),
            str(pin_script),
            "--fuchsia-dir",
            str(fuchsia_dir),
            "--build-dir",
            str(build_dir),
        ),
        cwd=fuchsia_dir,
    )
    return True


def _build_and_measure(ctx: _ProbeContext, tag: str) -> Mapping[str, Any]:
    profile_path = ctx.work_dir / f"{tag}.profile.gz"
    _run_command(
        (
            str(ctx.bazel_launcher),
            "build",
            f"--config={ctx.bazel_config}",
            f"--profile={profile_path}",
            *ctx.bazel_targets,
        ),
        cwd=ctx.fuchsia_dir,
    )
    metrics = dict(parsers.parse_bazel_profile(profile_path))
    executed = int(metrics["cipd_actions_executed"])
    return metrics | {
        "cipd_actions_expected": ctx.expected_actions,
        "cipd_cache_hits": max(0, ctx.expected_actions - executed),
    }


def _first_real_pin(
    build_dir: pathlib.Path, per_package_pins: Mapping[str, Sequence[str]]
) -> tuple[str, pathlib.Path] | None:
    pins_root = build_dir / "regenerator_outputs" / "cipd_prebuilt_pins"
    for target, pin_paths in per_package_pins.items():
        for pin_path in pin_paths:
            if pin_path.startswith("pins/"):
                rel_pin = pin_path
            elif "/pins/" in pin_path:
                rel_pin = pin_path[pin_path.index("/pins/") + 1 :]
            else:
                continue
            candidate = pins_root / rel_pin
            if candidate.is_file():
                return target, candidate
    return None


def _run_invalidation_probes(
    ctx: _ProbeContext,
    existing_gn_outputs: Sequence[str],
    per_package_pins: Mapping[str, Sequence[str]],
) -> Mapping[str, Any]:
    snapshot_link = ctx.fuchsia_dir / ".jiri_root" / "update_history" / "latest"
    snapshot_real = snapshot_link.resolve()
    if not snapshot_real.is_file():
        raise ValueError(
            f"Jiri snapshot missing at {snapshot_link}; "
            "pass --skip-invalidation-probe for static checks only."
        )

    if existing_gn_outputs:
        _run_fx(
            ctx.fuchsia_dir,
            ("ninja", "-C", str(ctx.build_dir), *existing_gn_outputs),
        )

    scenarios: dict[str, Any] = {}
    pins_refreshed = False
    try:
        with _temporarily_append(snapshot_real, _PROBE_XML_MARKER):
            pins_refreshed = _refresh_pins_if_present(
                ctx.fuchsia_dir, ctx.build_dir
            )
            unrelated = dict(_build_and_measure(ctx, "unrelated_snapshot"))
            if existing_gn_outputs:
                explain_proc = _run_fx(
                    ctx.fuchsia_dir,
                    (
                        "ninja",
                        "-C",
                        str(ctx.build_dir),
                        "-n",
                        "-d",
                        "explain",
                        *existing_gn_outputs,
                    ),
                )
                explain_text = explain_proc.stdout + "\n" + explain_proc.stderr
            else:
                explain_text = ""
            scenarios["unrelated_snapshot_change"] = unrelated | {
                "regenerator_pins_refreshed": pins_refreshed,
                "ninja_explain": parsers.parse_ninja_explain_output(
                    explain_text, existing_gn_outputs
                ),
            }
    finally:
        if pins_refreshed:
            _refresh_pins_if_present(ctx.fuchsia_dir, ctx.build_dir)

    pin_entry = _first_real_pin(ctx.build_dir, per_package_pins)
    if pin_entry is not None:
        target_label, pin_file = pin_entry
        with _temporarily_append(pin_file, _PROBE_PIN_MARKER):
            roll = dict(_build_and_measure(ctx, "target_roll"))
        scenarios["target_package_roll"] = roll | {
            "rolled_pin_file": str(pin_file.relative_to(ctx.build_dir)),
            "expected_reexecuted_target": target_label,
        }

    return scenarios


def run_probe(
    fuchsia_dir: pathlib.Path,
    build_dir: pathlib.Path,
    bazel_config: str,
    bazel_targets: Sequence[str],
    gn_outputs: Sequence[str],
    skip_invalidation_probe: bool,
    allow_missing_gn_outputs: bool = False,
) -> Mapping[str, Any]:
    """Audits Bazel/GN pin inputs and runs non-destructive cache probes."""
    bazel_launcher = _find_bazel_launcher(fuchsia_dir, build_dir)
    aquery_expr = (
        f"mnemonic('{parsers.CIPD_MNEMONIC}', set({' '.join(bazel_targets)}))"
    )
    aquery_proc = _run_command(
        (
            str(bazel_launcher),
            "aquery",
            f"--config={bazel_config}",
            "--output=jsonproto",
            "--noinclude_commandline",
            aquery_expr,
        ),
        cwd=fuchsia_dir,
    )
    bazel_audit = parsers.parse_aquery_jsonproto(json.loads(aquery_proc.stdout))
    if bazel_audit["total_cipd_actions"] == 0:
        targets = ", ".join(bazel_targets) or "<none>"
        raise ValueError(
            f"No {parsers.CIPD_MNEMONIC} actions matched {targets}; "
            "pass direct cipd_prebuilt_file() or "
            "cipd_prebuilt_directory() targets."
        )

    gn_targets: dict[str, Mapping[str, Any]] = {}
    existing_gn_outputs: list[str] = []
    for gn_output in gn_outputs:
        query_args = ("ninja", "-C", str(build_dir), "-t", "query", gn_output)
        query_proc = _run_fx(fuchsia_dir, query_args, check=False)
        if query_proc.returncode == 0:
            existing_gn_outputs.append(gn_output)
            gn_targets |= parsers.parse_ninja_query_output(query_proc.stdout)
            continue
        if allow_missing_gn_outputs and "unknown target" in query_proc.stderr:
            continue
        query_cmd = (str(fuchsia_dir / "scripts" / "fx"), *query_args)
        raise RuntimeError(_format_command_error(query_cmd, query_proc))

    gn_using_jiri = tuple(
        sorted(
            name for name, info in gn_targets.items() if info["monolithic_pins"]
        )
    )
    gn_using_per_package = tuple(
        sorted(
            name
            for name, info in gn_targets.items()
            if info["per_package_pins"]
        )
    )
    scenarios: dict[str, Any] = {}
    with tempfile.TemporaryDirectory(prefix="prebuilt_metrics_") as tmp_str:
        ctx = _ProbeContext(
            fuchsia_dir=fuchsia_dir,
            build_dir=build_dir,
            bazel_launcher=bazel_launcher,
            bazel_config=bazel_config,
            bazel_targets=bazel_targets,
            work_dir=pathlib.Path(tmp_str),
            expected_actions=int(bazel_audit["total_cipd_actions"]),
        )
        _build_and_measure(ctx, "warmup")
        scenarios["warm_steady_state"] = _build_and_measure(ctx, "steady")
        if not skip_invalidation_probe:
            scenarios |= _run_invalidation_probes(
                ctx,
                tuple(existing_gn_outputs),
                bazel_audit["per_package_pins"],
            )

    if build_dir.is_relative_to(fuchsia_dir):
        display_build_dir = str(build_dir.relative_to(fuchsia_dir))
    else:
        display_build_dir = str(build_dir)

    pin_strategy = parsers.classify_pin_strategy(
        len(bazel_audit["targets_using_jiri_snapshot"]) + len(gn_using_jiri),
        len(bazel_audit["targets_using_per_package_pins"])
        + len(gn_using_per_package),
    )
    return {
        "build_dir": display_build_dir,
        "bazel_config": bazel_config,
        "pin_strategy": pin_strategy,
        "bazel_audit": bazel_audit,
        "gn_audit": {
            "targets_using_jiri_snapshot": gn_using_jiri,
            "targets_using_per_package_pins": gn_using_per_package,
            "targets": gn_targets,
        },
        "scenarios": scenarios,
    }


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Audit CIPD prebuilt pin inputs and probe cache hits."
    )
    parser.add_argument(
        "--fuchsia-dir",
        type=pathlib.Path,
        help="Path to the Fuchsia checkout (auto-detected by default).",
    )
    parser.add_argument(
        "--build-dir",
        type=pathlib.Path,
        help="Path to the Fuchsia build directory (defaults to .fx-build-dir).",
    )
    parser.add_argument(
        "--bazel-config",
        default="host",
        help="Bazel --config value for aquery and builds (default: host).",
    )
    parser.add_argument(
        "--bazel-target",
        dest="bazel_targets",
        action="append",
        help=(
            "Direct cipd_prebuilt_file() or cipd_prebuilt_directory() target "
            "label (not an alias or wrapper). Repeatable."
        ),
    )
    parser.add_argument(
        "--gn-output",
        dest="gn_outputs",
        action="append",
        help="Representative Ninja output path for GN cipd_prebuilt(). Repeatable.",
    )
    parser.add_argument(
        "--skip-invalidation-probe",
        action="store_true",
        help="Skip temporary snapshot and pin mutation probes.",
    )
    parser.add_argument(
        "--output",
        type=pathlib.Path,
        help="Optional file path for JSON output (defaults to stdout).",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _build_parser().parse_args(argv)
    fuchsia_dir = _find_fuchsia_dir(args.fuchsia_dir)
    build_dir = _find_build_dir(fuchsia_dir, args.build_dir)
    host_tag = _default_host_tag()
    default_gn_outputs = (
        f"gen/prebuilt/third_party/gn/{host_tag}/gn",
        "gen/prebuilt/third_party/tzres/LICENSE",
    )
    gn_outputs: Sequence[str]
    if args.gn_outputs:
        gn_outputs = tuple(args.gn_outputs)
        allow_missing_gn_outputs = False
    else:
        gn_outputs = default_gn_outputs
        allow_missing_gn_outputs = True
    report = run_probe(
        fuchsia_dir=fuchsia_dir,
        build_dir=build_dir,
        bazel_config=args.bazel_config,
        bazel_targets=tuple(args.bazel_targets or _DEFAULT_BAZEL_TARGETS),
        gn_outputs=gn_outputs,
        skip_invalidation_probe=args.skip_invalidation_probe,
        allow_missing_gn_outputs=allow_missing_gn_outputs,
    )
    rendered = json.dumps(report, indent=2) + "\n"
    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered, encoding="utf-8")
    else:
        sys.stdout.write(rendered)
    return 0


if __name__ == "__main__":
    sys.exit(main())
