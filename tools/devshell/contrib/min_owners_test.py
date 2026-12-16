#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import email.message
import inspect
import io
import json
import os
import random
import shutil
import subprocess
import sys
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request
from typing import Any
from unittest import mock

import min_owners


class PluralTest(unittest.TestCase):
    def test_plural(self) -> None:
        self.assertEqual(min_owners.plural(0, "file"), "0 files")
        self.assertEqual(min_owners.plural(1, "file"), "1 file")
        self.assertEqual(min_owners.plural(2, "file"), "2 files")


class ParseNameStatusTest(unittest.TestCase):
    def test_keeps_both_rename_paths(self) -> None:
        out = "M\0src/a.cc\0R100\0src/old.cc\0src/new.cc\0D\0src/tab\tname.cc\0"
        self.assertEqual(
            min_owners.parse_name_status(out),
            ["src/a.cc", "src/new.cc", "src/old.cc", "src/tab\tname.cc"],
        )

    def test_empty(self) -> None:
        self.assertEqual(min_owners.parse_name_status(""), [])


class DiffArgsTest(unittest.TestCase):
    def test_single_commit_uses_first_parent(self) -> None:
        self.assertEqual(min_owners.diff_args("abc123"), ["abc123^1", "abc123"])

    def test_ranges_use_merge_base(self) -> None:
        cases = {
            "main..HEAD": ["main...HEAD"],
            "main...HEAD": ["main...HEAD"],
            "main..": ["main...HEAD"],
        }
        for rev, want in cases.items():
            with self.subTest(rev=rev):
                self.assertEqual(min_owners.diff_args(rev), want)


class FetchOwnersTest(unittest.TestCase):
    def test_owners(self) -> None:
        requested = []

        def get(path: str) -> Any:
            requested.append(path)
            return {
                "code_owners": [
                    {
                        "account": {
                            "_account_id": 1,
                            "email": "alice@example.com",
                        },
                        "scorings": {"DISTANCE": 1},
                    },
                    {"account": {"email": "bob@example.com"}},
                    {"account": {"_account_id": 123}},
                ]
            }

        account_ids: dict[str, int] = {}
        self.assertEqual(
            min_owners.fetch_owners(
                get, "vendor/google", "main", "a/b c.cc", account_ids
            ),
            {"alice@example.com": 1, "bob@example.com": 0},
        )
        self.assertEqual(account_ids, {"alice@example.com": 1})
        self.assertEqual(
            requested,
            [
                "/projects/vendor%2Fgoogle/branches/main/code_owners/"
                "a%2Fb%20c.cc?o=DETAILS&limit=1000"
            ],
        )

    def test_owned_by_all_users(self) -> None:
        self.assertIsNone(
            min_owners.fetch_owners(
                lambda _: {"owned_by_all_users": True}, "p", "main", "f"
            )
        )


class ParseRemoteUrlTest(unittest.TestCase):
    def test_urls(self) -> None:
        cases = {
            "sso://fuchsia/fuchsia": (
                "https://fuchsia-review.googlesource.com",
                "fuchsia",
            ),
            "https://fuchsia.googlesource.com/fuchsia": (
                "https://fuchsia-review.googlesource.com",
                "fuchsia",
            ),
            "https://fuchsia.googlesource.com/a/infra/recipes.git": (
                "https://fuchsia-review.googlesource.com",
                "infra/recipes",
            ),
            "sso://turquoise-internal/vendor/google": (
                "https://turquoise-internal-review.googlesource.com",
                "vendor/google",
            ),
            "https://turquoise-internal.git.corp.google.com/vendor/google/": (
                "https://turquoise-internal-review.googlesource.com",
                "vendor/google",
            ),
        }
        for url, want in cases.items():
            with self.subTest(url=url):
                self.assertEqual(min_owners.parse_remote_url(url), want)

    def test_unknown_url(self) -> None:
        with self.assertRaises(ValueError):
            min_owners.parse_remote_url("git@github.com:foo/bar.git")


