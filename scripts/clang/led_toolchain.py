# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Helpers for custom toolchain `led` builds and Fuchsia trybuilder launches."""

import argparse
import contextlib
import dataclasses
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import threading
import types
import urllib.parse
import xml.etree.ElementTree as ET
from collections.abc import Callable, Mapping, Sequence
from concurrent import futures
from typing import IO, Any, Protocol, TypeVar

_T = TypeVar("_T")

_DEFAULT_FUCHSIA_DIR = pathlib.Path(__file__).resolve().parents[2]
_DEFAULT_CAS_INSTANCE = "projects/chromium-swarm/instances/default_instance"
_STAGE2_TIMEOUT = "21600s"
_LED_PRIORITY = "20"

_SUPPORTED_PLATFORMS = (
    "linux-amd64",
    "linux-arm64",
    "mac-amd64",
    "mac-arm64",
    "windows-amd64",
)
_TOOLCHAIN_PACKAGES = types.MappingProxyType(
    {
        "clang": "fuchsia/third_party/clang/${platform}",
        "rust": "fuchsia/third_party/rust/host/${platform}",
    }
)
_LAUNCH_CHECKOUT_FLAGS = (
    ("clang", "clang", "clang_toolchain"),
    ("rust", "rust", "rust_toolchain"),
    ("gcc", "gcc", "gcc_toolchain"),
    ("qemu", "qemu", "qemu"),
    ("pgo-profile", "pgo_profile", "pgo_profile"),
)
_UPSTREAM_REMOTES = types.MappingProxyType(
    {
        "clang": (
            "llvm-project",
            "https://llvm.googlesource.com/llvm-project",
        ),
        "rust": ("rust", "https://rust.googlesource.com/rust"),
    }
)
_BUILDERS_BY_PLATFORM = types.MappingProxyType(
    {
        ("clang", "linux-amd64"): "fuchsia/toolchain.ci:clang-linux-x64",
        ("clang", "linux-arm64"): "fuchsia/toolchain.ci:clang-linux-arm64",
        ("clang", "mac-amd64"): "fuchsia/toolchain.ci:clang-mac-x64",
        ("clang", "mac-arm64"): "fuchsia/toolchain.ci:clang-mac-arm64",
        ("clang", "windows-amd64"): "fuchsia/toolchain.ci:clang-windows-x64",
        ("rust", "linux-amd64"): "fuchsia/toolchain.ci:rust_llvm-linux-x64",
        ("rust", "linux-arm64"): "fuchsia/toolchain.ci:rust_llvm-linux-arm64",
        ("rust", "mac-amd64"): "fuchsia/toolchain.ci:rust_llvm-mac-x64",
        ("rust", "mac-arm64"): "fuchsia/toolchain.ci:rust_llvm-mac-arm64",
        (
            "rust",
            "windows-amd64",
        ): "fuchsia/toolchain.ci:rust_llvm-windows-x64",
    }
)
_URL_REWRITES = (
    ("git@github.com:", "https://github.com/"),
    ("ssh://git@github.com/", "https://github.com/"),
    ("sso://fuchsia/", "https://fuchsia.googlesource.com/"),
    ("sso://llvm/", "https://llvm.googlesource.com/"),
    ("sso://rust/", "https://rust.googlesource.com/"),
)
_GITHUB_SPEC_PREFIXES = (
    "https://github.com/",
    "http://github.com/",
    "ssh://git@github.com/",
    "git@github.com:",
)
_READONLY_HOSTS = frozenset(
    {
        "llvm.googlesource.com",
        "rust.googlesource.com",
        "fuchsia.googlesource.com",
    }
)
_READONLY_GITHUB_ORGS = frozenset({"llvm", "rust-lang"})
_BBID_PATTERNS = (
    re.compile(r"^([0-9]{15,})$"),
    re.compile(r"/(?:b/?|build/)([0-9]{15,})(?:[/?#]|$)"),
)
_CAS_DIGEST_PATTERN = re.compile(r"^[0-9a-f]{64}/[0-9]+$")
_HEX_SHA_PATTERN = re.compile(r"^[0-9a-fA-F]{40}$")


@dataclasses.dataclass(frozen=True)
class _ToolchainBuildRequest:
    toolchain: str
    builder: str
    remote_url: str
    revision: str
    two_stage: bool
    reverts: Sequence[str]
    llvm_remote: str | None
    llvm_revision: str | None


@dataclasses.dataclass(frozen=True)
class _LaunchConfig:
    builder: str
    spec_pairs: Sequence[tuple[str, str]]
    cas_instance: str
    llvm_github: str | None
    with_rust: bool
    rust_github: str | None
    platform: str
    fuchsia_dir: pathlib.Path | None
    gerrit_cl: str | None
    dry_run: bool


def _git_lines_checked(repo_dir: pathlib.Path, *git_args: str) -> Sequence[str]:
    cmd = ("git", "-C", str(repo_dir), *git_args)
    with subprocess.Popen(
        cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        text=True,
    ) as proc:
        assert proc.stdout is not None
        lines = tuple(
            stripped for line in proc.stdout if (stripped := line.strip())
        )
        if proc.wait() != 0:
            raise subprocess.CalledProcessError(proc.returncode, cmd)
        return lines


def _git_try_first(repo_dir: pathlib.Path, *git_args: str) -> str | None:
    with subprocess.Popen(
        ("git", "-C", str(repo_dir), *git_args),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    ) as proc:
        assert proc.stdout is not None
        first = next(
            (stripped for line in proc.stdout if (stripped := line.strip())),
            None,
        )
        for _ in proc.stdout:
            pass
        return first if proc.wait() == 0 else None


class _Terminatable(Protocol):
    def terminate(self) -> object:
        ...


class _CancelScope:
    """Tracks active child processes so sibling waits terminate on failure."""

    def __init__(self):
        self._lock = threading.Lock()
        self._cancelled = False
        self._procs: set[_Terminatable] = set()

    def is_cancelled(self) -> bool:
        with self._lock:
            return self._cancelled

    def register(self, proc: _Terminatable) -> bool:
        with self._lock:
            if self._cancelled:
                should_terminate = True
            else:
                self._procs.add(proc)
                should_terminate = False
        if should_terminate:
            with contextlib.suppress(OSError):
                proc.terminate()
            return False
        return True

    def unregister(self, proc: _Terminatable):
        with self._lock:
            self._procs.discard(proc)

    def cancel(self):
        with self._lock:
            self._cancelled = True
            active = tuple(self._procs)
        for proc in active:
            with contextlib.suppress(OSError):
                proc.terminate()


