#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Fetch an on-demand CIPD prebuilt package via `jiri fetch-package` and materialize it in bazel-out/."""

import argparse
import contextlib
import errno
import os
import pwd
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
from collections.abc import Collection, Iterator, Mapping, Sequence
from pathlib import Path

# Add the checkout/execroot root to sys.path because Bazel invokes Python
# directly without the project-standard PYTHONPATH that includes FUCHSIA_DIR.
_IMPORT_ROOT = Path(os.path.abspath(__file__)).parent.parent.parent.parent
_DEFAULT_FUCHSIA_DIR = Path(__file__).resolve().parent.parent.parent.parent
if str(_IMPORT_ROOT) not in sys.path:
    sys.path.insert(0, str(_IMPORT_ROOT))

from build.scripts import luci  # noqa: E402

_TERMINATE_GRACE_SECONDS = 5.0
_BUILD_AUTH_CONFIG_RELPATH = Path(".fx", "config", "build-auth")
_MIN_TEMP_STAGE_FREE_BYTES = 8 * 1024 * 1024 * 1024
_MOUNTINFO_PATH = Path("/proc/self/mountinfo")


def _is_machine_build_auth(fuchsia_dir: Path) -> bool:
    """Returns True if `.fx/config/build-auth` sets `auth_type=machine`."""
    try:
        text = (fuchsia_dir / _BUILD_AUTH_CONFIG_RELPATH).read_text(
            encoding="utf-8", errors="replace"
        )
    except OSError:
        return False
    for line in text.splitlines():
        key, sep, value = line.partition("#")[0].partition("=")
        if not sep:
            continue
        if key.strip() == "auth_type":
            val = value.strip().strip("'\"")
            if val and val != "auto":
                return val == "machine"
    return False


def _build_jiri_env(env: Mapping[str, str]) -> dict[str, str]:
    """Builds the subprocess environment for `jiri fetch-package`.

    Bazel runs `CipdPrebuiltFetch` with `--incompatible_strict_action_env=true`,
    which strips `HOME`, `LUCI_AUTH_CREDENTIAL_HELPER`, and `LUCI_CONTEXT`.
    Because this action already runs locally and unsandboxed, restore `HOME`
    from the host user database and auto-detect `sso-cred-helper` when no LUCI
    auth env vars are present so private CIPD prebuilts can authenticate on
    developer workstations without modifying Bazel's action cache keys.
    """
    jiri_env = dict(env)
    if not jiri_env.get("HOME"):
        try:
            pw_dir = pwd.getpwuid(os.getuid()).pw_dir
        except KeyError:
            pw_dir = ""
        if pw_dir:
            jiri_env["HOME"] = pw_dir

    sso_cred_helper = luci.detect_credential_helper(jiri_env)
    if sso_cred_helper:
        jiri_env[luci.ENV_LUCI_AUTH_CREDENTIAL_HELPER] = sso_cred_helper

    return jiri_env


@contextlib.contextmanager
def _jiri_env(
    env: Mapping[str, str],
    fuchsia_dir: Path,
) -> Iterator[dict[str, str]]:
    """Yields the `jiri fetch-package` env, adding GCE auth when appropriate.

    When no LUCI auth env vars or `sso-cred-helper` are present and the
    checkout is configured for `auth_type=machine` (e.g. GCE/TBI VMs), probes
    GCE metadata token minting and provides a temporary executable wrapper
    around `//build/scripts/luci.py` as `LUCI_AUTH_CREDENTIAL_HELPER`.
    """
    jiri_env = _build_jiri_env(env)
    if (
        luci.ENV_LUCI_AUTH_CREDENTIAL_HELPER not in jiri_env
        and not jiri_env.get("LUCI_CONTEXT")
        and _is_machine_build_auth(fuchsia_dir)
        and luci.has_gce_metadata_credentials()
    ):
        with luci.gce_credential_helper() as helper_path:
            jiri_env[luci.ENV_LUCI_AUTH_CREDENTIAL_HELPER] = helper_path
            yield jiri_env
        return
    yield jiri_env


