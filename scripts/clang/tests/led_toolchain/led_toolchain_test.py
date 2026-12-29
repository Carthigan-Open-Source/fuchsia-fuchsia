#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for led_toolchain."""

import contextlib
import io
import json
import os
import pathlib
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from collections.abc import Callable, Mapping, Sequence
from typing import IO, Any, Self
from unittest import mock

import led_toolchain

_SAMPLE_DIGEST_A = "a" * 64 + "/123"
_SAMPLE_DIGEST_B = "b" * 64 + "/456"
_PINNED_CLANG_SHA = "1" * 40
_PINNED_RUST_SHA = "2" * 40
_RESOLVED_LLVM_SHA = "3" * 40


def _make_fake_fuchsia_dir(root: pathlib.Path) -> pathlib.Path:
    root.mkdir(parents=True, exist_ok=True)
    (root / ".jiri_manifest").write_text("<manifest/>\n", encoding="utf-8")
    manifests_dir = root / "manifests"
    manifests_dir.mkdir(parents=True, exist_ok=True)
    (manifests_dir / "toolchain").write_text(
        "\n".join(
            (
                '<?xml version="1.0" encoding="UTF-8"?>',
                "<manifest>",
                "  <packages>",
                '    <package name="fuchsia/third_party/clang/${platform}"',
                f'             version="git_revision:{_PINNED_CLANG_SHA}"/>',
                '    <package name="fuchsia/third_party/rust/host/${platform}"',
                f'             version="git_revisions:{_PINNED_RUST_SHA},{_PINNED_CLANG_SHA}"/>',
                "  </packages>",
                "</manifest>",
                "",
            )
        ),
        encoding="utf-8",
    )
    return root


class _FakeProcess:
    """Minimal Popen stand-in at the subprocess boundary."""

    def __init__(
        self,
        cmd: Sequence[str],
        stdout_data: bytes | str,
        text: bool,
        stdin_file: IO[bytes] | int | None = None,
        on_terminate: Callable[[], None] | None = None,
        returncode: int = 0,
        on_wait: Callable[[_FakeProcess], None] | None = None,
    ):
        self.args = tuple(cmd)
        self.returncode = returncode
        self.terminated = False
        self.wait_count = 0
        self.stdout_closed_on_wait: bool | None = None
        self._on_terminate = on_terminate
        self._on_wait = on_wait
        self.stdin: IO[bytes] | None = None
        self.captured_stdin = b""
        if hasattr(stdin_file, "read"):
            assert not isinstance(stdin_file, int)
            assert stdin_file is not None
            self.captured_stdin = stdin_file.read()
        self.stdout: IO[Any] | None
        if text:
            text_val = (
                stdout_data
                if isinstance(stdout_data, str)
                else stdout_data.decode("utf-8")
            )
            self.stdout = io.StringIO(text_val)
        else:
            bytes_val = (
                stdout_data
                if isinstance(stdout_data, bytes)
                else stdout_data.encode("utf-8")
            )
            self.stdout = io.BytesIO(bytes_val)

    def terminate(self):
        self.terminated = True
        if self._on_terminate is not None:
            self._on_terminate()

    def wait(self) -> int:
        self.wait_count += 1
        self.stdout_closed_on_wait = (
            None if self.stdout is None else self.stdout.closed
        )
        if self._on_wait is not None:
            self._on_wait(self)
        return self.returncode

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *_: object):
        if self.stdout is not None:
            self.stdout.close()


def _configure_mock_subprocess(
    mock_subprocess: mock.MagicMock,
    popen_fn: Any,
):
    mock_subprocess.DEVNULL = subprocess.DEVNULL
    mock_subprocess.PIPE = subprocess.PIPE
    mock_subprocess.STDOUT = subprocess.STDOUT
    mock_subprocess.CalledProcessError = subprocess.CalledProcessError
    mock_subprocess.Popen.side_effect = popen_fn


class _FakeGitRepo:
    """Stateful hermetic stand-in for git subprocesses without a git binary."""

    def __init__(
        self,
        root: pathlib.Path,
        *,
        branch: str | None,
        remotes: Mapping[str, str] | None = None,
    ):
        self.root = root.resolve()
        self.head_branch = branch
        self.remotes: dict[str, str] = dict(remotes or {})

    def _in_repo(self, repo_dir: pathlib.Path) -> bool:
        resolved = repo_dir.resolve()
        return resolved == self.root or self.root in resolved.parents

    def run_git(
        self,
        git_args: Sequence[str],
        *,
        repo_dir: pathlib.Path | None,
    ) -> tuple[int, str]:
        target = repo_dir if repo_dir is not None else self.root
        if not self._in_repo(target):
            return 128, ""
        args = tuple(git_args)
        if args == ("rev-parse", "--show-toplevel"):
            return 0, f"{self.root}\n"
        if args[0:1] == ("symbolic-ref",) and args[-1] == "HEAD":
            flags = frozenset(args[1:-1])
            if flags <= {"-q", "--quiet", "--short"}:
                if self.head_branch is None:
                    return 1, ""
                if "--short" in flags:
                    return 0, f"{self.head_branch}\n"
                return 0, f"refs/heads/{self.head_branch}\n"
        if args == ("remote",):
            return 0, "".join(f"{name}\n" for name in self.remotes)
        if len(args) == 3 and args[:2] == ("remote", "get-url"):
            url = self.remotes.get(args[2])
            if url is None:
                return 2, ""
            return 0, f"{url}\n"
        raise AssertionError(f"Unexpected fake git command: {args!r}")

    def _dispatch_cmd(self, cmd: Sequence[str]) -> tuple[int, str]:
        idx = 1
        repo_dir: pathlib.Path | None = None
        if len(cmd) >= 3 and cmd[1] == "-C":
            repo_dir = pathlib.Path(cmd[2])
            idx = 3
        return self.run_git(cmd[idx:], repo_dir=repo_dir)

    @contextlib.contextmanager
    def patch_subprocess(self):
        real_popen = subprocess.Popen
        real_run = subprocess.run

        def fake_popen(cmd: Sequence[str], *args: Any, **kwargs: Any) -> Any:
            if cmd and cmd[0] == "git":
                rc, out = self._dispatch_cmd(cmd)
                return _FakeProcess(
                    cmd,
                    stdout_data=out,
                    text=bool(kwargs.get("text", False)),
                    stdin_file=kwargs.get("stdin"),
                    returncode=rc,
                )
            return real_popen(cmd, *args, **kwargs)

        def fake_run(cmd: Sequence[str], *args: Any, **kwargs: Any) -> Any:
            if cmd and cmd[0] == "git":
                rc, out = self._dispatch_cmd(cmd)
                if kwargs.get("check") and rc != 0:
                    raise subprocess.CalledProcessError(rc, cmd, output=out)
                stdout_val: str | bytes | None = None
                if kwargs.get("stdout") == subprocess.PIPE:
                    stdout_val = (
                        out if kwargs.get("text") else out.encode("utf-8")
                    )
                return subprocess.CompletedProcess(
                    args=cmd, returncode=rc, stdout=stdout_val
                )
            return real_run(cmd, *args, **kwargs)

        with mock.patch.object(
            led_toolchain, "subprocess", autospec=True, spec_set=True
        ) as mock_subprocess:
            _configure_mock_subprocess(mock_subprocess, fake_popen)
            mock_subprocess.run.side_effect = fake_run
            yield