def _report_launched_builds(bbids: Sequence[str]):
    if not bbids:
        return
    lines = (
        "Note: The following launched LUCI build(s) may still be running:",
        *(f"  https://ci.chromium.org/b/{bbid}" for bbid in bbids),
        f"Cancel them with: bb cancel {' '.join(bbids)}",
    )
    sys.stderr.write("\n".join(lines) + "\n")


def _is_fuchsia_checkout(path: pathlib.Path) -> bool:
    return (path / ".jiri_manifest").is_file() or (
        (path / "zircon").is_dir() and (path / "scripts" / "clang").is_dir()
    )


def _default_fuchsia_dir() -> pathlib.Path:
    toplevel = _git_try_first(pathlib.Path("."), "rev-parse", "--show-toplevel")
    if toplevel is not None:
        candidate = pathlib.Path(toplevel)
        if _is_fuchsia_checkout(candidate):
            return candidate
    sys.stderr.write(
        "Note: Current directory is not a Fuchsia checkout; "
        f"using {_DEFAULT_FUCHSIA_DIR}\n"
    )
    return _DEFAULT_FUCHSIA_DIR


def _read_manifest_toolchain_pin(
    fuchsia_dir: pathlib.Path, toolchain: str
) -> str | None:
    manifest_path = fuchsia_dir / "manifests" / "toolchain"
    if not manifest_path.is_file():
        return None
    target_pkg = _TOOLCHAIN_PACKAGES[toolchain]
    try:
        root = ET.parse(manifest_path).getroot()
    except ET.ParseError as err:
        raise ValueError(f"Failed to parse {manifest_path}: {err}") from err
    for elem in root.iter("package"):
        if elem.attrib.get("name") != target_pkg:
            continue
        version = elem.attrib.get("version", "")
        _, sep, value = version.partition(":")
        if not sep:
            continue
        first_rev, _, _ = value.partition(",")
        if _HEX_SHA_PATTERN.fullmatch(first_rev):
            return first_rev
    return None


def _find_luci_led() -> str:
    if (env_led := os.environ.get("LED_BIN")) is not None and env_led:
        return env_led
    for entry in os.environ.get("PATH", "").split(os.pathsep):
        if not entry:
            continue
        candidate = pathlib.Path(entry) / "led"
        if not (candidate.is_file() and os.access(candidate, os.X_OK)):
            continue
        try:
            with subprocess.Popen(
                (str(candidate), "help"),
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
            ) as proc:
                assert proc.stdout is not None
                matched = any("LUCI editor" in line for line in proc.stdout)
                for _ in proc.stdout:
                    pass
                proc.wait()
                if matched:
                    return str(candidate)
        except OSError:
            continue
    raise RuntimeError("LUCI 'led' tool not found in PATH (or set LED_BIN)")


def _run_pipeline(
    stages: Sequence[Sequence[str]],
    capture_json: bool,
    initial_stdin: bytes | None = None,
    suppress_stdout: bool = False,
    cancel_scope: _CancelScope | None = None,
) -> Mapping[str, Any] | None:
    procs: list[subprocess.Popen[bytes]] = []
    prev_stdout: IO[bytes] | None = None
    launch_payload: Mapping[str, Any] | None = None
    json_err: json.JSONDecodeError | ValueError | None = None
    with contextlib.ExitStack() as stack:
        first_stdin: IO[bytes] | None = None
        if initial_stdin is not None:
            first_stdin = stack.enter_context(tempfile.TemporaryFile())
            first_stdin.write(initial_stdin)
            first_stdin.flush()
            first_stdin.seek(0)
        try:
            for idx, cmd in enumerate(stages):
                if cancel_scope is not None and cancel_scope.is_cancelled():
                    raise RuntimeError("Pipeline cancelled")
                is_first = idx == 0
                is_last = idx == len(stages) - 1
                stdin_pipe = first_stdin if is_first else prev_stdout
                stdout_pipe: int | None
                if not is_last or capture_json:
                    stdout_pipe = subprocess.PIPE
                elif suppress_stdout:
                    stdout_pipe = subprocess.DEVNULL
                else:
                    stdout_pipe = None
                proc = subprocess.Popen(
                    cmd, stdin=stdin_pipe, stdout=stdout_pipe
                )
                procs.append(proc)
                if cancel_scope is not None and not cancel_scope.register(proc):
                    raise RuntimeError("Pipeline cancelled")
                if prev_stdout is not None:
                    prev_stdout.close()
                prev_stdout = proc.stdout

            if capture_json:
                assert prev_stdout is not None
                try:
                    loaded = json.load(prev_stdout)
                except json.JSONDecodeError as err:
                    json_err = err
                else:
                    if not isinstance(loaded, dict):
                        json_err = ValueError(
                            "Expected JSON object from pipeline output"
                        )
                    else:
                        launch_payload = loaded
                for _ in prev_stdout:
                    pass
                prev_stdout.close()
                prev_stdout = None

            for proc in procs:
                proc.wait()
        except BaseException:
            for proc in procs:
                with contextlib.suppress(OSError):
                    proc.terminate()
            raise
        finally:
            for proc in procs:
                if proc.stdout is not None:
                    proc.stdout.close()
            for proc in procs:
                proc.wait()
                if cancel_scope is not None:
                    cancel_scope.unregister(proc)

    for cmd, proc in zip(stages, procs, strict=True):
        if proc.returncode != 0:
            raise subprocess.CalledProcessError(proc.returncode, cmd)
    if json_err is not None:
        raise json_err
    return launch_payload


