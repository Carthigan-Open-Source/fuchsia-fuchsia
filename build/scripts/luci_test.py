#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for build/scripts/luci.py."""

import contextlib
import http.client
import http.server
import io
import json
import os
import shlex
import stat
import sys
import threading
import unittest
import urllib.parse
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path
from typing import Any
from unittest import mock

from build.scripts import luci

_Response = tuple[int, dict[str, str], bytes]


class _FakeMetadataServer:
    """In-process mock GCE metadata HTTP server for unit tests."""

    def __init__(
        self,
        handler_fn: Callable[[str, dict[str, str]], _Response],
    ) -> None:
        self.requests: list[tuple[str, dict[str, str]]] = []
        self._handler_fn = handler_fn

        server_outer = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                headers = {k.lower(): v for k, v in self.headers.items()}
                server_outer.requests.append((self.path, headers))
                if headers.get("metadata-flavor") != "Google":
                    self.send_response(403)
                    self.end_headers()
                    self.wfile.write(b"missing Metadata-Flavor: Google")
                    return
                status, resp_headers, body = server_outer._handler_fn(
                    self.path, headers
                )
                self.send_response(status)
                for key, value in resp_headers.items():
                    self.send_header(key, value)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args: Any) -> None:
                del format, args

        self._httpd = http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), _Handler
        )
        self.host = f"127.0.0.1:{self._httpd.server_port}"
        self._thread = threading.Thread(
            target=self._httpd.serve_forever,
            kwargs={"poll_interval": 0.05},
            daemon=True,
        )

    def __enter__(self) -> "_FakeMetadataServer":
        self._thread.start()
        return self

    def __exit__(self, *args: Any) -> None:
        del args
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5)


def _gce_headers(**extra: str) -> dict[str, str]:
    headers = {"Metadata-Flavor": "Google"}
    headers.update(extra)
    return headers


def _static_handler(
    status: int,
    body: bytes,
    headers: dict[str, str] | None = None,
) -> Callable[[str, dict[str, str]], _Response]:
    resp_headers = _gce_headers() if headers is None else dict(headers)

    def handle(_path: str, _headers: dict[str, str]) -> _Response:
        return status, resp_headers, body

    return handle


