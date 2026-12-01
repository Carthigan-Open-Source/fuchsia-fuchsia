#!/usr/bin/env fuchsia-vendored-python
# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit-tests for build/regenerator.py functions."""

import json
import os
import subprocess
import tempfile
import typing as T
import unittest
from collections.abc import Mapping, Sequence
from pathlib import Path

from build import regenerator


class ContentHashTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self._dir = Path(self._td.name)
        self.source_dir = self._dir / "source"
        self.source_dir.mkdir()

        self.build_dir = self.source_dir / "out" / "not-default"
        self.build_dir.mkdir(parents=True)

        self.output_dir = self._dir / "output"
        self.output_dir.mkdir()

        (self.source_dir / "foo.txt").write_text("FOO")
        (self.source_dir / "subdir").mkdir()
        (self.source_dir / "subdir" / "blob").write_bytes(b"012345678")
        (self.source_dir / "subdir" / "script.sh").write_text(
            "#!/bin/sh\necho 42\n"
        )

    def tearDown(self) -> None:
        self._td.cleanup()

    def _test(
        self,
        content_hashes: list[dict[str, T.Any]],
        expected_input_paths: list[Path],
        expected_hash_filenames: list[str],
    ) -> None:
        input_paths = regenerator.generate_bazel_content_hash_files(
            self.source_dir, self.build_dir, self.output_dir, content_hashes
        )

        self.assertListEqual(sorted(input_paths), expected_input_paths)

        hash_filenames = sorted(os.listdir(self.output_dir))
        self.assertListEqual(hash_filenames, expected_hash_filenames)

    def test_generate_bazel_content_hash_files(self) -> None:
        _TEST_CASES: list[dict[str, T.Any]] = [
            {
                "name": "empty",
                "content_hashes": [],
                "expected_inputs": [],
                "expected_hash_filenames": [],
            },
            {
                "name": "single_file",
                "content_hashes": [
                    {
                        "source_paths": ["//foo.txt"],
                        "repo_name": "foo_repo",
                    }
                ],
                "expected_inputs": [self.source_dir / "foo.txt"],
                "expected_hash_filenames": ["foo_repo.hash"],
            },
            {
                "name": "single_directory",
                "content_hashes": [
                    {
                        "source_paths": ["//subdir"],
                        "repo_name": "subdir_repo",
                    }
                ],
                "expected_inputs": [
                    self.source_dir / "subdir" / "blob",
                    self.source_dir / "subdir" / "script.sh",
                ],
                "expected_hash_filenames": ["subdir_repo.hash"],
            },
            {
                "name": "file_and_directory",
                "content_hashes": [
                    {
                        "source_paths": ["//foo.txt", "//subdir"],
                        "repo_name": "file_and_subdir_repo",
                    }
                ],
                "expected_inputs": [
                    self.source_dir / "foo.txt",
                    self.source_dir / "subdir" / "blob",
                    self.source_dir / "subdir" / "script.sh",
                ],
                "expected_hash_filenames": ["file_and_subdir_repo.hash"],
            },
            {
                "name": "exclude_suffixes",
                "content_hashes": [
                    {
                        "source_paths": ["//foo.txt", "//subdir"],
                        "repo_name": "exclude_suffixes",
                        "exclude_suffixes": [".sh"],
                    }
                ],
                "expected_inputs": [
                    self.source_dir / "foo.txt",
                    self.source_dir / "subdir" / "blob",
                ],
                "expected_hash_filenames": ["exclude_suffixes.hash"],
            },
            {
                "name": "multiple_entries",
                "content_hashes": [
                    {
                        "source_paths": ["//foo.txt"],
                        "repo_name": "foo",
                    },
                    {
                        "source_paths": ["//subdir"],
                        "repo_name": "subdir",
                    },
                ],
                "expected_inputs": [
                    self.source_dir / "foo.txt",
                    self.source_dir / "subdir" / "blob",
                    self.source_dir / "subdir" / "script.sh",
                ],
                "expected_hash_filenames": ["foo.hash", "subdir.hash"],
            },
        ]
        for test_case in _TEST_CASES:
            output_dir = self.output_dir / test_case["name"]
            output_dir.mkdir()

            input_paths = regenerator.generate_bazel_content_hash_files(
                self.source_dir,
                self.build_dir,
                output_dir,
                test_case["content_hashes"],
            )

            msg = f"For {test_case['name']} case."
            self.assertListEqual(
                sorted(input_paths), test_case["expected_inputs"], msg=msg
            )

            hash_filenames = sorted(os.listdir(output_dir))
            self.assertListEqual(
                hash_filenames, test_case["expected_hash_filenames"], msg=msg
            )

    def test_interpret_gn_path(self) -> None:
        _TEST_CASES: list[dict[str, T.Any]] = [
            {
                "name": "source path",
                "gn_path": "//src/foo",
                "expected": self.source_dir / "src" / "foo",
            },
            {
                "name": "absolute path",
                "gn_path": str(self.source_dir / "absolute"),
                "expected": (self.source_dir / "absolute").resolve(),
            },
            {
                "name": "relative dir",
                "gn_path": "gen/foo.stamp",
                "expected": self.build_dir / "gen" / "foo.stamp",
            },
        ]
        for test_case in _TEST_CASES:
            self.assertEqual(
                regenerator.interpret_gn_path(
                    test_case["gn_path"], self.source_dir, self.build_dir
                ),
                test_case["expected"],
                msg=test_case["name"],
            )

    def test_patch_build_ninja_d(self) -> None:
        build_ninja_d_path = self.build_dir / "build.ninja.d"
        build_ninja_d_path.write_text("build.ninja.stamp: ../../BUILD.gn\n")

        regenerator.patch_build_ninja_d(
            build_ninja_d_path,
            [
                "../../build/regenerator.py",
                "../../local/rust/lib/rustlib/rustc-src/rust/compiler/rustc/Windows Manifest.xml",
            ],
        )

        self.assertEqual(
            build_ninja_d_path.read_text(),
            "build.ninja.stamp: ../../BUILD.gn"
            " ../../build/regenerator.py"
            " ../../local/rust/lib/rustlib/rustc-src/rust/compiler/rustc/Windows\\ Manifest.xml",
        )


class BackupOutConfigTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self.fuchsia_dir = Path(self._td.name) / "fuchsia"
        self.fuchsia_dir.mkdir()
        self.out_dir = self.fuchsia_dir / "out"
        self.build_dir = self.out_dir / "core.x64-balanced"
        self.build_dir.mkdir(parents=True)

    def tearDown(self) -> None:
        self._td.cleanup()

    def _write_flag(self, content: str) -> None:
        flag_path = self.fuchsia_dir / ".fx/config/backup-out-config"
        flag_path.parent.mkdir(parents=True, exist_ok=True)
        flag_path.write_text(content)

    def test_is_backup_out_config_enabled(self) -> None:
        self.assertFalse(
            regenerator.is_backup_out_config_enabled(self.fuchsia_dir)
        )

        self._write_flag("# comment\nBACKUP_OUT_CONFIG=1\n")
        self.assertTrue(
            regenerator.is_backup_out_config_enabled(self.fuchsia_dir)
        )

        self._write_flag("export BACKUP_OUT_CONFIG=true # inline comment\n")
        self.assertTrue(
            regenerator.is_backup_out_config_enabled(self.fuchsia_dir)
        )

        self._write_flag("BACKUP_OUT_CONFIG=1\nBACKUP_OUT_CONFIG=0\n")
        self.assertFalse(
            regenerator.is_backup_out_config_enabled(self.fuchsia_dir)
        )

    def test_maybe_backup_out_config_disabled_by_default(self) -> None:
        (self.build_dir / "args.gn").write_text('target_cpu = "x64"\n')
        (self.build_dir / "fx.config").write_text("FUCHSIA_ARCH=x64\n")
        (self.out_dir / "default").symlink_to("core.x64-balanced")

        regenerator.maybe_backup_out_config(self.fuchsia_dir, self.build_dir)

        self.assertFalse((self.fuchsia_dir / ".fx/out-config-backups").exists())

    def test_maybe_backup_out_config_mirrors_files_and_default_symlink(
        self,
    ) -> None:
        self._write_flag("BACKUP_OUT_CONFIG=1\n")
        (self.build_dir / "args.gn").write_text('target_cpu = "x64"\n')
        (self.build_dir / "fx.config").write_text("FUCHSIA_ARCH=x64\n")
        out_default = self.out_dir / "default"
        out_default.symlink_to("core.x64-balanced")

        # Calling via the out/default symlink should still key by the resolved
        # build directory name ("core.x64-balanced").
        regenerator.maybe_backup_out_config(self.fuchsia_dir, out_default)

        backup_dir = (
            self.fuchsia_dir / ".fx/out-config-backups/core.x64-balanced"
        )
        backup_default = self.fuchsia_dir / ".fx/out-config-backups/default"
        self.assertEqual(
            (backup_dir / "args.gn").read_text(), 'target_cpu = "x64"\n'
        )
        self.assertFalse((backup_dir / "fx.config").exists())
        self.assertTrue(backup_default.is_symlink())
        self.assertEqual(os.readlink(backup_default), "core.x64-balanced")

        # Updating args.gn and adding a second build dir preserves both.
        (self.build_dir / "args.gn").write_text(
            'target_cpu = "x64"\nis_debug = true\n'
        )
        regenerator.maybe_backup_out_config(self.fuchsia_dir, self.build_dir)
        self.assertEqual(
            (backup_dir / "args.gn").read_text(),
            'target_cpu = "x64"\nis_debug = true\n',
        )

        second_dir = self.out_dir / "workbench_eng.arm64"
        second_dir.mkdir(parents=True)
        (second_dir / "args.gn").write_text('target_cpu = "arm64"\n')
        out_default.unlink()
        out_default.symlink_to("workbench_eng.arm64")
        regenerator.maybe_backup_out_config(self.fuchsia_dir, second_dir)

        self.assertTrue((backup_dir / "args.gn").is_file())
        self.assertEqual(
            (
                self.fuchsia_dir
                / ".fx/out-config-backups/workbench_eng.arm64/args.gn"
            ).read_text(),
            'target_cpu = "arm64"\n',
        )
        self.assertTrue(backup_default.is_symlink())
        self.assertEqual(os.readlink(backup_default), "workbench_eng.arm64")


class WriteBuildInfoConfigTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self.root = Path(self._td.name)
        self.fuchsia_dir = self.root / "fuchsia"
        self.fuchsia_dir.mkdir()
        self.build_dir = self.fuchsia_dir / "out" / "default"
        self.build_dir.mkdir(parents=True)
        self._git_env = os.environ | {
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_OPTIONAL_LOCKS": "0",
            "GIT_AUTHOR_NAME": "Test User",
            "GIT_AUTHOR_EMAIL": "test@example.com",
            "GIT_COMMITTER_NAME": "Test User",
            "GIT_COMMITTER_EMAIL": "test@example.com",
        }

    def tearDown(self) -> None:
        self._td.cleanup()

    def _git(
        self,
        repo_dir: Path,
        args: Sequence[str],
        extra_env: Mapping[str, str] | None = None,
    ) -> str:
        if extra_env is not None:
            env = {**self._git_env, **extra_env}
        else:
            env = self._git_env
        return subprocess.run(
            ("git", "-C", str(repo_dir), *args),
            text=True,
            capture_output=True,
            check=True,
            env=env,
        ).stdout.strip()

    def _init_repo(self, repo_dir: Path) -> None:
        repo_dir.mkdir(parents=True, exist_ok=True)
        self._git(repo_dir, ("init", "-b", "main"))

    def _commit(
        self, repo_dir: Path, filename: str, content: str, timestamp: int
    ) -> str:
        (repo_dir / filename).write_text(content)
        self._git(repo_dir, ("add", filename))
        date_str = f"{timestamp} +0000"
        self._git(
            repo_dir,
            ("commit", "-m", f"Commit {filename}"),
            extra_env={
                "GIT_AUTHOR_DATE": date_str,
                "GIT_COMMITTER_DATE": date_str,
            },
        )
        return self._git(repo_dir, ("rev-parse", "HEAD"))

    def test_integration_detached_head_and_jiri_head(self) -> None:
        self._init_repo(self.fuchsia_dir)
        # 2026-04-01T23:00:00Z
        prev_day_ts = 1775084400
        prev_day_hash = self._commit(
            self.fuchsia_dir, "a.txt", "1", prev_day_ts
        )
        # 2026-04-02T12:00:00Z
        today_ts = 1775131200
        jiri_hash = self._commit(self.fuchsia_dir, "b.txt", "2", today_ts)
        self._git(self.fuchsia_dir, ("update-ref", "JIRI_HEAD", jiri_hash))
        # Extra local commit on HEAD should not affect daily commit or watched inputs.
        self._commit(self.fuchsia_dir, "c.txt", "3", today_ts + 86400)

        integration_dir = self.fuchsia_dir / "integration"
        self._init_repo(integration_dir)
        integration_ts = 1775142000
        integration_hash = self._commit(
            integration_dir, "manifest", "v1", integration_ts
        )
        self._git(integration_dir, ("checkout", "--detach", integration_hash))

        watched = regenerator.write_build_info_config(
            self.fuchsia_dir, self.build_dir
        )

        build_info = json.loads(
            (self.build_dir / "build_info_config.json").read_text()
        )
        self.assertEqual(
            build_info,
            {
                "integration_commit_hash": integration_hash,
                "integration_commit_stamp": str(integration_ts),
                "integration_daily_commit_hash": prev_day_hash,
                "integration_daily_commit_stamp": str(prev_day_ts),
            },
        )
        self.assertEqual(
            watched,
            frozenset(
                {
                    (integration_dir / ".git" / "HEAD").resolve(),
                    (self.fuchsia_dir / ".git" / "JIRI_HEAD").resolve(),
                }
            ),
        )
        self.assertNotIn(
            (self.fuchsia_dir / ".git" / "HEAD").resolve(), watched
        )
        self.assertNotIn(
            (self.fuchsia_dir / ".git" / "refs" / "heads" / "main").resolve(),
            watched,
        )

    def test_integration_symbolic_head_and_packed_refs(self) -> None:
        self._init_repo(self.fuchsia_dir)
        fuchsia_hash = self._commit(self.fuchsia_dir, "a.txt", "1", 1775084400)
        self._git(self.fuchsia_dir, ("update-ref", "JIRI_HEAD", fuchsia_hash))

        integration_dir = self.fuchsia_dir / "integration"
        self._init_repo(integration_dir)
        self._commit(integration_dir, "manifest", "v1", 1775142000)

        watched = regenerator.write_build_info_config(
            self.fuchsia_dir, self.build_dir
        )
        self.assertEqual(
            watched,
            frozenset(
                {
                    (integration_dir / ".git" / "HEAD").resolve(),
                    (
                        integration_dir / ".git" / "refs" / "heads" / "main"
                    ).resolve(),
                    (self.fuchsia_dir / ".git" / "JIRI_HEAD").resolve(),
                }
            ),
        )

        # After packing refs, loose refs/heads/main disappears and packed-refs is watched.
        self._git(integration_dir, ("pack-refs", "--all"))
        watched_packed = regenerator.write_build_info_config(
            self.fuchsia_dir, self.build_dir
        )
        self.assertEqual(
            watched_packed,
            frozenset(
                {
                    (integration_dir / ".git" / "HEAD").resolve(),
                    (integration_dir / ".git" / "packed-refs").resolve(),
                    (self.fuchsia_dir / ".git" / "JIRI_HEAD").resolve(),
                }
            ),
        )

    def test_standalone_no_integration_fallback_and_origin_main_watch(
        self,
    ) -> None:
        self._init_repo(self.fuchsia_dir)
        prev_day_ts = 1775084400
        prev_day_hash = self._commit(
            self.fuchsia_dir, "a.txt", "1", prev_day_ts
        )
        head_ts = 1775131200
        head_hash = self._commit(self.fuchsia_dir, "b.txt", "2", head_ts)
        self._git(
            self.fuchsia_dir,
            ("update-ref", "refs/remotes/origin/main", head_hash),
        )
        # Extra local commit on HEAD should not affect build_info or watched inputs.
        self._commit(self.fuchsia_dir, "local.txt", "3", head_ts + 86400)

        # Stub integration directory without .git.
        stub_integration = self.fuchsia_dir / "integration"
        stub_integration.mkdir()
        (stub_integration / "MILESTONE").write_text("0\n")

        watched = regenerator.write_build_info_config(
            self.fuchsia_dir, self.build_dir
        )

        build_info = json.loads(
            (self.build_dir / "build_info_config.json").read_text()
        )
        self.assertEqual(
            build_info,
            {
                "integration_commit_hash": head_hash,
                "integration_commit_stamp": str(head_ts),
                "integration_daily_commit_hash": prev_day_hash,
                "integration_daily_commit_stamp": str(prev_day_ts),
            },
        )
        self.assertEqual(
            watched,
            frozenset(
                {
                    (
                        self.fuchsia_dir
                        / ".git"
                        / "refs"
                        / "remotes"
                        / "origin"
                        / "main"
                    ).resolve()
                }
            ),
        )
        self.assertNotIn(
            (self.fuchsia_dir / ".git" / "HEAD").resolve(), watched
        )

        # Packing refs falls back to watching packed-refs.
        self._git(self.fuchsia_dir, ("pack-refs", "--all"))
        watched_packed = regenerator.write_build_info_config(
            self.fuchsia_dir, self.build_dir
        )
        self.assertEqual(
            watched_packed,
            frozenset({(self.fuchsia_dir / ".git" / "packed-refs").resolve()}),
        )

    def test_fx_sync_no_integration_uses_jiri_head(self) -> None:
        self._init_repo(self.fuchsia_dir)
        prev_day_ts = 1775084400
        prev_day_hash = self._commit(
            self.fuchsia_dir, "a.txt", "1", prev_day_ts
        )
        jiri_ts = 1775131200
        jiri_hash = self._commit(self.fuchsia_dir, "b.txt", "2", jiri_ts)
        self._git(self.fuchsia_dir, ("update-ref", "JIRI_HEAD", jiri_hash))
        # Extra local commit on HEAD should not affect integration or daily commits.
        self._commit(self.fuchsia_dir, "local.txt", "3", jiri_ts + 86400)

        # Stub integration directory without .git (as created by `fx sync`).
        stub_integration = self.fuchsia_dir / "integration"
        stub_integration.mkdir()
        (stub_integration / "MILESTONE").write_text("0\n")

        watched = regenerator.write_build_info_config(
            self.fuchsia_dir, self.build_dir
        )

        build_info = json.loads(
            (self.build_dir / "build_info_config.json").read_text()
        )
        self.assertEqual(
            build_info,
            {
                "integration_commit_hash": jiri_hash,
                "integration_commit_stamp": str(jiri_ts),
                "integration_daily_commit_hash": prev_day_hash,
                "integration_daily_commit_stamp": str(prev_day_ts),
            },
        )
        self.assertEqual(
            watched,
            frozenset({(self.fuchsia_dir / ".git" / "JIRI_HEAD").resolve()}),
        )

    def test_shallow_clone_until_fallback(self) -> None:
        self._init_repo(self.fuchsia_dir)
        only_ts = 1775131200
        only_hash = self._commit(self.fuchsia_dir, "only.txt", "1", only_ts)
        # Even with packed-refs present, HEAD fallback must not watch packed-refs.
        self._git(self.fuchsia_dir, ("pack-refs", "--all"))

        watched = regenerator.write_build_info_config(
            self.fuchsia_dir, self.build_dir
        )

        build_info = json.loads(
            (self.build_dir / "build_info_config.json").read_text()
        )
        self.assertEqual(
            build_info,
            {
                "integration_commit_hash": only_hash,
                "integration_commit_stamp": str(only_ts),
                "integration_daily_commit_hash": only_hash,
                "integration_daily_commit_stamp": str(only_ts),
            },
        )
        self.assertEqual(watched, frozenset())

    def test_reftable_and_linked_worktree_watch(self) -> None:
        main_fuchsia = self.root / "reftable_fuchsia"
        main_fuchsia.mkdir()
        init_res = subprocess.run(
            (
                "git",
                "-C",
                str(main_fuchsia),
                "init",
                "--ref-format=reftable",
                "-b",
                "main",
            ),
            text=True,
            capture_output=True,
            check=False,
            env=self._git_env,
        )
        if init_res.returncode != 0:
            self.skipTest("git does not support --ref-format=reftable")

        prev_day_ts = 1775084400
        prev_day_hash = self._commit(main_fuchsia, "a.txt", "1", prev_day_ts)
        today_ts = 1775131200
        today_hash = self._commit(main_fuchsia, "b.txt", "2", today_ts)
        self._git(
            main_fuchsia,
            ("update-ref", "refs/remotes/origin/main", today_hash),
        )

        main_integration = self.root / "reftable_integration"
        main_integration.mkdir()
        self._git(
            main_integration, ("init", "--ref-format=reftable", "-b", "main")
        )
        integration_ts = 1775142000
        integration_hash = self._commit(
            main_integration, "manifest", "v1", integration_ts
        )

        wt_fuchsia = self.root / "reftable_wt_fuchsia"
        self._git(
            main_fuchsia,
            ("worktree", "add", "--detach", str(wt_fuchsia), today_hash),
        )
        wt_integration = wt_fuchsia / "integration"
        self._git(
            main_integration,
            (
                "worktree",
                "add",
                "--detach",
                str(wt_integration),
                integration_hash,
            ),
        )

        wt_build_dir = wt_fuchsia / "out" / "default"
        wt_build_dir.mkdir(parents=True)

        # Without JIRI_HEAD, shared refs/remotes/origin/main watches common-dir
        # reftable/tables.list (not the worktree's own reftable/tables.list).
        watched_origin = regenerator.write_build_info_config(
            wt_fuchsia, wt_build_dir
        )
        main_fuchsia_tables = (
            main_fuchsia / ".git" / "reftable" / "tables.list"
        ).resolve()
        wt_fuchsia_tables = (
            wt_fuchsia
            / self._git(
                wt_fuchsia, ("rev-parse", "--git-path", "reftable/tables.list")
            )
        ).resolve()
        main_integration_tables = (
            main_integration / ".git" / "reftable" / "tables.list"
        ).resolve()
        wt_integration_tables = (
            wt_integration
            / self._git(
                wt_integration,
                ("rev-parse", "--git-path", "reftable/tables.list"),
            )
        ).resolve()
        self.assertIn(main_fuchsia_tables, watched_origin)
        self.assertNotIn(wt_fuchsia_tables, watched_origin)
        self.assertIn(main_integration_tables, watched_origin)
        self.assertIn(wt_integration_tables, watched_origin)

        # With JIRI_HEAD set in the worktree, the per-worktree
        # reftable/tables.list is watched.
        self._git(wt_fuchsia, ("update-ref", "JIRI_HEAD", today_hash))
        watched_jiri = regenerator.write_build_info_config(
            wt_fuchsia, wt_build_dir
        )
        self.assertIn(wt_fuchsia_tables, watched_jiri)
        self.assertNotIn(main_fuchsia_tables, watched_jiri)
        build_info = json.loads(
            (wt_build_dir / "build_info_config.json").read_text()
        )
        self.assertEqual(
            build_info,
            {
                "integration_commit_hash": integration_hash,
                "integration_commit_stamp": str(integration_ts),
                "integration_daily_commit_hash": prev_day_hash,
                "integration_daily_commit_stamp": str(prev_day_ts),
            },
        )

    def test_worktree_gitdir_resolution(self) -> None:
        main_fuchsia = self.root / "main_fuchsia"
        self._init_repo(main_fuchsia)
        prev_day_ts = 1775084400
        prev_day_hash = self._commit(main_fuchsia, "a.txt", "1", prev_day_ts)
        today_ts = 1775131200
        today_hash = self._commit(main_fuchsia, "b.txt", "2", today_ts)

        wt_fuchsia = self.root / "wt_fuchsia"
        self._git(
            main_fuchsia,
            ("worktree", "add", "--detach", str(wt_fuchsia), today_hash),
        )
        self._git(wt_fuchsia, ("update-ref", "JIRI_HEAD", today_hash))

        main_integration = self.root / "main_integration"
        self._init_repo(main_integration)
        integration_ts = 1775142000
        integration_hash = self._commit(
            main_integration, "manifest", "v1", integration_ts
        )

        wt_integration = wt_fuchsia / "integration"
        self._git(
            main_integration,
            (
                "worktree",
                "add",
                "--detach",
                str(wt_integration),
                integration_hash,
            ),
        )
        self.assertTrue((wt_fuchsia / ".git").is_file())
        self.assertTrue((wt_integration / ".git").is_file())

        wt_build_dir = wt_fuchsia / "out" / "default"
        wt_build_dir.mkdir(parents=True)
        watched = regenerator.write_build_info_config(wt_fuchsia, wt_build_dir)

        build_info = json.loads(
            (wt_build_dir / "build_info_config.json").read_text()
        )
        self.assertEqual(
            build_info,
            {
                "integration_commit_hash": integration_hash,
                "integration_commit_stamp": str(integration_ts),
                "integration_daily_commit_hash": prev_day_hash,
                "integration_daily_commit_stamp": str(prev_day_ts),
            },
        )
        self.assertTrue(watched)
        for path in watched:
            self.assertTrue(path.is_file(), f"Expected existing file: {path}")
        wt_fuchsia_head = (
            wt_fuchsia
            / self._git(wt_fuchsia, ("rev-parse", "--git-path", "HEAD"))
        ).resolve()
        self.assertNotIn(wt_fuchsia_head, watched)

    def test_preserves_mtime_when_unchanged(self) -> None:
        self._init_repo(self.fuchsia_dir)
        self._commit(self.fuchsia_dir, "a.txt", "1", 1775084400)

        regenerator.write_build_info_config(self.fuchsia_dir, self.build_dir)
        build_info_path = self.build_dir / "build_info_config.json"
        os.utime(build_info_path, (1_000_000, 1_000_000))
        mtime_before = build_info_path.stat().st_mtime_ns

        regenerator.write_build_info_config(self.fuchsia_dir, self.build_dir)
        self.assertEqual(build_info_path.stat().st_mtime_ns, mtime_before)


if __name__ == "__main__":
    unittest.main()