def _run_led_job(
    led: str,
    builder: str,
    extra_stages: Sequence[Sequence[str]],
    execution_timeout: str | None,
    dry_run: bool,
    capture_launch_json: bool,
    suppress_stdout: bool = False,
    initial_job: Mapping[str, Any] | None = None,
) -> Mapping[str, Any] | None:
    tail_stages = list(extra_stages)
    tail_stages.append((led, "edit-system", "-p", _LED_PRIORITY))
    if not dry_run:
        tail_stages.append((led, "launch"))
    capture = capture_launch_json and not dry_run

    get_cmd = (led, "get-builder", builder)
    if execution_timeout is None and initial_job is None:
        return _run_pipeline(
            (get_cmd, *tail_stages),
            capture_json=capture,
            suppress_stdout=suppress_stdout,
        )

    raw_job = (
        initial_job
        if initial_job is not None
        else _run_pipeline((get_cmd,), capture_json=True)
    )
    assert raw_job is not None
    job_def: Mapping[str, Any]
    if execution_timeout is not None:
        bb_dict = dict(raw_job.get("buildbucket") or {})
        bbagent_dict = dict(bb_dict.get("bbagent_args") or {})
        build_dict = dict(bbagent_dict.get("build") or {}) | {
            "execution_timeout": execution_timeout
        }
        job_def = dict(raw_job) | {
            "buildbucket": bb_dict
            | {"bbagent_args": bbagent_dict | {"build": build_dict}}
        }
    else:
        job_def = raw_job
    return _run_pipeline(
        tuple(tail_stages),
        capture_json=capture,
        initial_stdin=json.dumps(job_def).encode("utf-8"),
        suppress_stdout=suppress_stdout,
    )


def _extract_bbid(spec: str) -> str | None:
    if spec.startswith("{"):
        try:
            parsed = json.loads(spec)
        except json.JSONDecodeError:
            return None
        if isinstance(parsed, dict) and isinstance(
            buildbucket := parsed.get("buildbucket"), dict
        ):
            build_id = buildbucket.get("build_id")
            if build_id is not None and re.fullmatch(
                r"[0-9]{15,}", str(build_id)
            ):
                return str(build_id)
        return None
    for pattern in _BBID_PATTERNS:
        if (match := pattern.search(spec)) is not None:
            return match.group(1)
    return None


def _wait_for_cas_digest(
    bbid: str, cancel_scope: _CancelScope | None = None
) -> str:
    cmd = ("bb", "collect", "-p", "-json", bbid)
    build_json = _run_pipeline(
        (cmd,), capture_json=True, cancel_scope=cancel_scope
    )
    assert build_json is not None
    if (status := build_json.get("status")) != "SUCCESS":
        raise RuntimeError(f"Build {bbid} finished with status '{status}'")
    output = build_json.get("output")
    props = output.get("properties") if isinstance(output, dict) else None
    digest = props.get("isolated") if isinstance(props, dict) else None
    if not isinstance(digest, str) or not digest:
        raise RuntimeError(f"Build {bbid} emitted no 'isolated' CAS digest")
    return digest


def _resolve_cas_digest_spec(
    label: str,
    raw_spec: str,
    dry_run: bool,
    cancel_scope: _CancelScope | None = None,
) -> str:
    spec = raw_spec.strip()
    if not spec:
        raise ValueError(f"Empty CAS spec for '{label}'")
    if (bbid := _extract_bbid(spec)) is not None:
        if dry_run:
            return f"<bbid:{bbid}>"
        sys.stderr.write(
            f"Waiting for {label} build https://ci.chromium.org/b/{bbid} ...\n"
        )
        digest = _wait_for_cas_digest(bbid, cancel_scope=cancel_scope)
        sys.stderr.write(f"Resolved {label} build {bbid} -> {digest}\n")
        return digest
    if not _CAS_DIGEST_PATTERN.fullmatch(spec):
        raise ValueError(
            f"Invalid CAS digest for '{label}': expected '<64-hex-sha256>/<size>' "
            f"or a Buildbucket build ID/URL (got '{spec}')"
        )
    return spec


# Black in python_format does not yet parse PEP 695 type parameter lists.
def _resolve_pairs_parallel(  # noqa: UP047
    pairs: Sequence[tuple[str, str]],
    dry_run: bool,
    resolve_one: Callable[[str, str, _CancelScope | None], _T],
) -> Sequence[tuple[str, _T]]:
    if dry_run or len(pairs) <= 1:
        return tuple((key, resolve_one(key, spec, None)) for key, spec in pairs)
    cancel_scope = _CancelScope()
    results: dict[int, tuple[str, _T]] = {}
    with futures.ThreadPoolExecutor(max_workers=len(pairs)) as pool:
        future_to_idx = {
            pool.submit(resolve_one, key, spec, cancel_scope): (idx, key)
            for idx, (key, spec) in enumerate(pairs)
        }
        try:
            for fut in futures.as_completed(future_to_idx):
                idx, key = future_to_idx[fut]
                results[idx] = (key, fut.result())
        except BaseException:
            cancel_scope.cancel()
            for fut in future_to_idx:
                fut.cancel()
            raise
    return tuple(results[i] for i in range(len(pairs)))


def _normalize_git_url(raw: str, repo_dir: pathlib.Path) -> str:
    if "://" not in raw and not raw.lower().startswith("git@"):
        remote_url = _git_try_first(repo_dir, "remote", "get-url", raw)
        if remote_url is None:
            raise ValueError(
                f"Unknown git remote '{raw}' in {repo_dir} "
                "(pass a full git URL or an existing remote name)"
            )
        url = remote_url
    else:
        url = raw
    url_lower = url.lower()
    for prefix, repl in _URL_REWRITES:
        if url_lower.startswith(prefix):
            url = repl + url[len(prefix) :]
            break
    return url.rstrip("/").removesuffix(".git").rstrip("/")


def _parse_github_spec(spec: str, default_repo: str) -> tuple[str, str | None]:
    cleaned = spec.strip()
    for prefix in _GITHUB_SPEC_PREFIXES:
        if cleaned.startswith(prefix):
            cleaned = cleaned.removeprefix(prefix)
            break
    repo_part, sep, branch_part = cleaned.partition(":")
    if sep and (not branch_part or any(ch.isspace() for ch in branch_part)):
        raise ValueError(
            f"Invalid GitHub spec '{spec}': expected non-empty branch after ':'"
        )
    if repo_part.endswith("/"):
        stripped_slash = repo_part.rstrip("/")
        if "/" not in stripped_slash:
            raise ValueError(
                f"Invalid GitHub spec '{spec}': expected USER[/REPO][:BRANCH]"
            )
        repo_part = stripped_slash
    trimmed_repo = repo_part.removesuffix(".git")
    if not trimmed_repo or any(ch.isspace() for ch in trimmed_repo):
        raise ValueError(
            f"Invalid GitHub spec '{spec}': expected USER[/REPO][:BRANCH]"
        )
    if "/" in trimmed_repo:
        owner, _, repo_name = trimmed_repo.partition("/")
        if not owner or not repo_name or "/" in repo_name:
            raise ValueError(
                f"Invalid GitHub spec '{spec}': expected USER[/REPO][:BRANCH]"
            )
        full_repo = trimmed_repo
    else:
        full_repo = f"{trimmed_repo}/{default_repo}"
    return f"https://github.com/{full_repo}", (branch_part if sep else None)