def _make_fake_luci_popen(
    recorded_cmds: list[Sequence[str]] | None = None,
    spawned: list[_FakeProcess] | None = None,
    bb_status: str = "SUCCESS",
    builder_properties: Mapping[str, Any] | None = None,
    builder_id: Mapping[str, str] | None = None,
) -> Callable[..., _FakeProcess]:
    launch_counter = 0

    def fake_popen(
        cmd: Sequence[str],
        stdin: Any = None,
        stdout: Any = None,
        stderr: Any = None,
        text: bool = False,
    ) -> _FakeProcess:
        nonlocal launch_counter
        del stdout, stderr
        if recorded_cmds is not None:
            recorded_cmds.append(tuple(cmd))
        payload: bytes | str
        if cmd[0] == "git" and "ls-remote" in cmd:
            payload = f"{_RESOLVED_LLVM_SHA}\trefs/heads/my-llvm\n"
        elif tuple(cmd[:2]) == ("/opt/luci/led", "launch"):
            launch_counter += 1
            bbid = 8666825383568370880 + launch_counter
            payload = json.dumps({"buildbucket": {"build_id": bbid}}).encode(
                "utf-8"
            )
        elif tuple(cmd[:2]) == ("/opt/luci/led", "get-builder"):
            build_obj: dict[str, Any] = {}
            if builder_id is not None:
                build_obj["builder"] = dict(builder_id)
            if builder_properties is not None:
                build_obj["input"] = {"properties": dict(builder_properties)}
            payload = (
                json.dumps(
                    {"buildbucket": {"bbagent_args": {"build": build_obj}}}
                ).encode("utf-8")
                + b"\n"
            )
        elif cmd[0] == "bb":
            if bb_status != "SUCCESS":
                payload = json.dumps({"status": bb_status}).encode("utf-8")
            else:
                digest = (
                    _SAMPLE_DIGEST_A
                    if cmd[-1].endswith("1")
                    else _SAMPLE_DIGEST_B
                )
                payload = json.dumps(
                    {
                        "status": "SUCCESS",
                        "output": {"properties": {"isolated": digest}},
                    }
                ).encode("utf-8")
        else:
            payload = b"{}\n"
        proc = _FakeProcess(
            cmd, stdout_data=payload, text=text, stdin_file=stdin
        )
        if spawned is not None:
            spawned.append(proc)
        return proc

    return fake_popen