class LuciTest(unittest.TestCase):
    def test_env_var_groups(self) -> None:
        self.assertSequenceEqual(
            luci.INFRA_ENV_VARS,
            (
                "BUILDBUCKET_ID",
                "BUILDBUCKET_BUILDER",
                "SWARMING_TASK_ID",
            ),
        )
        self.assertSequenceEqual(
            luci.AUTH_ENV_VARS,
            (
                "LUCI_AUTH_CREDENTIAL_HELPER",
                "LUCI_CONTEXT",
            ),
        )

    def test_accessors(self) -> None:
        self.assertIsNone(luci.buildbucket_id({}))
        self.assertIsNone(luci.buildbucket_id({"BUILDBUCKET_ID": ""}))
        self.assertEqual(
            luci.buildbucket_id({"BUILDBUCKET_ID": "12345"}), "12345"
        )

        self.assertIsNone(luci.buildbucket_builder({}))
        self.assertIsNone(luci.buildbucket_builder({"BUILDBUCKET_BUILDER": ""}))
        self.assertEqual(
            luci.buildbucket_builder({"BUILDBUCKET_BUILDER": "core.x64"}),
            "core.x64",
        )

    def test_is_buildbucket_and_infra_env(self) -> None:
        self.assertFalse(luci.is_buildbucket_env({}))
        self.assertFalse(luci.is_buildbucket_env({"SWARMING_TASK_ID": "1"}))
        self.assertFalse(luci.is_buildbucket_env({"BUILDBUCKET_ID": ""}))
        self.assertTrue(luci.is_buildbucket_env({"BUILDBUCKET_ID": "1"}))

        self.assertFalse(luci.is_infra_env({}))
        self.assertFalse(luci.is_infra_env({"BUILDBUCKET_ID": ""}))
        self.assertFalse(luci.is_infra_env({"SWARMING_TASK_ID": ""}))
        self.assertTrue(luci.is_infra_env({"BUILDBUCKET_ID": "1"}))
        self.assertTrue(luci.is_infra_env({"SWARMING_TASK_ID": "1"}))
        self.assertTrue(
            luci.is_infra_env({"BUILDBUCKET_ID": "1", "SWARMING_TASK_ID": "2"})
        )

    def test_display_info(self) -> None:
        self.assertEqual(
            luci.display_info({}), "BUILDBUCKET_ID=, SWARMING_TASK_ID="
        )
        self.assertEqual(
            luci.display_info({"BUILDBUCKET_ID": "123"}),
            "BUILDBUCKET_ID=123, SWARMING_TASK_ID=",
        )
        self.assertEqual(
            luci.display_info(
                {"BUILDBUCKET_ID": "123", "SWARMING_TASK_ID": "456"}
            ),
            "BUILDBUCKET_ID=123, SWARMING_TASK_ID=456",
        )

    @mock.patch.object(luci, "shutil", autospec=True, spec_set=True)
    def test_detect_credential_helper(
        self, mock_shutil: mock.MagicMock
    ) -> None:
        cases: Sequence[tuple[str, Mapping[str, str], str | None, str]] = (
            (
                "explicit_path_found",
                {"PATH": "/bin:/usr/bin:/usr/local/bin"},
                "/usr/bin/sso-cred-helper",
                "/bin:/usr/bin:/usr/local/bin",
            ),
            (
                "default_path_not_found",
                {},
                None,
                os.defpath,
            ),
            (
                "empty_path_uses_default",
                {"PATH": ""},
                "/usr/bin/sso-cred-helper",
                os.defpath,
            ),
            (
                "empty_luci_context_still_detects",
                {"LUCI_CONTEXT": ""},
                "/usr/bin/sso-cred-helper",
                os.defpath,
            ),
        )
        for name, env, which_result, expected_path in cases:
            with self.subTest(name):
                mock_shutil.which.reset_mock()
                mock_shutil.which.return_value = which_result

                self.assertEqual(
                    luci.detect_credential_helper(env), which_result
                )
                mock_shutil.which.assert_called_once_with(
                    "sso-cred-helper", path=expected_path
                )

    @mock.patch.object(luci, "shutil", autospec=True, spec_set=True)
    def test_detect_credential_helper_skips_when_already_configured(
        self, mock_shutil: mock.MagicMock
    ) -> None:
        cases = (
            (
                "explicit_helper",
                {"LUCI_AUTH_CREDENTIAL_HELPER": "/custom/helper"},
            ),
            (
                "empty_helper_disables_detection",
                {"LUCI_AUTH_CREDENTIAL_HELPER": ""},
            ),
            (
                "luci_context_present",
                {"LUCI_CONTEXT": "/tmp/luci_context.json"},
            ),
        )
        for name, env in cases:
            with self.subTest(name):
                mock_shutil.which.reset_mock()
                self.assertIsNone(luci.detect_credential_helper(env))
                mock_shutil.which.assert_not_called()