def _normalize_ref(ref: str) -> str:
    if ref.startswith("refs/") or _HEX_SHA_PATTERN.fullmatch(ref):
        return ref
    return f"refs/heads/{ref}"


def _resolve_revision(
    raw_rev: str, toolchain: str, fuchsia_dir: pathlib.Path | None
) -> str:
    if raw_rev == "integration":
        resolved_dir = (
            fuchsia_dir if fuchsia_dir is not None else _default_fuchsia_dir()
        )
        pinned = _read_manifest_toolchain_pin(resolved_dir, toolchain)
        if pinned is None:
            raise RuntimeError(
                f"Could not read pinned '{toolchain}' revision from "
                f"{resolved_dir / 'manifests' / 'toolchain'}"
            )
        return pinned
    return _normalize_ref(raw_rev)


def _is_readonly_upstream(url: str) -> bool:
    normalized = url.strip()
    if normalized.lower().startswith("git@github.com:"):
        host = "github.com"
        path = normalized[len("git@github.com:") :]
    else:
        parsed = urllib.parse.urlsplit(normalized)
        host = (parsed.hostname or "").rstrip(".").casefold()
        path = parsed.path
    if host in _READONLY_HOSTS:
        return True
    if host in {"github.com", "www.github.com", "ssh.github.com"}:
        owner = path.lstrip("/").split("/", 1)[0].casefold()
        return owner in _READONLY_GITHUB_ORGS
    return False


def _resolve_checkout_root(repo_dir: pathlib.Path) -> pathlib.Path:
    toplevel = _git_try_first(repo_dir, "rev-parse", "--show-toplevel")
    return pathlib.Path(toplevel) if toplevel is not None else repo_dir


def _is_toolchain_checkout(toolchain: str, repo_dir: pathlib.Path) -> bool:
    if toolchain == "clang":
        subdirs = ("llvm", "clang")
    else:
        subdirs = ("compiler", "library")
    return all((repo_dir / subdir).is_dir() for subdir in subdirs)


def _resolve_remote_sha(remote_url: str, ref: str) -> str:
    cmd = ("git", "ls-remote", remote_url, ref)
    with subprocess.Popen(
        cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        text=True,
    ) as proc:
        assert proc.stdout is not None
        tokens = proc.stdout.readline().split()
        for _ in proc.stdout:
            pass
        if proc.wait() != 0 or not tokens:
            raise RuntimeError(f"Could not resolve '{ref}' on '{remote_url}'")
        return str(tokens[0])


def _default_builder_for(toolchain: str, platform: str) -> str:
    builder = _BUILDERS_BY_PLATFORM.get((toolchain, platform))
    if builder is None:
        raise ValueError(
            f"Unsupported platform '{platform}' "
            f"(expected one of {', '.join(_SUPPORTED_PLATFORMS)})"
        )
    return builder


def _build_recipe_properties(
    request: _ToolchainBuildRequest, dry_run: bool
) -> Mapping[str, Any]:
    if request.toolchain == "clang":
        clang_props: dict[str, Any] = {
            "remote": request.remote_url,
            "revision": request.revision,
            "builders": {},
            "tot_builders": {},
            "lldb_builders": {},
            "rust_builders": {},
            "next_stage_toolchain_builders": {},
            "upload_package": False,
        }
        if request.two_stage:
            clang_props["do_2stage"] = True
        if request.reverts:
            clang_props["reverts"] = tuple(request.reverts)
        return clang_props

    rust_props: dict[str, Any] = {
        "remote": request.remote_url,
        "default_ref": request.revision,
        "builders": {},
        "next_stage_toolchain_builders": (),
        "upload_to_cipd": False,
    }
    if request.llvm_remote is not None and request.llvm_revision is not None:
        if (
            not _HEX_SHA_PATTERN.fullmatch(request.llvm_revision)
            and not dry_run
        ):
            resolved_llvm_rev = _resolve_remote_sha(
                request.llvm_remote, request.llvm_revision
            )
        else:
            resolved_llvm_rev = request.llvm_revision
        rust_props["llvm_repository"] = request.llvm_remote
        rust_props["llvm_revision"] = resolved_llvm_rev
        rust_props["use_prod_clang"] = False
    return rust_props


def _launch_toolchain_build(
    led: str,
    request: _ToolchainBuildRequest,
    dry_run: bool,
    suppress_dry_run_stdout: bool = False,
) -> tuple[str, Mapping[str, Any] | None]:
    props = _build_recipe_properties(request, dry_run=dry_run)
    edit_cmd = [led, "edit"]
    for key, val in props.items():
        edit_cmd.extend(("-p", f"{key}={json.dumps(val)}"))

    sys.stderr.write(
        f"Configuring {request.toolchain} build on {request.builder} "
        f"({request.remote_url} @ {request.revision})\n"
    )
    timeout = _STAGE2_TIMEOUT if request.two_stage else None
    launch_data = _run_led_job(
        led=led,
        builder=request.builder,
        extra_stages=(tuple(edit_cmd),),
        execution_timeout=timeout,
        dry_run=dry_run,
        capture_launch_json=True,
        suppress_stdout=dry_run and suppress_dry_run_stdout,
    )
    if dry_run:
        return f"<dry-run:{request.toolchain}>", None
    assert launch_data is not None
    buildbucket = launch_data.get("buildbucket")
    build_id = (
        buildbucket.get("build_id") if isinstance(buildbucket, dict) else None
    )
    if build_id is None:
        raise RuntimeError(
            f"Unexpected `led launch` output for {request.toolchain}: "
            "missing buildbucket.build_id"
        )
    bbid = str(build_id)
    sys.stderr.write(
        f"Launched {request.toolchain} build: "
        f"https://ci.chromium.org/b/{bbid}\n"
    )
    return bbid, launch_data