class ParseChangeRefTest(unittest.TestCase):
    def test_valid_refs(self) -> None:
        fx = "https://fuchsia-review.googlesource.com"
        tq = "https://turquoise-internal-review.googlesource.com"
        cases = {
            "fxr/1234": min_owners.GerritChange(fx, "1234", None),
            "fxr/1234/10": min_owners.GerritChange(fx, "1234", 10),
            "https://fxr/1234/1..10": min_owners.GerritChange(fx, "1234", 10),
            "fxrev.dev/1234": min_owners.GerritChange(fx, "1234", None),
            "https://fxrev.dev/1234/5": min_owners.GerritChange(fx, "1234", 5),
            "tqr/1234": min_owners.GerritChange(tq, "1234", None),
            "http://tqr/1234/3/": min_owners.GerritChange(tq, "1234", 3),
            "https://fuchsia-review.git.corp.google.com/c/fuchsia/+/2006606/10": (
                min_owners.GerritChange(fx, "2006606", 10)
            ),
            "https://fuchsia-review.googlesource.com/c/fuchsia/+/2006606": (
                min_owners.GerritChange(fx, "2006606", None)
            ),
            "https://fuchsia-review.git.corp.google.com/c/fuchsia/+/2006606/1..10/src/a.cc?usp=s#m": (
                min_owners.GerritChange(fx, "2006606", 10)
            ),
            "https://turquoise-internal-review.git.corp.google.com/c/vendor/google/+/99/2": (
                min_owners.GerritChange(tq, "99", 2)
            ),
            "https://fuchsia-review.googlesource.com/2006606": (
                min_owners.GerritChange(fx, "2006606", None)
            ),
            "https://fuchsia-review.googlesource.com/c/2006606": (
                min_owners.GerritChange(fx, "2006606", None)
            ),
            "https://fuchsia-review.googlesource.com/c/fuchsia/+/2006606/123foo.cc": (
                min_owners.GerritChange(fx, "2006606", None)
            ),
        }
        for ref, want in cases.items():
            with self.subTest(ref=ref):
                self.assertEqual(min_owners.parse_change_ref(ref), want)

    def test_non_gerrit_refs_return_none(self) -> None:
        for ref in (
            "HEAD",
            "abc123",
            "main..HEAD",
            "fxr/notanumber",
            "https://example.com/1234",
        ):
            with self.subTest(ref=ref):
                self.assertIsNone(min_owners.parse_change_ref(ref))


class GerritFilesTest(unittest.TestCase):
    def test_skips_magic_paths_and_keeps_rename_old_path(self) -> None:
        files_map = {
            "/COMMIT_MSG": {"lines_inserted": 1},
            "/MERGE_LIST": {"lines_inserted": 1},
            "src/a.cc": {"status": "M"},
            "src/new.cc": {"status": "R", "old_path": "src/old.cc"},
            "src/copy.cc": {"status": "C", "old_path": "src/orig.cc"},
        }
        self.assertEqual(
            min_owners.gerrit_files(files_map),
            ["src/a.cc", "src/copy.cc", "src/new.cc", "src/old.cc"],
        )