class GceMetadataCredHelperTest(unittest.TestCase):
    def test_format_unix_date(self) -> None:
        self.assertEqual(
            luci._format_unix_date(1_797_144_617),
            "Sun Dec 13 06:50:17 UTC 2026",
        )
        self.assertEqual(
            luci._format_unix_date(1_767_323_045),
            "Fri Jan  2 03:04:05 UTC 2026",
        )

    def test_parse_scopes(self) -> None:
        self.assertEqual(
            luci._parse_scopes(
                [
                    "https://www.googleapis.com/auth/userinfo.email,"
                    " https://www.googleapis.com/auth/cloud-platform",
                    "https://www.googleapis.com/auth/userinfo.email",
                    " scope-a  scope-b ",
                ]
            ),
            [
                "https://www.googleapis.com/auth/userinfo.email",
                "https://www.googleapis.com/auth/cloud-platform",
                "scope-a",
                "scope-b",
            ],
        )

    def test_fetch_gce_metadata_token_with_scopes(self) -> None:
        def handle(path: str, _headers: dict[str, str]) -> _Response:
            parsed = urllib.parse.urlsplit(path)
            self.assertEqual(
                parsed.path,
                "/computeMetadata/v1/instance/service-accounts/default/token",
            )
            self.assertEqual(
                urllib.parse.parse_qs(parsed.query),
                {"scopes": [luci._GCE_PROBE_SCOPE]},
            )
            return (
                200,
                _gce_headers(),
                json.dumps(
                    {"access_token": "tok-scoped", "expires_in": 1800}
                ).encode("utf-8"),
            )

        with _FakeMetadataServer(handle) as srv:
            result = luci._fetch_gce_metadata_token(
                host=srv.host,
                scopes=[luci._GCE_PROBE_SCOPE],
                now=lambda: 1_797_142_817.0,
            )
            self.assertEqual(
                result,
                {
                    "token": "tok-scoped",
                    "expiry": "Sun Dec 13 06:50:17 UTC 2026",
                },
            )
            self.assertEqual(len(srv.requests), 1)
            self.assertEqual(srv.requests[0][1]["metadata-flavor"], "Google")

    def test_fetch_gce_metadata_token_falls_back_on_400_or_404(self) -> None:
        def make_handler(
            code: int,
        ) -> Callable[[str, dict[str, str]], _Response]:
            def handle(path: str, _headers: dict[str, str]) -> _Response:
                if "?" in path:
                    return code, _gce_headers(), b"scoped query rejected"
                return (
                    200,
                    _gce_headers(),
                    json.dumps(
                        {"access_token": "tok-unscoped", "expires_in": 60}
                    ).encode("utf-8"),
                )

            return handle

        for status_code in (400, 404):
            with self.subTest(status_code=status_code):
                with _FakeMetadataServer(make_handler(status_code)) as srv:
                    result = luci._fetch_gce_metadata_token(
                        host=srv.host,
                        scopes=["scope-a"],
                        now=lambda: 1_797_144_557.0,
                    )
                    self.assertEqual(result["token"], "tok-unscoped")
                    self.assertEqual(len(srv.requests), 2)
                    self.assertIn("?scopes=scope-a", srv.requests[0][0])
                    self.assertEqual(
                        srv.requests[1][0],
                        "/computeMetadata/v1/instance/service-accounts/"
                        "default/token",
                    )

    def test_fetch_gce_metadata_token_errors(self) -> None:
        with _FakeMetadataServer(_static_handler(500, b"boom")) as srv:
            with self.assertRaisesRegex(luci._GceMetadataError, "HTTP 500"):
                luci._fetch_gce_metadata_token(
                    host=srv.host, scopes=["scope-a"]
                )
            self.assertEqual(len(srv.requests), 1)
            with self.assertRaisesRegex(luci._GceMetadataError, "HTTP 500"):
                luci._fetch_gce_metadata_token(host=srv.host)
            self.assertEqual(len(srv.requests), 2)

        for body, pattern in (
            (b"{}", "missing 'access_token'"),
            (b'{"access_token": ""}', "missing 'access_token'"),
            (b"not-json", "invalid JSON"),
            (b"[]", "not a JSON object"),
        ):
            with self.subTest(body=body):
                with _FakeMetadataServer(_static_handler(200, body)) as srv:
                    with self.assertRaisesRegex(
                        luci._GceMetadataError, pattern
                    ):
                        luci._fetch_gce_metadata_token(host=srv.host)

    def test_rejects_missing_flavor_header_and_redirects(self) -> None:
        body = json.dumps({"access_token": "tok", "expires_in": 60}).encode(
            "utf-8"
        )
        bad_headers: Sequence[dict[str, str]] = (
            {},
            {"Metadata-Flavor": "NotGoogle"},
        )
        for resp_headers in bad_headers:
            with self.subTest(resp_headers=resp_headers):
                with _FakeMetadataServer(
                    _static_handler(200, body, headers=resp_headers)
                ) as srv:
                    with self.assertRaisesRegex(
                        luci._GceMetadataError, "Metadata-Flavor: Google"
                    ):
                        luci._fetch_gce_metadata_token(host=srv.host)

        def handle_redirect(path: str, _headers: dict[str, str]) -> _Response:
            if path == "/redirected":
                return 200, _gce_headers(), body
            return 302, _gce_headers(Location="/redirected"), b""

        with _FakeMetadataServer(handle_redirect) as srv:
            with self.assertRaisesRegex(
                luci._GceMetadataError, "Unexpected HTTP redirect"
            ):
                luci._fetch_gce_metadata_token(
                    host=srv.host, scopes=["scope-a"]
                )
            self.assertEqual(len(srv.requests), 1)

    def test_converts_http_exception_and_bypasses_proxy(self) -> None:
        for exc in (
            http.client.BadStatusLine("bad status"),
            http.client.IncompleteRead(b"partial"),
        ):
            with self.subTest(exc=type(exc).__name__):
                with mock.patch.object(
                    luci, "_gce_metadata_get", autospec=True, side_effect=exc
                ):
                    with self.assertRaisesRegex(
                        luci._GceMetadataError, "token request failed"
                    ):
                        luci._fetch_gce_metadata_token(scopes=["scope-a"])
                    with self.assertRaisesRegex(
                        luci._GceMetadataError, "token request failed"
                    ):
                        luci._fetch_gce_metadata_token()

        body = json.dumps(
            {"access_token": "tok-no-proxy", "expires_in": 60}
        ).encode("utf-8")
        with _FakeMetadataServer(_static_handler(200, body)) as srv:
            with mock.patch.dict(
                os.environ,
                {
                    "http_proxy": "http://127.0.0.1:1",
                    "HTTP_PROXY": "http://127.0.0.1:1",
                },
            ):
                result = luci._fetch_gce_metadata_token(host=srv.host)
                self.assertEqual(result["token"], "tok-no-proxy")

    def test_has_gce_metadata_credentials(self) -> None:
        body = json.dumps({"access_token": "tok-ok", "expires_in": 60}).encode(
            "utf-8"
        )
        with _FakeMetadataServer(_static_handler(200, body)) as srv:
            self.assertTrue(luci.has_gce_metadata_credentials(host=srv.host))

        with _FakeMetadataServer(
            _static_handler(404, b"No service account scopes specified")
        ) as srv:
            self.assertFalse(luci.has_gce_metadata_credentials(host=srv.host))

    def test_gce_credential_helper_context_manager(self) -> None:
        expected_py = shlex.quote(os.path.abspath(sys.executable))
        expected_script = shlex.quote(os.path.abspath(luci.__file__))
        with luci.gce_credential_helper() as helper_path:
            wrapper = Path(helper_path)
            self.assertTrue(wrapper.is_file())
            self.assertEqual(stat.S_IMODE(wrapper.stat().st_mode), 0o700)
            self.assertEqual(
                wrapper.read_text(encoding="utf-8"),
                f'#!/bin/sh\nexec {expected_py} -S {expected_script} "$@"\n',
            )
            tmp_dir = wrapper.parent
        self.assertFalse(tmp_dir.exists())

    def test_main_cli_emits_luci_json_and_handles_errors(self) -> None:
        body = json.dumps(
            {"access_token": "tok-cli", "expires_in": 300}
        ).encode("utf-8")
        with _FakeMetadataServer(_static_handler(200, body)) as srv:
            with mock.patch.dict(
                os.environ, {luci._GCE_METADATA_HOST_ENV: srv.host}
            ):
                stdout = io.StringIO()
                with contextlib.redirect_stdout(stdout):
                    rc = luci.main(["-scopes", luci._GCE_PROBE_SCOPE])
        self.assertEqual(rc, 0)
        payload = json.loads(stdout.getvalue())
        self.assertEqual(payload["token"], "tok-cli")
        self.assertIn("UTC", payload["expiry"])

        with _FakeMetadataServer(_static_handler(500, b"error")) as srv:
            with mock.patch.dict(
                os.environ, {luci._GCE_METADATA_HOST_ENV: srv.host}
            ):
                stderr = io.StringIO()
                with contextlib.redirect_stderr(stderr):
                    rc = luci.main([])
        self.assertEqual(rc, 1)
        self.assertIn("luci gce-cred-helper:", stderr.getvalue())
        self.assertIn("HTTP 500", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