def _build_github_toolchain_requests(
    llvm_github: str | None,
    with_rust: bool,
    rust_github: str | None,
    platform: str,
    fuchsia_dir: pathlib.Path | None,
    dry_run: bool,
) -> Sequence[_ToolchainBuildRequest]:
    requests: list[_ToolchainBuildRequest] = []
    llvm_remote: str | None
    llvm_revision: str | None
    if llvm_github is not None:
        llvm_remote, llvm_branch = _parse_github_spec(
            llvm_github, "llvm-project"
        )
        llvm_ref = _normalize_ref(
            llvm_branch if llvm_branch is not None else "refs/heads/main"
        )
        if (with_rust or rust_github is not None) and not dry_run:
            if _HEX_SHA_PATTERN.fullmatch(llvm_ref):
                llvm_revision = llvm_ref
            else:
                llvm_revision = _resolve_remote_sha(llvm_remote, llvm_ref)
        else:
            llvm_revision = llvm_ref
        requests.append(
            _ToolchainBuildRequest(
                toolchain="clang",
                builder=_default_builder_for("clang", platform),
                remote_url=llvm_remote,
                revision=llvm_revision,
                two_stage=False,
                reverts=(),
                llvm_remote=None,
                llvm_revision=None,
            )
        )
    else:
        llvm_remote = None
        llvm_revision = None

    if rust_github is not None or with_rust:
        if rust_github is not None:
            rust_remote, rust_branch = _parse_github_spec(rust_github, "rust")
            rust_rev = _normalize_ref(
                rust_branch if rust_branch is not None else "refs/heads/main"
            )
        else:
            rust_remote = _UPSTREAM_REMOTES["rust"][1]
            rust_rev = _resolve_revision("integration", "rust", fuchsia_dir)
        requests.append(
            _ToolchainBuildRequest(
                toolchain="rust",
                builder=_default_builder_for("rust", platform),
                remote_url=rust_remote,
                revision=rust_rev,
                two_stage=False,
                reverts=(),
                llvm_remote=llvm_remote,
                llvm_revision=llvm_revision,
            )
        )
    return tuple(requests)


def _add_github_toolchain_args(parser: argparse.ArgumentParser):
    parser.add_argument(
        "--llvm-github",
        metavar="USER[/REPO][:BRANCH]",
        help="Build Clang from a GitHub fork via led",
    )
    parser.add_argument(
        "--with-rust",
        action="store_true",
        help="Also rebuild pinned Rust against --llvm-github",
    )
    parser.add_argument(
        "--rust-github",
        metavar="USER[/REPO][:BRANCH]",
        help="Build Rust from a GitHub fork via led",
    )


def _validate_github_toolchain_args(
    parser: argparse.ArgumentParser, args: argparse.Namespace
):
    if args.llvm_github is not None and args.clang is not None:
        parser.error("--llvm-github cannot be combined with --clang")
    if args.rust_github is not None and args.rust is not None:
        parser.error("--rust-github cannot be combined with --rust")
    if args.with_rust and args.llvm_github is None:
        parser.error("--with-rust requires --llvm-github")
    if args.with_rust and args.rust is not None:
        parser.error("--with-rust cannot be combined with --rust")