class FetchChangeTest(unittest.TestCase):
    def test_without_patchset_uses_current_files(self) -> None:
        requested: list[str] = []

        def get(path: str) -> Any:
            requested.append(path)
            return {
                "project": "fuchsia",
                "branch": "main",
                "owner": {"email": "alice@example.com"},
                "current_revision": "rev1",
                "revisions": {
                    "rev1": {
                        "_number": 3,
                        "uploader": {"email": "alice@example.com"},
                        "files": {
                            "/COMMIT_MSG": {"lines_inserted": 1},
                            "a.cc": {"status": "M"},
                        },
                    }
                },
            }

        change = min_owners.GerritChange("https://host", "123", None)
        self.assertEqual(
            min_owners.fetch_change(get, change),
            min_owners.ChangeInfo(
                project="fuchsia",
                branch="main",
                author="alice@example.com",
                files=["a.cc"],
                is_current=True,
            ),
        )
        self.assertEqual(len(requested), 1)

    def test_with_current_patchset_reuses_current_files(self) -> None:
        requested: list[str] = []

        def get(path: str) -> Any:
            requested.append(path)
            return {
                "project": "fuchsia",
                "branch": "main",
                "owner": {"email": "alice@example.com"},
                "current_revision": "rev2",
                "revisions": {
                    "rev1": {"_number": 1},
                    "rev2": {
                        "_number": 2,
                        "uploader": {"email": "alice@example.com"},
                        "files": {
                            "/COMMIT_MSG": {"lines_inserted": 1},
                            "b.cc": {"status": "M"},
                        },
                    },
                },
            }

        change = min_owners.GerritChange("https://host", "123", 2)
        self.assertEqual(
            min_owners.fetch_change(get, change),
            min_owners.ChangeInfo(
                project="fuchsia",
                branch="main",
                author="alice@example.com",
                files=["b.cc"],
                is_current=True,
            ),
        )
        self.assertEqual(len(requested), 1)

    def test_with_older_patchset_checks_that_patchsets_uploader(self) -> None:
        def get(path: str) -> Any:
            if path.endswith("/files"):
                return {
                    "/COMMIT_MSG": {"lines_inserted": 1},
                    "old.cc": {"status": "M"},
                }
            return {
                "project": "vendor/google",
                "branch": "releases/f1",
                "owner": {"email": "alice@example.com"},
                "current_revision": "rev2",
                "revisions": {
                    "rev1": {
                        "_number": 2,
                        "uploader": {"email": "alice@example.com"},
                    },
                    "rev2": {
                        "_number": 5,
                        "uploader": {"email": "bob@example.com"},
                    },
                },
            }

        change = min_owners.GerritChange("https://host", "456", 2)
        self.assertEqual(
            min_owners.fetch_change(get, change),
            min_owners.ChangeInfo(
                project="vendor/google",
                branch="releases/f1",
                author="alice@example.com",
                files=["old.cc"],
                is_current=False,
            ),
        )

    def test_different_uploader_has_no_implicit_author(self) -> None:
        def get(path: str) -> Any:
            return {
                "project": "fuchsia",
                "branch": "main",
                "owner": {"email": "alice@example.com"},
                "current_revision": "rev1",
                "revisions": {
                    "rev1": {
                        "_number": 1,
                        "uploader": {"email": "bob@example.com"},
                        "files": {"a.cc": {"status": "M"}},
                    }
                },
            }

        change = min_owners.GerritChange("https://host", "123", None)
        self.assertEqual(min_owners.fetch_change(get, change).author, "")

    def test_missing_patchset_raises(self) -> None:
        def get(path: str) -> Any:
            return {
                "project": "fuchsia",
                "branch": "main",
                "current_revision": "rev1",
                "revisions": {"rev1": {"_number": 1}},
            }

        change = min_owners.GerritChange("https://host", "456", 9)
        with self.assertRaisesRegex(RuntimeError, "Patchset 9 not found"):
            min_owners.fetch_change(get, change)


class FetchApprovedFilesTest(unittest.TestCase):
    def test_paginates_and_handles_mixed_statuses(self) -> None:
        pages = {
            "/changes/1/code_owners.status": {
                "file_code_owner_statuses": [
                    {
                        "new_path_status": {
                            "path": "a.cc",
                            "status": "APPROVED",
                        },
                        "old_path_status": {
                            "path": "old.cc",
                            "status": "INSUFFICIENT_REVIEWERS",
                        },
                    },
                    {
                        "new_path_status": {
                            "path": "b.cc",
                            "status": "PENDING",
                        },
                    },
                ],
                "more": True,
            },
            "/changes/1/code_owners.status?start=2": {
                "file_code_owner_statuses": [
                    {
                        "new_path_status": {
                            "path": "c.cc",
                            "status": "APPROVED",
                        },
                        "old_path_status": {
                            "path": "b.cc",
                            "status": "APPROVED",
                        },
                    }
                ],
                "more": False,
            },
        }
        self.assertEqual(
            min_owners.fetch_approved_files(pages.__getitem__, "1"),
            {"a.cc", "c.cc"},
        )