class BuildAndLaunchTest(unittest.TestCase):
    def test_pipeline_large_stdin_and_error_propagation(self):
        large_payload = {"blob": "x" * 200_000, "count": 42}
        encoded = json.dumps(large_payload).encode("utf-8")
        pipeline_output = led_toolchain._run_pipeline(
            (
                (
                    sys.executable,
                    "-c",
                    "import shutil,sys; shutil.copyfileobj(sys.stdin.buffer, sys.stdout.buffer)",
                ),
                (
                    sys.executable,
                    "-c",
                    "import json,sys; d=json.load(sys.stdin); json.dump({'len': len(d['blob']), 'count': d['count']}, sys.stdout)",
                ),
            ),
            capture_json=True,
            initial_stdin=encoded,
        )
        self.assertEqual(pipeline_output, {"len": 200_000, "count": 42})

        with self.assertRaises(subprocess.CalledProcessError) as ctx:
            led_toolchain._run_pipeline(
                (
                    (sys.executable, "-c", "import sys; sys.exit(7)"),
                    (
                        sys.executable,
                        "-c",
                        "import sys; sys.stdout.write(sys.stdin.read())",
                    ),
                ),
                capture_json=True,
            )
        self.assertEqual(ctx.exception.returncode, 7)

    def test_find_luci_led_skips_non_luci_binary(self):
        with tempfile.TemporaryDirectory() as tmp:
            dir_a = pathlib.Path(tmp) / "a"
            dir_b = pathlib.Path(tmp) / "b"
            dir_a.mkdir()
            dir_b.mkdir()
            fake_editor = dir_a / "led"
            fake_editor.write_text(
                "#!/bin/sh\necho 'line editor help'\n", encoding="utf-8"
            )
            fake_editor.chmod(fake_editor.stat().st_mode | stat.S_IXUSR)

            luci_led = dir_b / "led"
            luci_led.write_text(
                "#!/bin/sh\necho 'LUCI editor (led) multi-line help'\necho 'more lines'\n",
                encoding="utf-8",
            )
            luci_led.chmod(luci_led.stat().st_mode | stat.S_IXUSR)

            env = {"PATH": f"{dir_a}{os.pathsep}{dir_b}"}
            with mock.patch.dict(os.environ, env, clear=True):
                self.assertEqual(led_toolchain._find_luci_led(), str(luci_led))

    @mock.patch.dict(os.environ, {"LED_BIN": "/opt/luci/led"})
    @mock.patch.object(
        led_toolchain, "subprocess", autospec=True, spec_set=True
    )
    def test_build_clang_1stage_2stage_and_wait_status(
        self, mock_subprocess: mock.MagicMock
    ):
        spawned: list[_FakeProcess] = []
        _configure_mock_subprocess(
            mock_subprocess, _make_fake_luci_popen(spawned=spawned)
        )
        stdout_buf = io.StringIO()
        with (
            contextlib.redirect_stdout(stdout_buf),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            rc = led_toolchain.build_toolchain_main(
                ("clang", "--github", "octocat:my-branch")
            )
        self.assertEqual(rc, 0)
        self.assertEqual(
            json.loads(stdout_buf.getvalue()),
            {"buildbucket": {"build_id": 8666825383568370881}},
        )
        cmds = tuple(proc.args for proc in spawned)
        self.assertSequenceEqual(
            cmds[0],
            (
                "/opt/luci/led",
                "get-builder",
                "fuchsia/toolchain.ci:clang-linux-x64",
            ),
        )
        self.assertIn(
            'remote="https://github.com/octocat/llvm-project"', cmds[1]
        )
        self.assertIn('revision="refs/heads/my-branch"', cmds[1])
        self.assertNotIn("do_2stage=true", cmds[1])
        self.assertIn("upload_package=false", cmds[1])
        self.assertSequenceEqual(
            cmds[2], ("/opt/luci/led", "edit-system", "-p", "20")
        )
        self.assertSequenceEqual(cmds[3], ("/opt/luci/led", "launch"))

        spawned.clear()
        _configure_mock_subprocess(
            mock_subprocess, _make_fake_luci_popen(spawned=spawned)
        )
        wait_out = io.StringIO()
        with (
            contextlib.redirect_stdout(wait_out),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            rc = led_toolchain.build_toolchain_main(
                (
                    "clang",
                    "--github",
                    "octocat:my-branch",
                    "--2stage",
                    "--revert",
                    "deadbeef",
                    "--wait",
                )
            )
        self.assertEqual(rc, 0)
        self.assertEqual(wait_out.getvalue().strip(), _SAMPLE_DIGEST_A)
        stage2_edit = spawned[1]
        self.assertIn("do_2stage=true", stage2_edit.args)
        self.assertIn('reverts=["deadbeef"]', stage2_edit.args)
        injected_job = json.loads(stage2_edit.captured_stdin.decode("utf-8"))
        self.assertEqual(
            injected_job["buildbucket"]["bbagent_args"]["build"][
                "execution_timeout"
            ],
            "21600s",
        )

        # Verify exit code 125 (git bisect skip) when `bb collect` reports FAILURE.
        mock_subprocess.Popen.side_effect = _make_fake_luci_popen(
            bb_status="FAILURE"
        )
        with (
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            rc = led_toolchain.build_toolchain_main(
                ("clang", "--github", "octocat:my-branch", "--wait")
            )
        self.assertEqual(rc, 125)

    @mock.patch.dict(os.environ, {"LED_BIN": "/opt/luci/led"})
    @mock.patch.object(
        led_toolchain, "subprocess", autospec=True, spec_set=True
    )
    def test_build_rust_defaults_to_rust_llvm_and_integration_pin(
        self, mock_subprocess: mock.MagicMock
    ):
        recorded_cmds: list[Sequence[str]] = []
        _configure_mock_subprocess(
            mock_subprocess, _make_fake_luci_popen(recorded_cmds=recorded_cmds)
        )
        with (
            tempfile.TemporaryDirectory() as tmp,
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            fuchsia_dir = _make_fake_fuchsia_dir(pathlib.Path(tmp))
            rc = led_toolchain.build_toolchain_main(
                (
                    "rust",
                    "--fuchsia-dir",
                    str(fuchsia_dir),
                    "--llvm-github",
                    "octocat:my-llvm",
                )
            )
        self.assertEqual(rc, 0)
        self.assertIn(
            (
                "/opt/luci/led",
                "get-builder",
                "fuchsia/toolchain.ci:rust_llvm-linux-x64",
            ),
            recorded_cmds,
        )
        edit_cmd = next(
            c for c in recorded_cmds if c[:2] == ("/opt/luci/led", "edit")
        )
        self.assertIn(f'default_ref="{_PINNED_RUST_SHA}"', edit_cmd)
        self.assertIn(
            'llvm_repository="https://github.com/octocat/llvm-project"',
            edit_cmd,
        )
        self.assertIn(f'llvm_revision="{_RESOLVED_LLVM_SHA}"', edit_cmd)
        self.assertIn("next_stage_toolchain_builders=[]", edit_cmd)
        self.assertIn("use_prod_clang=false", edit_cmd)
        self.assertFalse(any("test_suites=" in arg for arg in edit_cmd))

        # Custom Rust fork without a branch defaults to refs/heads/main without
        # reading manifests/toolchain.
        recorded_cmds.clear()
        _configure_mock_subprocess(
            mock_subprocess, _make_fake_luci_popen(recorded_cmds=recorded_cmds)
        )
        with (
            tempfile.TemporaryDirectory() as tmp,
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            rc = led_toolchain.build_toolchain_main(
                (
                    "rust",
                    "--fuchsia-dir",
                    tmp,
                    "--github",
                    "octocat",
                    "--llvm-github",
                    "octocat:my-llvm",
                )
            )
        self.assertEqual(rc, 0)
        fork_edit = next(
            c for c in recorded_cmds if c[:2] == ("/opt/luci/led", "edit")
        )
        self.assertIn('remote="https://github.com/octocat/rust"', fork_edit)
        self.assertIn('default_ref="refs/heads/main"', fork_edit)

    @mock.patch.dict(os.environ, {"LED_BIN": "/opt/luci/led"})
    def test_build_from_subdirectory_and_reject_readonly_push(self):
        with tempfile.TemporaryDirectory() as tmp:
            llvm_dir = pathlib.Path(tmp) / "llvm-project"
            subdir = llvm_dir / "clang" / "lib"
            subdir.mkdir(parents=True)
            (llvm_dir / "llvm").mkdir()
            fake_repo = _FakeGitRepo(
                llvm_dir,
                branch="my-feature",
                remotes={"fork": "git@github.com:octocat/llvm-project.git"},
            )

            with fake_repo.patch_subprocess():
                for ro_args in (
                    (
                        "--remote",
                        "https://llvm.googlesource.com/llvm-project",
                    ),
                    ("--github", "LLVM:my-feature"),
                ):
                    stderr_ro = io.StringIO()
                    with contextlib.redirect_stderr(stderr_ro):
                        rc = led_toolchain.build_toolchain_main(
                            ("clang", "-C", str(subdir), *ro_args, "--push")
                        )
                    self.assertEqual(rc, 1)
                    self.assertIn("read-only upstream", stderr_ro.getvalue())

                fake_led = pathlib.Path(tmp) / "fake_led"
                args_log = pathlib.Path(tmp) / "led_args.jsonl"
                fake_led.write_text(
                    "\n".join(
                        (
                            f"#!{sys.executable}",
                            "import json, pathlib, sys",
                            f"log = pathlib.Path({str(args_log)!r})",
                            "with log.open('a', encoding='utf-8') as f:",
                            "    f.write(json.dumps(sys.argv[1:]) + '\\n')",
                            "if sys.argv[1:2] == ['get-builder']:",
                            "    sys.stdout.write('{}\\n')",
                            "else:",
                            "    sys.stdin.buffer.read()",
                        )
                    )
                    + "\n",
                    encoding="utf-8",
                )
                fake_led.chmod(fake_led.stat().st_mode | stat.S_IXUSR)

                stderr_dry = io.StringIO()
                with (
                    mock.patch.dict(os.environ, {"LED_BIN": str(fake_led)}),
                    contextlib.redirect_stderr(stderr_dry),
                ):
                    rc = led_toolchain.build_toolchain_main(
                        ("clang", "-C", str(subdir), "--push", "--dry-run")
                    )
                self.assertEqual(rc, 0)
                self.assertIn(
                    f"[dry-run] git -C {fake_repo.root} push fork HEAD:refs/heads/my-feature",
                    stderr_dry.getvalue(),
                )
                logged_stages = tuple(
                    tuple(json.loads(line))
                    for line in args_log.read_text(
                        encoding="utf-8"
                    ).splitlines()
                )
                edit_stage = next(s for s in logged_stages if s[0] == "edit")
                self.assertIn(
                    'remote="https://github.com/octocat/llvm-project"',
                    edit_stage,
                )
                self.assertIn('revision="refs/heads/my-feature"', edit_stage)

                stderr_gh_case = io.StringIO()
                with (
                    mock.patch.dict(os.environ, {"LED_BIN": str(fake_led)}),
                    contextlib.redirect_stderr(stderr_gh_case),
                ):
                    rc = led_toolchain.build_toolchain_main(
                        (
                            "clang",
                            "-C",
                            str(subdir),
                            "--github",
                            "Octocat/LLVM-Project:my-feature",
                            "--push",
                            "--dry-run",
                        )
                    )
                self.assertEqual(rc, 0)
                self.assertIn(
                    f"[dry-run] git -C {fake_repo.root} push fork HEAD:refs/heads/my-feature",
                    stderr_gh_case.getvalue(),
                )

    def test_parse_github_spec_rejects_malformed_inputs(self):
        for bad_spec in (
            "",
            ":branch",
            "octocat:",
            "octocat/",
            "/repo",
            "a/b/c",
        ):
            with self.assertRaises(ValueError, msg=bad_spec):
                led_toolchain._parse_github_spec(bad_spec, "llvm-project")
        self.assertEqual(
            led_toolchain._parse_github_spec(
                "ssh://git@github.com/octocat/llvm-project.git:feat",
                "llvm-project",
            ),
            ("https://github.com/octocat/llvm-project", "feat"),
        )

    @mock.patch.dict(os.environ, {"LED_BIN": "/opt/luci/led"})
    @mock.patch.object(
        led_toolchain, "subprocess", autospec=True, spec_set=True
    )
    def test_launch_fuchsia_positional_gcc_and_github_pushbutton(
        self, mock_subprocess: mock.MagicMock
    ):
        recorded_cmds: list[Sequence[str]] = []
        _configure_mock_subprocess(
            mock_subprocess, _make_fake_luci_popen(recorded_cmds=recorded_cmds)
        )
        cas_inst = "projects/chromium-swarm/instances/default_instance"

        rc = led_toolchain.launch_fuchsia_main(
            ("core.x64-lto", _SAMPLE_DIGEST_A, "--gcc", _SAMPLE_DIGEST_B)
        )
        self.assertEqual(rc, 0)
        expected_pos = {
            "clang_toolchain": {
                "cas_digest": _SAMPLE_DIGEST_A,
                "cas_instance": cas_inst,
            },
            "gcc_toolchain": {
                "cas_digest": _SAMPLE_DIGEST_B,
                "cas_instance": cas_inst,
            },
        }
        self.assertIn(
            ("/opt/luci/led", "get-builder", "fuchsia/try:core.x64-lto"),
            recorded_cmds,
        )
        self.assertIn(
            (
                "/opt/luci/led",
                "edit",
                "-p",
                f"$fuchsia/checkout={json.dumps(expected_pos)}",
            ),
            recorded_cmds,
        )

        recorded_cmds.clear()
        _configure_mock_subprocess(
            mock_subprocess, _make_fake_luci_popen(recorded_cmds=recorded_cmds)
        )
        with (
            tempfile.TemporaryDirectory() as tmp,
            contextlib.redirect_stderr(io.StringIO()),
        ):
            fuchsia_dir = _make_fake_fuchsia_dir(pathlib.Path(tmp))
            rc = led_toolchain.launch_fuchsia_main(
                (
                    "-C",
                    str(fuchsia_dir),
                    "--llvm-github",
                    "octocat:my-llvm",
                    "--with-rust",
                    "--cl",
                    "https://fuchsia-review.googlesource.com/c/fuchsia/+/123/1",
                    "core.x64-debug",
                )
            )
        self.assertEqual(rc, 0)
        expected_both = {
            "clang_toolchain": {
                "cas_digest": _SAMPLE_DIGEST_A,
                "cas_instance": cas_inst,
            },
            "rust_toolchain": {
                "cas_digest": _SAMPLE_DIGEST_B,
                "cas_instance": cas_inst,
            },
        }
        self.assertIn(
            (
                "/opt/luci/led",
                "edit-cr-cl",
                "https://fuchsia-review.googlesource.com/c/fuchsia/+/123/1",
            ),
            recorded_cmds,
        )
        self.assertIn(
            (
                "/opt/luci/led",
                "edit",
                "-p",
                f"$fuchsia/checkout={json.dumps(expected_both)}",
            ),
            recorded_cmds,
        )

    def test_extract_bbid_urls_json_and_reject_dry_run_sentinel(self):
        self.assertEqual(
            led_toolchain._extract_bbid(
                "https://ci.chromium.org/b/8666825383568370881"
            ),
            "8666825383568370881",
        )
        self.assertEqual(
            led_toolchain._extract_bbid(
                "https://cr-buildbucket.appspot.com/build/8666825383568370882"
            ),
            "8666825383568370882",
        )
        self.assertEqual(
            led_toolchain._extract_bbid(
                '{"buildbucket": {"build_id": 8666825383568370883}}'
            ),
            "8666825383568370883",
        )
        self.assertIsNone(
            led_toolchain._extract_bbid("https://example.com/not-a-build")
        )
        with self.assertRaises(ValueError):
            led_toolchain._resolve_cas_digest_spec(
                "clang", "<dry-run:clang>", dry_run=False
            )

    def test_resolve_pairs_parallel_cancels_sibling_on_failure(self):
        sibling_started = threading.Event()
        sibling_terminated = threading.Event()
        sibling_proc = _FakeProcess(
            ("bb", "collect"),
            b"{}",
            text=False,
            on_terminate=sibling_terminated.set,
        )

        def resolve_one(
            key: str, spec: str, cancel_scope: led_toolchain._CancelScope | None
        ) -> str:
            del spec
            assert cancel_scope is not None
            if key == "slow":
                cancel_scope.register(sibling_proc)
                sibling_started.set()
                if not sibling_terminated.wait(timeout=5.0):
                    raise AssertionError("sibling was not terminated")
                cancel_scope.unregister(sibling_proc)
                raise RuntimeError("cancelled")
            sibling_started.wait(timeout=5.0)
            raise ValueError("fast failure")

        with self.assertRaisesRegex(ValueError, "fast failure"):
            led_toolchain._resolve_pairs_parallel(
                (("slow", "1"), ("fast", "2")),
                dry_run=False,
                resolve_one=resolve_one,
            )
        self.assertTrue(sibling_proc.terminated)

    def test_unknown_remote_and_non_url_llvm_remote_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo_dir = pathlib.Path(tmp) / "repo"
            repo_dir.mkdir()
            fuchsia_dir = pathlib.Path(tmp) / "no-fuchsia"
            fuchsia_dir.mkdir()
            fake_repo = _FakeGitRepo(repo_dir, branch="main")
            with fake_repo.patch_subprocess():
                with self.assertRaisesRegex(ValueError, "Unknown git remote"):
                    led_toolchain._normalize_git_url("no-such-remote", repo_dir)

                stderr_buf = io.StringIO()
                with contextlib.redirect_stderr(stderr_buf):
                    rc = led_toolchain.build_toolchain_main(
                        (
                            "rust",
                            "-C",
                            str(repo_dir),
                            "--fuchsia-dir",
                            str(fuchsia_dir),
                            "--llvm-remote",
                            "origin",
                            "--dry-run",
                        )
                    )
                self.assertEqual(rc, 1)
                self.assertIn(
                    "--llvm-remote must be a git repository URL",
                    stderr_buf.getvalue(),
                )

                stderr_push = io.StringIO()
                with contextlib.redirect_stderr(stderr_push):
                    rc = led_toolchain.build_toolchain_main(
                        (
                            "clang",
                            "-C",
                            str(repo_dir),
                            "--github",
                            "octocat:my-branch",
                            "--push",
                        )
                    )
                self.assertEqual(rc, 1)
                self.assertIn(
                    "requires -C/--repo-dir to point to a local llvm-project",
                    stderr_push.getvalue(),
                )

    def test_build_args_rejects_short_p_for_push(self):
        with (
            contextlib.redirect_stderr(io.StringIO()),
            self.assertRaises(SystemExit),
        ):
            led_toolchain._parse_build_args(("clang", "-p"))
        parsed = led_toolchain._parse_build_args(("clang", "--push"))
        self.assertTrue(parsed.push)

    def test_default_fuchsia_dir_logs_fallback_notice(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_checkout = _make_fake_fuchsia_dir(pathlib.Path(tmp))
            stderr_in = io.StringIO()
            with (
                mock.patch.object(
                    led_toolchain,
                    "_git_try_first",
                    autospec=True,
                    spec_set=True,
                    return_value=str(fake_checkout),
                ),
                contextlib.redirect_stderr(stderr_in),
            ):
                resolved = led_toolchain._default_fuchsia_dir()
            self.assertEqual(resolved, fake_checkout)
            self.assertEqual(stderr_in.getvalue(), "")

        stderr_fallback = io.StringIO()
        with (
            mock.patch.object(
                led_toolchain,
                "_git_try_first",
                autospec=True,
                spec_set=True,
                return_value=None,
            ),
            contextlib.redirect_stderr(stderr_fallback),
        ):
            resolved = led_toolchain._default_fuchsia_dir()
        self.assertEqual(resolved, led_toolchain._DEFAULT_FUCHSIA_DIR)
        self.assertIn(
            str(led_toolchain._DEFAULT_FUCHSIA_DIR),
            stderr_fallback.getvalue(),
        )

    @mock.patch.dict(os.environ, {"LED_BIN": "/opt/luci/led"})
    @mock.patch.object(
        led_toolchain, "subprocess", autospec=True, spec_set=True
    )
    def test_report_launched_builds_on_interrupt_or_wait_failure(
        self, mock_subprocess: mock.MagicMock
    ):
        _configure_mock_subprocess(mock_subprocess, _make_fake_luci_popen())
        stderr_build = io.StringIO()
        with (
            mock.patch.object(
                led_toolchain,
                "_wait_for_cas_digest",
                autospec=True,
                spec_set=True,
                side_effect=KeyboardInterrupt,
            ),
            contextlib.redirect_stderr(stderr_build),
            self.assertRaises(KeyboardInterrupt),
        ):
            led_toolchain.build_toolchain_main(
                ("clang", "--github", "octocat:my-branch", "--wait")
            )
        self.assertIn(
            "https://ci.chromium.org/b/8666825383568370881",
            stderr_build.getvalue(),
        )
        self.assertIn(
            "bb cancel 8666825383568370881",
            stderr_build.getvalue(),
        )

        _configure_mock_subprocess(
            mock_subprocess, _make_fake_luci_popen(bb_status="FAILURE")
        )
        stderr_launch = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as tmp,
            contextlib.redirect_stderr(stderr_launch),
        ):
            fuchsia_dir = _make_fake_fuchsia_dir(pathlib.Path(tmp))
            rc = led_toolchain.launch_fuchsia_main(
                (
                    "-C",
                    str(fuchsia_dir),
                    "--llvm-github",
                    "octocat:my-llvm",
                    "--with-rust",
                    "core.x64-debug",
                )
            )
        self.assertEqual(rc, 1)
        self.assertIn(
            "https://ci.chromium.org/b/8666825383568370881",
            stderr_launch.getvalue(),
        )
        self.assertIn(
            "https://ci.chromium.org/b/8666825383568370882",
            stderr_launch.getvalue(),
        )
        self.assertIn(
            "bb cancel 8666825383568370881 8666825383568370882",
            stderr_launch.getvalue(),
        )

    @mock.patch.object(
        led_toolchain, "subprocess", autospec=True, spec_set=True
    )
    def test_run_pipeline_closes_stdout_before_wait_when_register_fails(
        self, mock_subprocess: mock.MagicMock
    ):
        cancel_scope = led_toolchain._CancelScope()
        spawned: list[_FakeProcess] = []

        def fake_popen(
            cmd: Sequence[str],
            stdin: Any = None,
            stdout: Any = None,
            stderr: Any = None,
            text: bool = False,
        ) -> _FakeProcess:
            del stdout, stderr
            proc = _FakeProcess(
                cmd, stdout_data=b"{}\n", text=text, stdin_file=stdin
            )
            spawned.append(proc)
            # Simulate concurrent cancellation racing after Popen and before register().
            cancel_scope.cancel()
            return proc

        _configure_mock_subprocess(mock_subprocess, fake_popen)
        with self.assertRaisesRegex(RuntimeError, "Pipeline cancelled"):
            led_toolchain._run_pipeline(
                (("stage1",), ("stage2",)),
                capture_json=True,
                cancel_scope=cancel_scope,
            )
        self.assertEqual(len(spawned), 1)
        self.assertTrue(spawned[0].terminated)
        assert spawned[0].stdout is not None
        self.assertTrue(spawned[0].stdout.closed)
        self.assertTrue(spawned[0].stdout_closed_on_wait)

    @mock.patch.dict(os.environ, {"LED_BIN": "/opt/luci/led"})
    @mock.patch.object(
        led_toolchain, "subprocess", autospec=True, spec_set=True
    )
    def test_missing_rust_manifest_pin_fails_fast(
        self, mock_subprocess: mock.MagicMock
    ):
        recorded_cmds: list[Sequence[str]] = []
        _configure_mock_subprocess(
            mock_subprocess, _make_fake_luci_popen(recorded_cmds=recorded_cmds)
        )
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp)
            (fuchsia_dir / ".jiri_manifest").write_text(
                "<manifest/>\n", encoding="utf-8"
            )
            manifests_dir = fuchsia_dir / "manifests"
            manifests_dir.mkdir()
            (manifests_dir / "toolchain").write_text(
                '<?xml version="1.0" encoding="UTF-8"?><manifest><packages/></manifest>\n',
                encoding="utf-8",
            )

            stderr_build = io.StringIO()
            with contextlib.redirect_stderr(stderr_build):
                rc = led_toolchain.build_toolchain_main(
                    (
                        "rust",
                        "--fuchsia-dir",
                        str(fuchsia_dir),
                        "--llvm-github",
                        "octocat:my-llvm",
                    )
                )
            self.assertEqual(rc, 1)
            self.assertIn(
                "Could not read pinned 'rust' revision",
                stderr_build.getvalue(),
            )

            stderr_launch = io.StringIO()
            with contextlib.redirect_stderr(stderr_launch):
                rc = led_toolchain.launch_fuchsia_main(
                    (
                        "-C",
                        str(fuchsia_dir),
                        "--llvm-github",
                        "octocat:my-llvm",
                        "--with-rust",
                        "core.x64-debug",
                    )
                )
            self.assertEqual(rc, 1)
            self.assertIn(
                "Could not read pinned 'rust' revision",
                stderr_launch.getvalue(),
            )
            self.assertFalse(
                any(cmd[0] == "/opt/luci/led" for cmd in recorded_cmds)
            )

    @mock.patch.dict(os.environ, {"LED_BIN": "/opt/luci/led"})
    @mock.patch.object(
        led_toolchain, "subprocess", autospec=True, spec_set=True
    )
    def test_launch_fuchsia_preserves_existing_checkout_properties(
        self, mock_subprocess: mock.MagicMock
    ):
        existing_props = {
            "$fuchsia/checkout": {
                "rust_toolchain": {"cipd_version": "latest"},
                "incremental": True,
            }
        }
        cas_inst = "projects/chromium-swarm/instances/default_instance"
        for extra_flags, expect_launch in (((), True), (("--dry-run",), False)):
            recorded_cmds: list[Sequence[str]] = []
            _configure_mock_subprocess(
                mock_subprocess,
                _make_fake_luci_popen(
                    recorded_cmds=recorded_cmds,
                    builder_properties=existing_props,
                ),
            )
            rc = led_toolchain.launch_fuchsia_main(
                (
                    "--clang",
                    _SAMPLE_DIGEST_A,
                    *extra_flags,
                    "rust_toolchain.x64-debug",
                )
            )
            self.assertEqual(rc, 0)
            self.assertEqual(
                recorded_cmds.count(
                    (
                        "/opt/luci/led",
                        "get-builder",
                        "fuchsia/try:rust_toolchain.x64-debug",
                    )
                ),
                1,
            )
            expected_checkout = {
                "rust_toolchain": {"cipd_version": "latest"},
                "incremental": True,
                "clang_toolchain": {
                    "cas_digest": _SAMPLE_DIGEST_A,
                    "cas_instance": cas_inst,
                },
            }
            self.assertIn(
                (
                    "/opt/luci/led",
                    "edit",
                    "-p",
                    f"$fuchsia/checkout={json.dumps(expected_checkout)}",
                ),
                recorded_cmds,
            )
            has_launch = ("/opt/luci/led", "launch") in recorded_cmds
            self.assertEqual(has_launch, expect_launch)

    @mock.patch.dict(os.environ, {"LED_BIN": "/opt/luci/led"})
    @mock.patch.object(
        led_toolchain, "subprocess", autospec=True, spec_set=True
    )
    def test_launch_fuchsia_preserves_bootstrapped_checkout_properties(
        self, mock_subprocess: mock.MagicMock
    ):
        cas_inst = "projects/chromium-swarm/instances/default_instance"
        builder_id = {
            "project": "fuchsia",
            "bucket": "try.shadow",
            "builder": "rust_toolchain.core.x64-debug",
        }
        bootstrapped_props = {
            "$recipe_engine/led": {"shadowed_bucket": "try"},
            "led_builder_is_bootstrapped": True,
        }
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = _make_fake_fuchsia_dir(pathlib.Path(tmp))
            props_file = (
                fuchsia_dir
                / "integration"
                / "infra"
                / "config"
                / "generated"
                / "fuchsia"
                / "properties"
                / "try"
                / "rust_toolchain.core.x64-debug.json"
            )
            props_file.parent.mkdir(parents=True)
            props_file.write_text(
                json.dumps(
                    {
                        "$fuchsia/checkout": {
                            "rust_toolchain": {"cipd_version": "latest"},
                            "incremental": False,
                        }
                    }
                )
                + "\n",
                encoding="utf-8",
            )

            # Bootstrapped properties merge under inline $fuchsia/checkout and CLI flags.
            recorded_cmds: list[Sequence[str]] = []
            _configure_mock_subprocess(
                mock_subprocess,
                _make_fake_luci_popen(
                    recorded_cmds=recorded_cmds,
                    builder_properties=bootstrapped_props
                    | {"$fuchsia/checkout": {"incremental": True}},
                    builder_id=builder_id,
                ),
            )
            stderr_ok = io.StringIO()
            with contextlib.redirect_stderr(stderr_ok):
                rc = led_toolchain.launch_fuchsia_main(
                    (
                        "-C",
                        str(fuchsia_dir),
                        "--clang",
                        _SAMPLE_DIGEST_A,
                        "rust_toolchain.core.x64-debug",
                    )
                )
            self.assertEqual(rc, 0)
            self.assertEqual(stderr_ok.getvalue(), "")
            expected_checkout = {
                "rust_toolchain": {"cipd_version": "latest"},
                "incremental": True,
                "clang_toolchain": {
                    "cas_digest": _SAMPLE_DIGEST_A,
                    "cas_instance": cas_inst,
                },
            }
            self.assertIn(
                (
                    "/opt/luci/led",
                    "edit",
                    "-p",
                    f"$fuchsia/checkout={json.dumps(expected_checkout)}",
                ),
                recorded_cmds,
            )

            # Missing versioned properties file warns and still launches cleanly.
            props_file.unlink()
            recorded_cmds.clear()
            _configure_mock_subprocess(
                mock_subprocess,
                _make_fake_luci_popen(
                    recorded_cmds=recorded_cmds,
                    builder_properties=bootstrapped_props,
                    builder_id=builder_id,
                ),
            )
            stderr_missing = io.StringIO()
            with contextlib.redirect_stderr(stderr_missing):
                rc = led_toolchain.launch_fuchsia_main(
                    (
                        "-C",
                        str(fuchsia_dir),
                        "--clang",
                        _SAMPLE_DIGEST_A,
                        "rust_toolchain.core.x64-debug",
                    )
                )
            self.assertEqual(rc, 0)
            self.assertIn(
                "bootstrapped builder properties file not found",
                stderr_missing.getvalue(),
            )
            self.assertIn(
                (
                    "/opt/luci/led",
                    "edit",
                    "-p",
                    f"$fuchsia/checkout={json.dumps({'clang_toolchain': {'cas_digest': _SAMPLE_DIGEST_A, 'cas_instance': cas_inst}})}",
                ),
                recorded_cmds,
            )

            # Unsafe builder path components are rejected safely with a warning.
            recorded_cmds.clear()
            _configure_mock_subprocess(
                mock_subprocess,
                _make_fake_luci_popen(
                    recorded_cmds=recorded_cmds,
                    builder_properties=bootstrapped_props,
                    builder_id={
                        "project": "fuchsia",
                        "bucket": "../escape",
                        "builder": "bad",
                    },
                ),
            )
            stderr_unsafe = io.StringIO()
            with contextlib.redirect_stderr(stderr_unsafe):
                rc = led_toolchain.launch_fuchsia_main(
                    (
                        "-C",
                        str(fuchsia_dir),
                        "--clang",
                        _SAMPLE_DIGEST_A,
                        "rust_toolchain.core.x64-debug",
                    )
                )
            self.assertEqual(rc, 0)
            self.assertIn(
                "could not resolve bootstrapped builder path",
                stderr_unsafe.getvalue(),
            )

            # Symlink escaping generated_root is rejected safely with a warning.
            outside_file = pathlib.Path(tmp) / "outside.json"
            outside_file.write_text(
                json.dumps({"$fuchsia/checkout": {"leaked": True}}) + "\n",
                encoding="utf-8",
            )
            props_file.symlink_to(outside_file)
            recorded_cmds.clear()
            _configure_mock_subprocess(
                mock_subprocess,
                _make_fake_luci_popen(
                    recorded_cmds=recorded_cmds,
                    builder_properties=bootstrapped_props,
                    builder_id=builder_id,
                ),
            )
            stderr_symlink = io.StringIO()
            with contextlib.redirect_stderr(stderr_symlink):
                rc = led_toolchain.launch_fuchsia_main(
                    (
                        "-C",
                        str(fuchsia_dir),
                        "--clang",
                        _SAMPLE_DIGEST_A,
                        "rust_toolchain.core.x64-debug",
                    )
                )
            self.assertEqual(rc, 0)
            self.assertIn("escapes", stderr_symlink.getvalue())
            self.assertIn(
                (
                    "/opt/luci/led",
                    "edit",
                    "-p",
                    f"$fuchsia/checkout={json.dumps({'clang_toolchain': {'cas_digest': _SAMPLE_DIGEST_A, 'cas_instance': cas_inst}})}",
                ),
                recorded_cmds,
            )

    @mock.patch.object(
        led_toolchain, "subprocess", autospec=True, spec_set=True
    )
    def test_run_pipeline_terminates_children_on_interrupt_during_wait(
        self, mock_subprocess: mock.MagicMock
    ):
        spawned: list[_FakeProcess] = []

        def interrupt_first_wait(proc: _FakeProcess):
            if not proc.terminated:
                raise KeyboardInterrupt

        def fake_popen(
            cmd: Sequence[str],
            stdin: Any = None,
            stdout: Any = None,
            stderr: Any = None,
            text: bool = False,
        ) -> _FakeProcess:
            del stdout, stderr
            proc = _FakeProcess(
                cmd,
                stdout_data=b"",
                text=text,
                stdin_file=stdin,
                on_wait=interrupt_first_wait if not spawned else None,
            )
            spawned.append(proc)
            return proc

        _configure_mock_subprocess(mock_subprocess, fake_popen)
        with self.assertRaises(KeyboardInterrupt):
            led_toolchain._run_pipeline(
                (("stage1",), ("stage2",)),
                capture_json=False,
            )
        self.assertEqual(len(spawned), 2)
        self.assertTrue(spawned[0].terminated)
        self.assertTrue(spawned[1].terminated)
        self.assertEqual(spawned[0].wait_count, 2)
        self.assertEqual(spawned[1].wait_count, 1)
        assert spawned[0].stdout is not None
        self.assertTrue(spawned[0].stdout.closed)


if __name__ == "__main__":
    unittest.main()