def _parse_build_args(argv: Sequence[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(
            "Launch a custom Clang or Rust toolchain build on LUCI via `led` "
            "from a personal GitHub fork branch or an upstream mirror revision."
        ),
        epilog="\n".join(
            (
                "Stdout:",
                '  default   `led launch` JSON (`{"buildbucket": {"build_id": ...}}`)',
                "  --wait    RBE-CAS digest (`<sha256>/<size>`)",
                "",
                "Examples:",
                "  %(prog)s clang -C /path/to/llvm-project --github octocat:my-branch --push",
                "  %(prog)s clang --github octocat:my-branch --wait",
                "  %(prog)s rust --llvm-github octocat:my-llvm",
                "  %(prog)s rust --github octocat:my-rust --llvm-github octocat:my-llvm",
            )
        ),
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("toolchain", choices=("clang", "rust"))
    parser.add_argument(
        "-C",
        "--repo-dir",
        type=pathlib.Path,
        default=pathlib.Path("."),
        help="Local toolchain checkout",
    )
    parser.add_argument(
        "--fuchsia-dir",
        type=pathlib.Path,
        default=None,
        help="Fuchsia checkout used to resolve 'integration' manifest pins",
    )
    parser.add_argument(
        "-g", "--github", metavar="USER[/REPO][:BRANCH]", help="GitHub fork"
    )
    parser.add_argument("-r", "--remote", help="Git remote name or URL")
    parser.add_argument(
        "-b",
        "--revision",
        help="Branch name, refs/..., 40-hex SHA, or 'integration'",
    )
    parser.add_argument(
        "--push", action="store_true", help="Push HEAD before launching"
    )
    parser.add_argument(
        "--platform",
        default="linux-amd64",
        choices=_SUPPORTED_PLATFORMS,
        help="Host CIPD platform to build (default: linux-amd64)",
    )
    parser.add_argument("-B", "--builder", help="Override LUCI builder")
    parser.add_argument(
        "--2stage",
        dest="two_stage",
        action="store_true",
        help="2-stage Clang build (with extended 6h execution timeout)",
    )
    parser.add_argument(
        "--revert",
        action="append",
        default=[],
        metavar="SHA",
        help="Revert Clang SHA (repeatable)",
    )
    parser.add_argument(
        "--llvm-github",
        metavar="USER[/REPO][:BRANCH]",
        help="Custom LLVM GitHub fork for Rust",
    )
    parser.add_argument("--llvm-remote", help="Custom llvm_repository for Rust")
    parser.add_argument(
        "--llvm-revision",
        help="Custom llvm_revision for Rust (or 'integration')",
    )
    parser.add_argument(
        "-w", "--wait", action="store_true", help="Wait and print CAS digest"
    )
    parser.add_argument(
        "-n", "--dry-run", action="store_true", help="Print edited led JSON"
    )
    args = parser.parse_intermixed_args(argv)
    if args.github is not None and args.remote is not None:
        parser.error("--github cannot be combined with --remote")
    if args.llvm_github is not None and args.llvm_remote is not None:
        parser.error("--llvm-github cannot be combined with --llvm-remote")
    if args.toolchain == "clang" and (
        args.llvm_github is not None
        or args.llvm_remote is not None
        or args.llvm_revision is not None
    ):
        parser.error("--llvm-* flags apply only to 'rust' builds")
    if args.toolchain == "rust" and (args.two_stage or args.revert):
        parser.error("--2stage and --revert apply only to 'clang' builds")
    return args


def _parse_launch_args(argv: Sequence[str] | None) -> _LaunchConfig:
    parser = argparse.ArgumentParser(
        usage=(
            "%(prog)s <builder_name> <clang_cas_digest_or_bbid>\n"
            "       %(prog)s [options] <builder_name>"
        ),
        description=(
            "Launch a Fuchsia trybuilder via `led` with custom package "
            "overrides on `$fuchsia/checkout`."
        ),
        epilog="\n".join(
            (
                "Each <SPEC> may be an RBE-CAS digest (<sha256>/<size>), a",
                "Buildbucket build ID/URL, or `led-build-toolchain` JSON.",
                "Alternatively, pass `--llvm-github` (with optional `--with-rust`)",
                "and/or `--rust-github` to launch the toolchain build(s) via `led`,",
                "wait for their CAS digest(s), and launch the Fuchsia trybuilder.",
                "",
                "Examples:",
                "  %(prog)s core.x64-lto <clang_digest>",
                "  %(prog)s --llvm-github octocat:my-llvm --with-rust core.x64-debug",
                "  %(prog)s --clang <clang_digest> --rust <rust_digest> \\",
                "    --cl https://fuchsia-review.googlesource.com/c/fuchsia/+/123456/1 \\",
                "    core.x64-debug",
            )
        ),
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("positional", nargs="+", help=argparse.SUPPRESS)
    for cli_flag, _, _ in _LAUNCH_CHECKOUT_FLAGS:
        parser.add_argument(
            f"--{cli_flag}",
            metavar="SPEC",
            help=f"{cli_flag} RBE-CAS digest or Buildbucket build ID/URL",
        )
    _add_github_toolchain_args(parser)
    parser.add_argument(
        "--platform",
        default="linux-amd64",
        choices=_SUPPORTED_PLATFORMS,
        help="Host platform for --llvm-github/--rust-github (default: linux-amd64)",
    )
    parser.add_argument(
        "-C",
        "--fuchsia-dir",
        type=pathlib.Path,
        default=None,
        help="Fuchsia checkout for 'integration' manifest pins and builder properties",
    )
    parser.add_argument(
        "--cas-instance",
        default=_DEFAULT_CAS_INSTANCE,
        help=f"CAS instance (default: {_DEFAULT_CAS_INSTANCE})",
    )
    parser.add_argument("--cl", metavar="GERRIT_URL", help="Gerrit CL URL")
    parser.add_argument(
        "-n", "--dry-run", action="store_true", help="Print edited led JSON"
    )
    args = parser.parse_intermixed_args(argv)

    if len(args.positional) == 2 and args.clang is None:
        raw_builder, args.clang = args.positional
    elif len(args.positional) == 1:
        raw_builder = args.positional[0]
    else:
        parser.error(
            "expected `<builder> <clang_spec>` or `[options] <builder>`"
        )

    _validate_github_toolchain_args(parser, args)

    spec_pairs = tuple(
        (prop_field, spec)
        for _, attr_name, prop_field in _LAUNCH_CHECKOUT_FLAGS
        if (spec := getattr(args, attr_name)) is not None
    )
    if not spec_pairs and args.llvm_github is None and args.rust_github is None:
        parser.error(
            "at least one package override or --llvm-github/--rust-github is required"
        )

    if ":" not in raw_builder and "/" not in raw_builder:
        builder = f"fuchsia/try:{raw_builder}"
    else:
        builder = raw_builder
    return _LaunchConfig(
        builder=builder,
        spec_pairs=spec_pairs,
        cas_instance=args.cas_instance,
        llvm_github=args.llvm_github,
        with_rust=args.with_rust,
        rust_github=args.rust_github,
        platform=args.platform,
        fuchsia_dir=args.fuchsia_dir,
        gerrit_cl=args.cl,
        dry_run=args.dry_run,
    )


def _get_nested_dict(
    mapping: Mapping[str, Any], path: Sequence[str]
) -> Mapping[str, Any]:
    current = mapping
    for key in path:
        next_val = current.get(key)
        if not isinstance(next_val, dict):
            return {}
        current = next_val
    return current


def _is_safe_path_component(component: str) -> bool:
    return (
        bool(component)
        and component not in (".", "..")
        and "/" not in component
        and "\\" not in component
        and "\x00" not in component
    )


def _parse_builder_id(
    raw_build: Mapping[str, Any],
    raw_props: Mapping[str, Any],
    builder_spec: str,
) -> tuple[str, str, str] | None:
    raw_builder = _get_nested_dict(raw_build, ("builder",))
    project = raw_builder.get("project")
    bucket = raw_builder.get("bucket")
    builder_name = raw_builder.get("builder")
    if not (
        isinstance(project, str)
        and project
        and isinstance(bucket, str)
        and bucket
        and isinstance(builder_name, str)
        and builder_name
    ):
        if ":" in builder_spec:
            proj_bucket, _, spec_builder = builder_spec.partition(":")
            parts = (*proj_bucket.split("/"), spec_builder)
        else:
            parts = tuple(builder_spec.split("/"))
        if len(parts) != 3 or not all(parts):
            return None
        project, bucket, builder_name = parts
    if bucket.endswith(".shadow"):
        led_props = _get_nested_dict(raw_props, ("$recipe_engine/led",))
        shadowed = led_props.get("shadowed_bucket")
        if isinstance(shadowed, str) and shadowed:
            bucket = shadowed
        else:
            bucket = bucket.removesuffix(".shadow")
    return project, bucket, builder_name


def _read_bootstrapped_checkout_properties(
    raw_job: Mapping[str, Any],
    builder_spec: str,
    fuchsia_dir: pathlib.Path | None,
) -> Mapping[str, Any]:
    raw_build = _get_nested_dict(
        raw_job, ("buildbucket", "bbagent_args", "build")
    )
    raw_props = _get_nested_dict(raw_build, ("input", "properties"))
    if not raw_props.get("led_builder_is_bootstrapped"):
        return {}
    builder_id = _parse_builder_id(raw_build, raw_props, builder_spec)
    if builder_id is None or not all(
        _is_safe_path_component(part) for part in builder_id
    ):
        sys.stderr.write(
            f"Warning: could not resolve bootstrapped builder path for "
            f"'{builder_spec}'; pre-configured $fuchsia/checkout keys may "
            "not be preserved.\n"
        )
        return {}
    project, bucket, builder_name = builder_id
    resolved_fuchsia_dir = (
        fuchsia_dir if fuchsia_dir is not None else _default_fuchsia_dir()
    )
    generated_root = (
        resolved_fuchsia_dir / "integration" / "infra" / "config" / "generated"
    ).resolve()
    props_path = (
        generated_root
        / project
        / "properties"
        / bucket
        / f"{builder_name}.json"
    ).resolve()
    if props_path == generated_root or not props_path.is_relative_to(
        generated_root
    ):
        sys.stderr.write(
            f"Warning: bootstrapped builder properties path '{props_path}' "
            f"escapes '{generated_root}'; ignoring.\n"
        )
        return {}
    if not props_path.is_file():
        sys.stderr.write(
            f"Warning: bootstrapped builder properties file not found at "
            f"{props_path}; pre-configured $fuchsia/checkout keys may not "
            "be preserved (pass -C/--fuchsia-dir to a checkout with "
            "integration/).\n"
        )
        return {}
    try:
        parsed = json.loads(props_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as err:
        sys.stderr.write(
            f"Warning: failed to read bootstrapped builder properties at "
            f"{props_path}: {err}\n"
        )
        return {}
    if not isinstance(parsed, dict):
        sys.stderr.write(
            f"Warning: bootstrapped builder properties at {props_path} "
            "is not a JSON object; ignoring.\n"
        )
        return {}
    return _get_nested_dict(parsed, ("$fuchsia/checkout",))


def build_toolchain_main(argv: Sequence[str] | None = None) -> int:
    """CLI entrypoint for `led-build-toolchain`."""
    args = _parse_build_args(argv)
    default_repo, default_remote = _UPSTREAM_REMOTES[args.toolchain]

    try:
        gh_url: str | None
        gh_branch: str | None
        if args.github is not None:
            gh_url, gh_branch = _parse_github_spec(args.github, default_repo)
        else:
            gh_url = None
            gh_branch = None

        needs_local_repo = (
            args.push
            or args.remote is not None
            or (args.revision is None and gh_branch is None)
        )
        checkout_root = (
            _resolve_checkout_root(args.repo_dir)
            if needs_local_repo
            else args.repo_dir
        )
        in_checkout = (
            _is_toolchain_checkout(args.toolchain, checkout_root)
            if needs_local_repo
            else False
        )

        if gh_url is not None:
            remote_url = gh_url
            if args.push and in_checkout:
                push_remote = next(
                    (
                        remote_name
                        for remote_name in _git_lines_checked(
                            checkout_root, "remote"
                        )
                        if _normalize_git_url(
                            remote_name, checkout_root
                        ).casefold()
                        == remote_url.casefold()
                    ),
                    remote_url,
                )
            else:
                push_remote = remote_url
        elif args.remote is not None:
            push_remote = args.remote
            remote_url = _normalize_git_url(args.remote, checkout_root)
        elif (
            args.push
            and in_checkout
            and (
                fork_url := _git_try_first(
                    checkout_root, "remote", "get-url", "fork"
                )
            )
            is not None
        ):
            push_remote = "fork"
            remote_url = _normalize_git_url(fork_url, checkout_root)
        else:
            remote_url = default_remote
            push_remote = default_remote

        llvm_remote: str | None
        llvm_rev: str | None
        if args.llvm_github is not None:
            llvm_remote, llvm_branch = _parse_github_spec(
                args.llvm_github, "llvm-project"
            )
            raw_llvm_rev = (
                args.llvm_revision
                if args.llvm_revision is not None
                else (
                    llvm_branch
                    if llvm_branch is not None
                    else "refs/heads/main"
                )
            )
            llvm_rev = _resolve_revision(
                raw_llvm_rev, "clang", args.fuchsia_dir
            )
        elif args.llvm_remote is not None or args.llvm_revision is not None:
            raw_llvm_remote = (
                args.llvm_remote
                if args.llvm_remote is not None
                else _UPSTREAM_REMOTES["clang"][1]
            )
            if "://" not in raw_llvm_remote and not raw_llvm_remote.startswith(
                "git@"
            ):
                raise ValueError(
                    "--llvm-remote must be a git repository URL "
                    f"(got '{raw_llvm_remote}')"
                )
            llvm_remote = _normalize_git_url(raw_llvm_remote, checkout_root)
            llvm_rev = _resolve_revision(
                args.llvm_revision
                if args.llvm_revision is not None
                else "refs/heads/main",
                "clang",
                args.fuchsia_dir,
            )
        else:
            llvm_remote = None
            llvm_rev = None

        has_custom_llvm = llvm_remote is not None
        explicit_rev = args.revision if args.revision is not None else gh_branch
        if explicit_rev is not None:
            revision = _resolve_revision(
                explicit_rev, args.toolchain, args.fuchsia_dir
            )
        elif in_checkout and (
            args.push or not _is_readonly_upstream(remote_url)
        ):
            branch = _git_try_first(
                checkout_root, "symbolic-ref", "--quiet", "--short", "HEAD"
            )
            if branch is not None:
                revision = _normalize_ref(branch)
            else:
                head_sha = _git_try_first(checkout_root, "rev-parse", "HEAD")
                revision = (
                    head_sha if head_sha is not None else "refs/heads/main"
                )
        elif (
            args.toolchain == "rust"
            and has_custom_llvm
            and _is_readonly_upstream(remote_url)
        ):
            revision = _resolve_revision(
                "integration", "rust", args.fuchsia_dir
            )
        else:
            revision = "refs/heads/main"

        if args.builder is not None:
            if ":" not in args.builder and "/" not in args.builder:
                builder = f"fuchsia/toolchain.ci:{args.builder}"
            else:
                builder = args.builder
        else:
            builder = _default_builder_for(args.toolchain, args.platform)

        if args.push:
            if not in_checkout:
                raise ValueError(
                    f"--push for '{args.toolchain}' requires "
                    f"-C/--repo-dir to point to a local {default_repo} "
                    f"checkout (got '{args.repo_dir}')"
                )
            if _is_readonly_upstream(remote_url):
                raise ValueError(
                    f"Cannot --push to read-only upstream '{remote_url}'. "
                    "Pass --github <user>[:<branch>] or --remote <fork>"
                )
            if not revision.startswith("refs/"):
                raise ValueError(
                    f"--push requires a branch ref (got '{revision}')"
                )
            push_cmd = (
                "git",
                "-C",
                str(checkout_root),
                "push",
                push_remote,
                f"HEAD:{revision}",
            )
            if args.dry_run:
                sys.stderr.write(f"[dry-run] {' '.join(push_cmd)}\n")
            else:
                sys.stderr.write(
                    f"Pushing HEAD in {checkout_root} to "
                    f"{push_remote} {revision}...\n"
                )
                subprocess.run(push_cmd, stdout=sys.stderr, check=True)

        request = _ToolchainBuildRequest(
            toolchain=args.toolchain,
            builder=builder,
            remote_url=remote_url,
            revision=revision,
            two_stage=args.two_stage,
            reverts=tuple(args.revert),
            llvm_remote=llvm_remote,
            llvm_revision=llvm_rev,
        )
        led = _find_luci_led()
        bbid, launch_data = _launch_toolchain_build(
            led, request, dry_run=args.dry_run
        )
        if launch_data is None:
            return 0

        if not args.wait:
            json.dump(launch_data, sys.stdout)
            sys.stdout.write("\n")
            return 0

        sys.stderr.write(f"Waiting for build {bbid}...\n")
        try:
            digest = _wait_for_cas_digest(bbid)
        except RuntimeError as err:
            sys.stderr.write(f"Error: {err}\n")
            return 125
        except BaseException:
            _report_launched_builds((bbid,))
            raise
        sys.stderr.write(f"CAS digest: {digest}\n")
        print(digest)
        return 0
    except (
        OSError,
        RuntimeError,
        ValueError,
        subprocess.CalledProcessError,
        json.JSONDecodeError,
    ) as err:
        sys.stderr.write(f"Error: {err}\n")
        return 1


def launch_fuchsia_main(argv: Sequence[str] | None = None) -> int:
    """CLI entrypoint for `led-launch-fuchsia`."""
    config = _parse_launch_args(argv)
    try:
        led = _find_luci_led()
        # Validate static specs upfront before launching any `led` builds.
        for prop_field, spec in config.spec_pairs:
            if _extract_bbid(spec.strip()) is None:
                _resolve_cas_digest_spec(prop_field, spec, config.dry_run)

        all_pairs = list(config.spec_pairs)
        dry_run_pairs: list[tuple[str, str]] = []
        launched_bbids: list[str] = []
        try:
            if config.llvm_github is not None or config.rust_github is not None:
                prop_by_toolchain = {
                    "clang": "clang_toolchain",
                    "rust": "rust_toolchain",
                }
                requests = _build_github_toolchain_requests(
                    llvm_github=config.llvm_github,
                    with_rust=config.with_rust,
                    rust_github=config.rust_github,
                    platform=config.platform,
                    fuchsia_dir=config.fuchsia_dir,
                    dry_run=config.dry_run,
                )
                for req in requests:
                    bbid, _ = _launch_toolchain_build(
                        led,
                        req,
                        dry_run=config.dry_run,
                        suppress_dry_run_stdout=True,
                    )
                    if config.dry_run:
                        dry_run_pairs.append(
                            (prop_by_toolchain[req.toolchain], bbid)
                        )
                    else:
                        launched_bbids.append(bbid)
                        all_pairs.append(
                            (prop_by_toolchain[req.toolchain], bbid)
                        )

            resolved_pairs = (
                *_resolve_pairs_parallel(
                    tuple(all_pairs),
                    config.dry_run,
                    lambda key, spec, cancel_scope: _resolve_cas_digest_spec(
                        key, spec, config.dry_run, cancel_scope=cancel_scope
                    ),
                ),
                *dry_run_pairs,
            )
            launched_bbids.clear()
        finally:
            _report_launched_builds(launched_bbids)
        checkout_props: dict[str, dict[str, str]] = {}
        for prop_field, digest in resolved_pairs:
            entry = {"cas_digest": digest}
            if config.cas_instance:
                entry["cas_instance"] = config.cas_instance
            checkout_props[prop_field] = entry

        raw_job = _run_pipeline(
            ((led, "get-builder", config.builder),), capture_json=True
        )
        assert raw_job is not None
        raw_props = _get_nested_dict(
            raw_job,
            ("buildbucket", "bbagent_args", "build", "input", "properties"),
        )
        inline_checkout = _get_nested_dict(raw_props, ("$fuchsia/checkout",))
        bootstrapped_checkout = _read_bootstrapped_checkout_properties(
            raw_job, config.builder, config.fuchsia_dir
        )
        merged_checkout = {
            **bootstrapped_checkout,
            **inline_checkout,
            **checkout_props,
        }

        extra_stages: list[Sequence[str]] = []
        if config.gerrit_cl is not None:
            extra_stages.append((led, "edit-cr-cl", config.gerrit_cl))
        extra_stages.append(
            (
                led,
                "edit",
                "-p",
                f"$fuchsia/checkout={json.dumps(merged_checkout)}",
            )
        )
        _run_led_job(
            led=led,
            builder=config.builder,
            extra_stages=tuple(extra_stages),
            execution_timeout=None,
            dry_run=config.dry_run,
            capture_launch_json=False,
            initial_job=raw_job,
        )
        return 0
    except (
        OSError,
        RuntimeError,
        ValueError,
        subprocess.CalledProcessError,
        json.JSONDecodeError,
    ) as err:
        sys.stderr.write(f"Error: {err}\n")
        return 1