class GerritGetterTest(unittest.TestCase):
    def test_unauthorized_probe_uses_gob_curl(self) -> None:
        def urlopen(url: str, timeout: int) -> Any:
            raise urllib.error.HTTPError(
                url, 401, "Unauthorized", email.message.Message(), None
            )

        run = mock.Mock(
            return_value=subprocess.CompletedProcess(
                [], 0, stdout=min_owners.XSSI_PREFIX + "{}", stderr=""
            )
        )
        with mock.patch.object(
            urllib.request, "urlopen", urlopen
        ), mock.patch.object(
            shutil, "which", return_value="/bin/gob-curl"
        ), mock.patch.object(
            subprocess, "run", run
        ):
            get = min_owners.gerrit_getter("https://host")
            self.assertEqual(get("/foo"), {})
        self.assertIn("https://host/a/foo", run.call_args.args[0])

    def test_other_probe_errors_propagate(self) -> None:
        def urlopen(url: str, timeout: int) -> Any:
            raise urllib.error.HTTPError(
                url, 500, "Oops", email.message.Message(), None
            )

        with mock.patch.object(urllib.request, "urlopen", urlopen):
            with self.assertRaises(urllib.error.HTTPError):
                min_owners.gerrit_getter("https://host")

    def test_bearer_token_used_when_accepted(self) -> None:
        requests: list[urllib.request.Request] = []

        class FakeResp(io.BytesIO):
            def __init__(self, body: bytes, url: str) -> None:
                super().__init__(body)
                self.url = url

        def urlopen(req: Any, timeout: int) -> Any:
            assert isinstance(req, urllib.request.Request)
            requests.append(req)
            return FakeResp(
                (min_owners.XSSI_PREFIX + '{"ok": true}').encode(), req.full_url
            )

        with mock.patch.object(urllib.request, "urlopen", urlopen):
            get = min_owners.gerrit_getter("https://host", token="tok")
            self.assertEqual(get("/foo"), {"ok": True})
        self.assertEqual(
            [r.full_url for r in requests],
            [
                "https://host/a/config/server/version",
                "https://host/a/foo",
            ],
        )
        self.assertEqual(requests[1].get_header("Authorization"), "Bearer tok")

    def test_bearer_token_401_falls_back_to_anonymous(self) -> None:
        class FakeResp(io.BytesIO):
            def __init__(self, body: bytes, url: str) -> None:
                super().__init__(body)
                self.url = url

        def urlopen(req: Any, timeout: int) -> Any:
            url = (
                req.full_url if isinstance(req, urllib.request.Request) else req
            )
            if "/a/" in url:
                raise urllib.error.HTTPError(
                    url, 401, "Unauthorized", email.message.Message(), None
                )
            return FakeResp(
                (min_owners.XSSI_PREFIX + '{"anon": true}').encode(), url
            )

        with mock.patch.object(urllib.request, "urlopen", urlopen):
            get = min_owners.gerrit_getter("https://host", token="bad")
            self.assertEqual(get("/foo"), {"anon": True})

    def test_retries_http_429_with_retry_after(self) -> None:
        calls = 0
        now = 100.0

        class FakeResp(io.BytesIO):
            def __init__(self, body: bytes, url: str) -> None:
                super().__init__(body)
                self.url = url

        def urlopen(req: Any, timeout: int) -> Any:
            nonlocal calls
            url = (
                req.full_url if isinstance(req, urllib.request.Request) else req
            )
            if url.endswith("/version"):
                return FakeResp(b')]}\'\n"1.0"', url)
            calls += 1
            if calls == 1:
                headers = email.message.Message()
                headers["Retry-After"] = "2"
                raise urllib.error.HTTPError(
                    url, 429, "Too Many Requests", headers, None
                )
            return FakeResp(
                (min_owners.XSSI_PREFIX + '{"ok": true}').encode(), url
            )

        sleeps: list[float] = []

        def fake_sleep(secs: float) -> None:
            nonlocal now
            sleeps.append(secs)
            now += secs

        with (
            mock.patch.object(urllib.request, "urlopen", urlopen),
            mock.patch.object(time, "monotonic", lambda: now),
            mock.patch.object(time, "sleep", fake_sleep),
        ):
            get = min_owners.gerrit_getter("https://host")
            self.assertEqual(get("/foo"), {"ok": True})
        self.assertEqual(calls, 2)
        # First sleep is the 2s Retry-After cooldown; second is the stagger jitter.
        self.assertEqual(len(sleeps), 2)
        self.assertEqual(sleeps[0], 2.0)
        self.assertLessEqual(sleeps[1], 0.5)

    def test_retry_exhaustion_and_non_retryable_errors(self) -> None:
        now = 100.0

        class FakeResp(io.BytesIO):
            def __init__(self, body: bytes, url: str) -> None:
                super().__init__(body)
                self.url = url

        for code, want_calls in ((429, min_owners.MAX_RETRIES + 1), (404, 1)):
            with self.subTest(code=code):
                calls = 0

                def urlopen(req: Any, timeout: int, code: int = code) -> Any:
                    nonlocal calls
                    url = (
                        req.full_url
                        if isinstance(req, urllib.request.Request)
                        else req
                    )
                    if url.endswith("/version"):
                        return FakeResp(b')]}\'\n"1.0"', url)
                    calls += 1
                    raise urllib.error.HTTPError(
                        url, code, "Err", email.message.Message(), None
                    )

                def fake_sleep(secs: float) -> None:
                    nonlocal now
                    now += secs

                with (
                    mock.patch.object(urllib.request, "urlopen", urlopen),
                    mock.patch.object(time, "monotonic", lambda: now),
                    mock.patch.object(time, "sleep", fake_sleep),
                ):
                    get = min_owners.gerrit_getter("https://host")
                    with self.assertRaises(RuntimeError):
                        get("/foo")
                self.assertEqual(calls, want_calls)

    def test_retries_timeout_error(self) -> None:
        now = 100.0
        calls = 0

        class FakeResp(io.BytesIO):
            def __init__(self, body: bytes, url: str) -> None:
                super().__init__(body)
                self.url = url

        def urlopen(req: Any, timeout: int) -> Any:
            nonlocal calls
            url = (
                req.full_url if isinstance(req, urllib.request.Request) else req
            )
            if url.endswith("/version"):
                return FakeResp(b')]}\'\n"1.0"', url)
            calls += 1
            if calls == 1:
                raise TimeoutError("timed out")
            return FakeResp(
                (min_owners.XSSI_PREFIX + '{"ok": true}').encode(), url
            )

        def fake_sleep(secs: float) -> None:
            nonlocal now
            now += secs

        with (
            mock.patch.object(urllib.request, "urlopen", urlopen),
            mock.patch.object(time, "monotonic", lambda: now),
            mock.patch.object(time, "sleep", fake_sleep),
        ):
            get = min_owners.gerrit_getter("https://host")
            self.assertEqual(get("/foo"), {"ok": True})
        self.assertEqual(calls, 2)

    def test_gob_curl_retries_429(self) -> None:
        now = 100.0

        def urlopen(url: str, timeout: int) -> Any:
            raise urllib.error.HTTPError(
                url, 401, "Unauthorized", email.message.Message(), None
            )

        run = mock.Mock(
            side_effect=[
                subprocess.CompletedProcess(
                    [],
                    22,
                    stdout="",
                    stderr="curl: (22) The requested URL returned error: 429",
                ),
                subprocess.CompletedProcess(
                    [],
                    0,
                    stdout=min_owners.XSSI_PREFIX + '{"ok": true}',
                    stderr="",
                ),
            ]
        )
        sleeps: list[float] = []

        def fake_sleep(secs: float) -> None:
            nonlocal now
            sleeps.append(secs)
            now += secs

        with (
            mock.patch.object(urllib.request, "urlopen", urlopen),
            mock.patch.object(shutil, "which", return_value="/bin/gob-curl"),
            mock.patch.object(subprocess, "run", run),
            mock.patch.object(time, "monotonic", lambda: now),
            mock.patch.object(time, "sleep", fake_sleep),
        ):
            get = min_owners.gerrit_getter("https://host")
            self.assertEqual(get("/foo"), {"ok": True})
        self.assertEqual(run.call_count, 2)
        self.assertEqual(len(sleeps), 2)