def _run_jiri(
    cmd: Sequence[str],
    cwd: Path,
    has_sigterm_handler: bool,
    env: Mapping[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    """Run `jiri`, terminating it gracefully before escalating to SIGKILL."""
    with subprocess.Popen(
        cmd,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    ) as proc:
        try:
            stdout, stderr = proc.communicate()
        except BaseException:
            prev_handler = None
            if has_sigterm_handler:
                prev_handler = signal.signal(signal.SIGTERM, signal.SIG_IGN)
            try:
                if proc.stdout is not None:
                    proc.stdout.close()
                if proc.stderr is not None:
                    proc.stderr.close()
                proc.terminate()
                try:
                    proc.wait(timeout=_TERMINATE_GRACE_SECONDS)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
            finally:
                if prev_handler is not None:
                    signal.signal(signal.SIGTERM, prev_handler)
            raise
        return subprocess.CompletedProcess(
            args=cmd,
            returncode=proc.returncode,
            stdout=stdout,
            stderr=stderr,
        )


def _validate_allowed_path(
    resolved_path: Path, allowed_roots: Collection[Path]
) -> None:
    """Ensure `resolved_path` stays within one of `allowed_roots`."""
    if not any(resolved_path.is_relative_to(root) for root in allowed_roots):
        allowed_desc = ", ".join(str(r) for r in allowed_roots)
        raise ValueError(
            f"Refusing to materialize path outside allowed prebuilt/CIPD roots "
            f"({allowed_desc}): {resolved_path}"
        )


def _is_casfs_path(path: Path) -> bool:
    """Return True if `path` resides on a `casfs` FUSE mount."""
    try:
        dev = os.stat(path).st_dev
    except OSError:
        return False
    dev_id = f"{os.major(dev)}:{os.minor(dev)}"
    try:
        mountinfo = _MOUNTINFO_PATH.read_text(
            encoding="utf-8", errors="replace"
        )
    except OSError:
        return False
    for line in mountinfo.splitlines():
        before_sep, sep, after_sep = line.rpartition(" - ")
        if not sep:
            continue
        fields = before_sep.split()
        after_fields = after_sep.split()
        if len(fields) >= 3 and after_fields and fields[2] == dev_id:
            return after_fields[0] == "casfs"
    return False


def _select_stage_parent(output_parent: Path) -> Path:
    """Return the parent directory for temporary `jiri` package staging.

    Keep staging next to `output_parent` on standard filesystems so fetched
    files can be hardlinked into `bazel-out/`. When `output_parent` is on
    `casfs`, stage in a non-`casfs` temporary directory with sufficient free
    space to avoid multi-minute CASFS FUSE unlink storms on large packages.
    """
    if not _is_casfs_path(output_parent):
        return output_parent
    temp_root = Path(tempfile.gettempdir())
    if not temp_root.is_dir() or _is_casfs_path(temp_root):
        return output_parent
    try:
        if shutil.disk_usage(temp_root).free < _MIN_TEMP_STAGE_FREE_BYTES:
            return output_parent
    except OSError:
        return output_parent
    return temp_root


def _link_or_copy_file(
    src: str | Path,
    dst: str | Path,
    *,
    allow_hardlink: bool,
) -> None:
    """Materialize a file from `src` to `dst` using a hardlink (when allowed) or copy."""
    src_path = Path(src).resolve()
    dst_path = Path(dst)
    dst_path.parent.mkdir(parents=True, exist_ok=True)
    if dst_path.exists() or dst_path.is_symlink():
        dst_path.unlink()
    if allow_hardlink:
        try:
            os.link(src_path, dst_path)
            return
        except OSError:
            pass
    shutil.copy2(src_path, dst_path)


def _link_or_copy_resolved_file(
    src: str | os.PathLike[str],
    dst: str | os.PathLike[str],
    *,
    allow_hardlink: bool,
) -> bool:
    """Materialize an already-resolved regular file into a freshly created dir.

    Returns whether hardlinking remains viable for sibling entries.
    """
    if allow_hardlink:
        try:
            os.link(src, dst)
            return True
        except FileExistsError:
            os.unlink(dst)
            try:
                os.link(src, dst)
                return True
            except OSError as err:
                shutil.copy2(src, dst)
                return err.errno != errno.EXDEV
        except OSError as err:
            shutil.copy2(src, dst)
            return err.errno != errno.EXDEV
    shutil.copy2(src, dst)
    return False


def _make_dirs_writable(root: Path) -> None:
    """Ensure all real directories under `root` are user-accessible for deletion.

    Only directories (never symlinks or regular files) are chmod'd so cleanup
    does not mutate the mode of hardlinked outputs/cache files or dereference
    symlinks outside `root`.
    """
    stack = [os.fspath(root)]
    while stack:
        current = stack.pop()
        try:
            mode = os.lstat(current).st_mode
            if not stat.S_ISDIR(mode):
                continue
            if (mode & stat.S_IRWXU) != stat.S_IRWXU:
                os.chmod(current, stat.S_IMODE(mode) | stat.S_IRWXU)
        except OSError:
            continue
        try:
            with os.scandir(current) as entries:
                for entry in entries:
                    if entry.is_dir(follow_symlinks=False):
                        stack.append(entry.path)
        except OSError:
            continue


def _rmtree_readonly(path: Path) -> None:
    """Remove a directory tree that may contain read-only CIPD directories."""
    if path.is_symlink():
        path.unlink()
        return
    if not path.exists():
        return
    _make_dirs_writable(path)
    shutil.rmtree(path)


def _materialize_tree(
    src_root: Path,
    src_dir: Path,
    dst_dir: Path,
    allowed_roots: Collection[Path],
    active_dirs: frozenset[Path],
    *,
    allow_hardlink: bool = True,
) -> bool:
    """Recursively materialize `src_dir` into `dst_dir`.

    Relative symlinks whose resolved targets remain inside `src_root` are
    preserved as symlinks. Symlinks pointing outside `src_root` (such as CIPD
    `install_mode=symlink` installs pointing into `../../../.cipd/pkgs/...`)
    are validated to remain within `allowed_roots` (`<fuchsia_dir>/.cipd`,
    `<fuchsia_dir>/.jiri_root/packages`, `<fuchsia_dir>/prebuilt`, or the
    staging directory), checked for cycles via `active_dirs`, and dereferenced
    via hardlink or copy so they remain valid inside `bazel-out/`. Strips
    `.jiri_cache_hash` stamps.
    """
    os.makedirs(dst_dir, exist_ok=True)
    hardlink_viable = allow_hardlink
    with os.scandir(src_dir) as entries:
        for entry in entries:
            if entry.name == ".jiri_cache_hash":
                continue
            dst_entry = dst_dir / entry.name
            if entry.is_symlink():
                link_target = os.readlink(entry.path)
                resolved = Path(entry.path).resolve()
                if not os.path.isabs(link_target) and resolved.is_relative_to(
                    src_root
                ):
                    os.symlink(link_target, dst_entry)
                    continue

                _validate_allowed_path(resolved, allowed_roots)
                if resolved.is_dir():
                    if resolved in active_dirs:
                        raise ValueError(
                            f"Circular directory symlink detected: {entry.path} -> {resolved}"
                        )
                    hardlink_viable = _materialize_tree(
                        resolved,
                        resolved,
                        dst_entry,
                        allowed_roots,
                        active_dirs | {resolved},
                        allow_hardlink=hardlink_viable,
                    )
                elif resolved.is_file():
                    hardlink_viable = _link_or_copy_resolved_file(
                        resolved,
                        dst_entry,
                        allow_hardlink=hardlink_viable,
                    )
                else:
                    raise ValueError(
                        f"Dangling external symlink in prebuilt directory: {entry.path} -> {link_target}"
                    )
            elif entry.is_dir(follow_symlinks=False):
                hardlink_viable = _materialize_tree(
                    src_root,
                    Path(entry.path),
                    dst_entry,
                    allowed_roots,
                    active_dirs | {Path(entry.path)},
                    allow_hardlink=hardlink_viable,
                )
            else:
                hardlink_viable = _link_or_copy_resolved_file(
                    entry.path,
                    dst_entry,
                    allow_hardlink=hardlink_viable,
                )
    return hardlink_viable


def _materialize_directory(
    src_dir: Path,
    dst_dir: Path,
    allowed_roots: Collection[Path],
    *,
    allow_hardlink: bool,
) -> None:
    """Materialize a directory tree from `src_dir` to `dst_dir` using hardlinks or copies."""
    src_dir_resolved = src_dir.resolve()
    _validate_allowed_path(src_dir_resolved, allowed_roots)
    if dst_dir.exists() or dst_dir.is_symlink():
        if dst_dir.is_dir() and not dst_dir.is_symlink():
            _rmtree_readonly(dst_dir)
        else:
            dst_dir.unlink()
    try:
        _materialize_tree(
            src_dir_resolved,
            src_dir_resolved,
            dst_dir,
            allowed_roots,
            frozenset({src_dir_resolved}),
            allow_hardlink=allow_hardlink,
        )
    except BaseException:
        shutil.rmtree(dst_dir, ignore_errors=True)
        raise


def _has_in_source_prebuilt(path: Path) -> bool:
    """Return True if `path` exists in-source with content to stage.

    Empty leftover directories (or directories containing only
    `.jiri_cache_hash`, such as from uninstalled or optional packages) are
    treated as absent so callers fall back to `jiri fetch-package`.
    """
    if not path.exists():
        return False
    if path.is_dir():
        try:
            with os.scandir(path) as entries:
                return any(
                    entry.name != ".jiri_cache_hash" for entry in entries
                )
        except OSError:
            return False
    return True


def _materialize_output(
    src_path: Path,
    output_file: Path | None,
    output_dir: Path | None,
    allowed_roots: Collection[Path],
    *,
    allow_hardlink: bool,
) -> int:
    """Validate and materialize `src_path` to either `output_file` or `output_dir`."""
    try:
        if output_file is not None:
            if not src_path.is_file():
                print(
                    f"ERROR: Expected a file at {src_path}, but found a directory. "
                    "Use `cipd_prebuilt_directory` instead of `cipd_prebuilt_file`.",
                    file=sys.stderr,
                )
                return 1
            _validate_allowed_path(src_path.resolve(), allowed_roots)
            _link_or_copy_file(
                src_path, output_file, allow_hardlink=allow_hardlink
            )
        elif output_dir is not None:
            if not src_path.is_dir():
                print(
                    f"ERROR: Expected a directory at {src_path}, but found a file. "
                    "Use `cipd_prebuilt_file` instead of `cipd_prebuilt_directory`.",
                    file=sys.stderr,
                )
                return 1
            _materialize_directory(
                src_path,
                output_dir,
                allowed_roots,
                allow_hardlink=allow_hardlink,
            )
    except ValueError as err:
        print(f"ERROR: {err}", file=sys.stderr)
        return 1
    return 0


def main(argv: Sequence[str], env: Mapping[str, str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--path",
        required=True,
        help="Prebuilt path relative to Fuchsia root (e.g. 'prebuilt/third_party/...').",
    )
    parser.add_argument(
        "--fuchsia-dir",
        type=Path,
        default=None,
        help="Path to Fuchsia root directory (defaults to FUCHSIA_DIR env var or inferred from script path).",
    )
    parser.add_argument(
        "--jiri-bin",
        type=Path,
        default=None,
        help="Path to the jiri binary (defaults to the checkout's prebuilt jiri binary).",
    )
    output_group = parser.add_mutually_exclusive_group(required=True)
    output_group.add_argument(
        "--output-file",
        type=Path,
        help="Destination path for a single file output.",
    )
    output_group.add_argument(
        "--output-dir",
        type=Path,
        help="Destination path for a directory output.",
    )
    args = parser.parse_args(argv)

    if args.fuchsia_dir is not None:
        fuchsia_dir = args.fuchsia_dir.resolve()
    elif "FUCHSIA_DIR" in env:
        fuchsia_dir = Path(env["FUCHSIA_DIR"]).resolve()
    else:
        fuchsia_dir = _DEFAULT_FUCHSIA_DIR

    if not (fuchsia_dir / ".jiri_root").is_dir():
        print(
            f"ERROR: Fuchsia root directory '{fuchsia_dir}' does not contain a '.jiri_root' directory.",
            file=sys.stderr,
        )
        return 1

    norm_path = args.path.removeprefix("//").strip("/")
    if not norm_path.startswith("prebuilt/") or ".." in Path(norm_path).parts:
        print(
            f"ERROR: Prebuilt path must stay under 'prebuilt/', got: {args.path}",
            file=sys.stderr,
        )
        return 1

    if args.jiri_bin is not None:
        jiri_bin = args.jiri_bin.resolve()
    else:
        jiri_bin = fuchsia_dir / "prebuilt" / "tools" / "jiri" / "jiri"
    if not jiri_bin.is_file():
        print(
            f"ERROR: jiri binary not found at {jiri_bin}",
            file=sys.stderr,
        )
        return 1

    in_source_path = fuchsia_dir / norm_path
    if _has_in_source_prebuilt(in_source_path):
        in_source_allowed_roots = (
            (fuchsia_dir / ".cipd").resolve(),
            (fuchsia_dir / ".jiri_root" / "packages").resolve(),
            (fuchsia_dir / "prebuilt").resolve(),
        )
        # Copy rather than hardlink so Bazel's --experimental_writable_outputs
        # chmod does not mutate read-only checkout or CIPD store files in place.
        return _materialize_output(
            in_source_path,
            args.output_file,
            args.output_dir,
            in_source_allowed_roots,
            allow_hardlink=False,
        )

    output_target = (
        args.output_file if args.output_file is not None else args.output_dir
    )
    assert output_target is not None
    output_parent = Path(os.path.abspath(output_target)).parent
    output_parent.mkdir(parents=True, exist_ok=True)
    stage_parent = _select_stage_parent(output_parent)
    stage_dir = Path(
        tempfile.mkdtemp(prefix=".cipd_stage_", dir=str(stage_parent))
    )
    prev_sigterm = None
    try:
        if hasattr(signal, "SIGTERM"):
            try:

                def _handle_sigterm(_signum: int, _frame: object) -> None:
                    signal.signal(signal.SIGTERM, signal.SIG_IGN)
                    raise SystemExit(143)

                prev_sigterm = signal.signal(signal.SIGTERM, _handle_sigterm)
            except ValueError:
                # signal.signal() can only be registered from the main thread.
                pass

        cmd = [
            str(jiri_bin),
            "fetch-package",
            "-output-dir",
            str(stage_dir),
            norm_path,
        ]
        with _jiri_env(env, fuchsia_dir) as jiri_env:
            has_luci_auth = bool(
                jiri_env.get(luci.ENV_LUCI_AUTH_CREDENTIAL_HELPER)
                or jiri_env.get("LUCI_CONTEXT")
            )
            result = _run_jiri(
                cmd,
                cwd=fuchsia_dir,
                has_sigterm_handler=prev_sigterm is not None,
                env=jiri_env,
            )
        if result.returncode != 0:
            auth_hint = ""
            if not has_luci_auth:
                auth_hint = (
                    "\nHINT: No LUCI credentials were configured for jiri "
                    "(neither LUCI_AUTH_CREDENTIAL_HELPER nor LUCI_CONTEXT "
                    "was set). On a GCE/TBI machine, ensure "
                    f"{fuchsia_dir / _BUILD_AUTH_CONFIG_RELPATH} sets "
                    "'auth_type=machine' (for example via `fx rbe auth`) and "
                    "that GCE metadata credentials are available."
                )
            print(
                f"ERROR: Command {cmd} failed with exit code {result.returncode}:\n"
                f"stdout:\n{result.stdout}\n"
                f"stderr:\n{result.stderr}{auth_hint}",
                file=sys.stderr,
            )
            return result.returncode

        src_path = stage_dir / norm_path
        if not src_path.exists():
            print(
                f"ERROR: Expected prebuilt path does not exist after fetching: {src_path}",
                file=sys.stderr,
            )
            return 1

        allowed_roots = (
            (fuchsia_dir / ".cipd").resolve(),
            (fuchsia_dir / ".jiri_root" / "packages").resolve(),
            (fuchsia_dir / "prebuilt").resolve(),
            stage_dir.resolve(),
        )
        return _materialize_output(
            src_path,
            args.output_file,
            args.output_dir,
            allowed_roots,
            allow_hardlink=True,
        )
    finally:
        try:
            if prev_sigterm is not None:
                signal.signal(signal.SIGTERM, signal.SIG_IGN)
            _rmtree_readonly(stage_dir)
        finally:
            if prev_sigterm is not None:
                signal.signal(signal.SIGTERM, prev_sigterm)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