class OwnersToCoverTest(unittest.TestCase):
    def test_filters(self) -> None:
        file_owners = {
            "anyone.md": None,
            "authors.cc": {"author@example.com": 1, "bob@example.com": 1},
            "root_only.cc": {"root@example.com": 1},
            "mixed.cc": {"alice@example.com": 1, "root@example.com": 2},
        }
        self.assertEqual(
            min_owners.owners_to_cover(
                file_owners,
                root_owners={"root@example.com"},
                author="author@example.com",
                include_root=False,
            ),
            {
                # Root owners are a fallback when nobody else owns the file.
                "root_only.cc": {"root@example.com": 1},
                "mixed.cc": {"alice@example.com": 1},
            },
        )

    def test_include_root(self) -> None:
        file_owners = {
            "mixed.cc": {"alice@example.com": 1, "root@example.com": 2}
        }
        self.assertEqual(
            min_owners.owners_to_cover(
                file_owners,
                root_owners={"root@example.com"},
                author="author@example.com",
                include_root=True,
            ),
            file_owners,
        )

    def test_root_owner_author_needs_no_reviewers(self) -> None:
        # Code-owners lists root owners for every file (unless an OWNERS file
        # sets noparent), so a root owner's implicit approval covers it all.
        file_owners = {
            "a.cc": {"alice@example.com": 1, "root@example.com": 2},
            "b.cc": {"bob@example.com": 1, "root@example.com": 3},
        }
        self.assertEqual(
            min_owners.owners_to_cover(
                file_owners,
                root_owners={"root@example.com"},
                author="root@example.com",
                include_root=False,
            ),
            {},
        )

    def test_skips_unavailable_owners(self) -> None:
        file_owners = {
            "some_out.cc": {"alice@example.com": 1, "bob@example.com": 1},
            # An available root owner beats an unavailable regular owner.
            "use_root.cc": {"alice@example.com": 1, "root@example.com": 2},
            # If everyone's out, someone still has to review.
            "all_out.cc": {"alice@example.com": 1},
        }
        self.assertEqual(
            min_owners.owners_to_cover(
                file_owners,
                root_owners={"root@example.com"},
                author="author@example.com",
                include_root=False,
                unavailable={"alice@example.com"},
            ),
            {
                "some_out.cc": {"bob@example.com": 1},
                "use_root.cc": {"root@example.com": 2},
                "all_out.cc": {"alice@example.com": 1},
            },
        )


class GreedyCoverTest(unittest.TestCase):
    def test_prefers_owner_covering_most_files(self) -> None:
        picks, unowned = min_owners.greedy_cover(
            {
                "a/1": {"alice@example.com": 1, "bob@example.com": 1},
                "a/2": {"alice@example.com": 1},
                "b/1": {"alice@example.com": 2, "carol@example.com": 1},
                "c/1": {"dave@example.com": 1},
            }
        )
        self.assertEqual(
            picks,
            [
                ("alice@example.com", ["a/1", "a/2", "b/1"]),
                ("dave@example.com", ["c/1"]),
            ],
        )
        self.assertEqual(unowned, [])

    def test_ties_go_to_closer_owner(self) -> None:
        picks, _ = min_owners.greedy_cover(
            {
                "a/1": {"alice@example.com": 2, "bob@example.com": 1},
                "a/2": {"alice@example.com": 2, "bob@example.com": 1},
            }
        )
        self.assertEqual(picks, [("bob@example.com", ["a/1", "a/2"])])

    def test_unowned_files(self) -> None:
        picks, unowned = min_owners.greedy_cover(
            {"a": {"alice@example.com": 1}, "orphan": {}}
        )
        self.assertEqual(picks, [("alice@example.com", ["a"])])
        self.assertEqual(unowned, ["orphan"])


class AllMinCoversTest(unittest.TestCase):
    def test_groups_interchangeable_owners(self) -> None:
        covers = min_owners.all_min_covers(
            {
                "a/1": {"alice@example.com": 1, "bob@example.com": 2},
                "b/1": {"carol@example.com": 1, "dave@example.com": 1},
            }
        )
        self.assertEqual(
            covers,
            [
                [
                    (["alice@example.com", "bob@example.com"], ["a/1"]),
                    (["carol@example.com", "dave@example.com"], ["b/1"]),
                ]
            ],
        )

    def test_finds_covers_greedy_misses(self) -> None:
        # Greedy grabs alice first (3 files) and then needs two more owners.
        # bob + carol cover everything with two.
        file_owners = {
            "1": {"alice@example.com": 1, "bob@example.com": 1},
            "2": {"alice@example.com": 1, "bob@example.com": 1},
            "3": {"alice@example.com": 1, "carol@example.com": 1},
            "4": {"bob@example.com": 1},
            "5": {"carol@example.com": 1},
        }
        picks, _ = min_owners.greedy_cover(file_owners)
        self.assertEqual(len(picks), 3)
        self.assertEqual(
            min_owners.all_min_covers(file_owners),
            [
                [
                    (["bob@example.com"], ["1", "2", "4"]),
                    (["carol@example.com"], ["3", "5"]),
                ]
            ],
        )

    def test_multiple_options_closest_first(self) -> None:
        covers = min_owners.all_min_covers(
            {
                "1": {"far@example.com": 5, "x@example.com": 1},
                "2": {"far@example.com": 5, "y@example.com": 1},
                "3": {"near@example.com": 1, "x@example.com": 1},
                "4": {"near@example.com": 1, "y@example.com": 1},
            }
        )
        self.assertEqual(
            covers,
            [
                # Total distance 4.
                [
                    (["x@example.com"], ["1", "3"]),
                    (["y@example.com"], ["2", "4"]),
                ],
                # Total distance 12.
                [
                    (["far@example.com"], ["1", "2"]),
                    (["near@example.com"], ["3", "4"]),
                ],
            ],
        )

    def test_unowned_and_empty(self) -> None:
        self.assertEqual(
            min_owners.all_min_covers(
                {"a": {"alice@example.com": 1}, "orphan": {}}
            ),
            [[(["alice@example.com"], ["a"])]],
        )
        self.assertEqual(min_owners.all_min_covers({}), [[]])

    def test_gives_up_past_budget(self) -> None:
        file_owners = {
            str(i): {f"o{i}@example.com": 1, f"o{i + 1}@example.com": 1}
            for i in range(20)
        }
        self.assertIsNone(min_owners.all_min_covers(file_owners, max_steps=10))
        self.assertIsNotNone(min_owners.all_min_covers(file_owners))

    def test_gives_up_on_deep_recursion(self) -> None:
        # No owner covers more than one file, so the search goes one level
        # deeper per file.
        file_owners = {
            str(i): {f"o{i}@example.com": 1, f"p{i}@example.com": 1}
            for i in range(100)
        }
        old = sys.getrecursionlimit()
        # Leave room for the test runner's frames but not for 100 levels.
        sys.setrecursionlimit(len(inspect.stack(0)) + 50)
        try:
            self.assertIsNone(min_owners.all_min_covers(file_owners))
        finally:
            sys.setrecursionlimit(old)


class PickReviewersTest(unittest.TestCase):
    def test_closer_owner_always_wins(self) -> None:
        file_owners = {
            "1": {"near@example.com": 1, "far@example.com": 2},
        }
        covers = min_owners.all_min_covers(file_owners)
        assert covers is not None
        distance = min_owners.owner_distances(file_owners)
        for seed in range(20):
            self.assertEqual(
                min_owners.pick_reviewers(
                    covers, distance, random.Random(seed)
                ),
                [("near@example.com", ["1"])],
            )

    def test_prefers_closer_cover(self) -> None:
        file_owners = {
            "1": {"far@example.com": 5, "x@example.com": 1},
            "2": {"far@example.com": 5, "y@example.com": 1},
            "3": {"near@example.com": 1, "x@example.com": 1},
            "4": {"near@example.com": 1, "y@example.com": 1},
        }
        covers = min_owners.all_min_covers(file_owners)
        assert covers is not None
        distance = min_owners.owner_distances(file_owners)
        for seed in range(20):
            picks = min_owners.pick_reviewers(
                covers, distance, random.Random(seed)
            )
            self.assertEqual(
                [o for o, _ in picks], ["x@example.com", "y@example.com"]
            )

    def test_ties_are_random_but_seeded(self) -> None:
        tied = [f"o{i}@example.com" for i in range(5)]
        file_owners = {"1": {o: 1 for o in tied}}
        covers = min_owners.all_min_covers(file_owners)
        assert covers is not None
        distance = min_owners.owner_distances(file_owners)

        def pick(seed: str) -> str:
            picks = min_owners.pick_reviewers(
                covers, distance, random.Random(seed)
            )
            return picks[0][0]

        self.assertEqual(pick("a"), pick("a"))
        self.assertEqual(
            {pick(str(seed)) for seed in range(50)},
            set(tied),
        )

    def test_picks_among_equally_close_options(self) -> None:
        file_owners = {
            "1": {"a@example.com": 1, "x@example.com": 1},
            "2": {"a@example.com": 1, "y@example.com": 1},
            "3": {"b@example.com": 1, "x@example.com": 1},
            "4": {"b@example.com": 1, "y@example.com": 1},
        }
        covers = min_owners.all_min_covers(file_owners)
        assert covers is not None
        self.assertEqual(len(covers), 2)
        distance = min_owners.owner_distances(file_owners)
        picked = {
            tuple(
                o
                for o, _ in min_owners.pick_reviewers(
                    covers, distance, random.Random(seed)
                )
            )
            for seed in range(50)
        }
        self.assertEqual(
            picked,
            {
                ("a@example.com", "b@example.com"),
                ("x@example.com", "y@example.com"),
            },
        )


class OutOfOfficeTest(unittest.TestCase):
    def test_only_out_of_office_counts(self) -> None:
        body = ")]}'\n" + json.dumps(
            [
                {"account_id": 1, "status": "OUT_OF_OFFICE"},
                {"account_id": 2, "status": "OUTSIDE_WORKING_HOURS"},
                {"account_id": 3, "status": "NORMAL_AVAILABILITY"},
            ]
        )
        requests: list[urllib.request.Request] = []

        def urlopen(req: urllib.request.Request, timeout: int) -> Any:
            requests.append(req)
            return io.BytesIO(body.encode())

        with mock.patch.object(urllib.request, "urlopen", urlopen):
            ooo = min_owners.out_of_office(
                "https://host",
                {"a@x": 1, "b@x": 2, "c@x": 3},
                "token",
            )
        self.assertEqual(ooo, {"a@x"})
        self.assertEqual(len(requests), 1)
        self.assertEqual(
            requests[0].full_url,
            "https://host/a/plugins/availability/statuses/?id=1&id=2&id=3",
        )
        self.assertEqual(
            requests[0].get_header("Authorization"), "Bearer token"
        )

    def test_ignores_people_back_soon(self) -> None:
        now = 1_000_000
        body = ")]}'\n" + json.dumps(
            [
                {
                    "account_id": 1,
                    "status": "OUT_OF_OFFICE",
                    "return_time": {"seconds": now + 60 * 60},
                },
                {
                    "account_id": 2,
                    "status": "OUT_OF_OFFICE",
                    "return_time": {"seconds": now + 24 * 60 * 60},
                },
            ]
        )

        def urlopen(req: urllib.request.Request, timeout: int) -> Any:
            return io.BytesIO(body.encode())

        with mock.patch.object(urllib.request, "urlopen", urlopen):
            ooo = min_owners.out_of_office(
                "https://host", {"soon@x": 1, "later@x": 2}, "token", now=now
            )
        self.assertEqual(ooo, {"later@x"})

    def test_batches_requests(self) -> None:
        ids = {f"o{i}@x": i for i in range(250)}
        requests: list[str] = []

        def urlopen(req: urllib.request.Request, timeout: int) -> Any:
            requests.append(req.full_url)
            query = urllib.parse.urlparse(req.full_url).query
            statuses = [
                {"account_id": int(i), "status": "OUT_OF_OFFICE"}
                for _, i in urllib.parse.parse_qsl(query)
            ]
            return io.BytesIO((")]}'\n" + json.dumps(statuses)).encode())

        with mock.patch.object(urllib.request, "urlopen", urlopen):
            ooo = min_owners.out_of_office("https://host", ids, "token")
        self.assertEqual(len(requests), 3)
        self.assertEqual(ooo, set(ids))

    def test_failures_become_runtime_errors(self) -> None:
        def timeout(req: urllib.request.Request, timeout: int) -> Any:
            raise TimeoutError("read timed out")

        def bad_shape(req: urllib.request.Request, timeout: int) -> Any:
            return io.BytesIO(b')]}\'\n[{"account_id": 99}]')

        for urlopen in (timeout, bad_shape):
            with self.subTest(urlopen=urlopen.__name__):
                with mock.patch.object(urllib.request, "urlopen", urlopen):
                    with self.assertRaises(RuntimeError):
                        min_owners.out_of_office("https://h", {"a@x": 1}, "t")


class LuciAuthTokenTest(unittest.TestCase):
    def test_missing_binary(self) -> None:
        with (
            mock.patch.object(os.path, "exists", return_value=False),
            mock.patch.object(shutil, "which", return_value=None),
        ):
            with self.assertRaisesRegex(RuntimeError, "on PATH"):
                min_owners.luci_auth_token()

    def test_not_logged_in(self) -> None:
        proc = subprocess.CompletedProcess(
            [], 1, stdout="", stderr="Not logged in.\n"
        )
        with mock.patch.object(shutil, "which", return_value="/luci-auth"):
            with mock.patch.object(subprocess, "run", return_value=proc):
                with self.assertRaisesRegex(RuntimeError, "Not logged in"):
                    min_owners.luci_auth_token()


if __name__ == "__main__":
    unittest.main()
