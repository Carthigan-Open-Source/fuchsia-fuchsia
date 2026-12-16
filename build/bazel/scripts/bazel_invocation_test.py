#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for bazel_invocation.py."""

import unittest
from pathlib import Path

from build.bazel.scripts import bazel_invocation as bi


class SocketEnvVarsTest(unittest.TestCase):
    def test_empty_sockets(self) -> None:
        self.assertEqual(bi.socket_env_vars(), {})

    def test_rbe_socket_only(self) -> None:
        env = bi.socket_env_vars(rbe_socket=Path("/tmp/fake-rbe.sock"))
        self.assertEqual(
            env,
            {
                bi.ENV_BAZEL_RBE_SOCKET: "/tmp/fake-rbe.sock",
            },
        )

    def test_bes_socket_only(self) -> None:
        env = bi.socket_env_vars(bes_socket="/tmp/fake-bes.sock")
        self.assertEqual(
            env,
            {
                bi.ENV_BAZEL_BES_SOCKET: "/tmp/fake-bes.sock",
            },
        )

    def test_both_sockets(self) -> None:
        env = bi.socket_env_vars(
            rbe_socket="/tmp/fake-rbe.sock",
            bes_socket="/tmp/fake-bes.sock",
        )
        self.assertEqual(
            env,
            {
                bi.ENV_BAZEL_RBE_SOCKET: "/tmp/fake-rbe.sock",
                bi.ENV_BAZEL_BES_SOCKET: "/tmp/fake-bes.sock",
            },
        )


class ResultStoreBazelConfigTest(unittest.TestCase):
    def test_valid_resultstore_configs(self) -> None:
        self.assertEqual(
            bi.VALID_RESULTSTORE_CONFIGS,
            frozenset({bi.CONFIG_RESULTSTORE, bi.CONFIG_RESULTSTORE_INFRA}),
        )

    def test_disabled(self) -> None:
        self.assertIsNone(
            bi.resultstore_bazel_config("none", "loas", in_infra=False)
        )
        self.assertIsNone(
            bi.resultstore_bazel_config("ninja", "loas", in_infra=False)
        )

    def test_developer_loas(self) -> None:
        self.assertEqual(
            bi.resultstore_bazel_config("bazel", "loas", in_infra=False),
            bi.CONFIG_RESULTSTORE,
        )
        self.assertEqual(
            bi.resultstore_bazel_config("all", "loas", in_infra=False),
            bi.CONFIG_RESULTSTORE,
        )

    def test_developer_oauth(self) -> None:
        self.assertEqual(
            bi.resultstore_bazel_config("bazel", "oauth", in_infra=False),
            bi.CONFIG_RESULTSTORE_INFRA,
        )

    def test_infra_loas(self) -> None:
        self.assertEqual(
            bi.resultstore_bazel_config("all", "loas", in_infra=True),
            bi.CONFIG_RESULTSTORE_INFRA,
        )
        self.assertEqual(
            bi.resultstore_bazel_config("bazel", "loas", in_infra=True),
            bi.CONFIG_RESULTSTORE_INFRA,
        )


class EnabledBazelResultStoreTest(unittest.TestCase):
    def test_modes(self) -> None:
        self.assertTrue(bi._enabled_bazel_resultstore("all"))
        self.assertTrue(bi._enabled_bazel_resultstore("bazel"))
        self.assertFalse(bi._enabled_bazel_resultstore("ninja"))
        self.assertFalse(bi._enabled_bazel_resultstore("none"))
        self.assertFalse(bi._enabled_bazel_resultstore(""))


class GenerateBazelrcTest(unittest.TestCase):
    def test_service_proxies_empty(self) -> None:
        self.assertEqual(list(bi.generate_service_proxies_bazelrc({})), [])

    def test_service_proxies_rbe(self) -> None:
        lines = list(
            bi.generate_service_proxies_bazelrc(
                {bi.ENV_BAZEL_RBE_SOCKET: "/tmp/fake-rbe.sock"}
            )
        )
        self.assertEqual(
            lines,
            [
                f"build:{bi.CONFIG_REMOTE_COMMON} --remote_proxy=unix:///tmp/fake-rbe.sock"
            ],
        )

    def test_service_proxies_bes(self) -> None:
        lines = list(
            bi.generate_service_proxies_bazelrc(
                {bi.ENV_BAZEL_BES_SOCKET: "/tmp/fake-bes.sock"}
            )
        )
        self.assertEqual(
            lines,
            [
                f"build:{bi.CONFIG_RESULTSTORE_COMMON} --bes_proxy=unix:///tmp/fake-bes.sock"
            ],
        )

    def test_generate_auth_bazelrc_loas(self) -> None:
        lines = list(bi.generate_auth_bazelrc("loas", "none"))
        self.assertSequenceEqual(
            lines,
            (
                f"build:{bi.CONFIG_REMOTE_COMMON} --config={bi.CONFIG_GCERTAUTH}",
            ),
        )

    def test_generate_auth_bazelrc_resultstore_only_loas(self) -> None:
        lines = list(bi.generate_auth_bazelrc("oauth", "loas"))
        self.assertSequenceEqual(
            lines,
            (
                f"build:{bi.CONFIG_RESULTSTORE_COMMON} --config={bi.CONFIG_GCERTAUTH}",
            ),
        )

    def test_generate_auth_bazelrc_both_loas(self) -> None:
        lines = list(bi.generate_auth_bazelrc("loas", "loas"))
        self.assertSequenceEqual(
            lines,
            (
                f"build:{bi.CONFIG_REMOTE_COMMON} --config={bi.CONFIG_GCERTAUTH}",
                f"build:{bi.CONFIG_RESULTSTORE_COMMON} --config={bi.CONFIG_GCERTAUTH}",
            ),
        )

    def test_generate_auth_bazelrc_non_loas(self) -> None:
        self.assertSequenceEqual(
            list(bi.generate_auth_bazelrc("oauth", "oauth")), ()
        )
        self.assertSequenceEqual(
            list(bi.generate_auth_bazelrc("none", "none")), ()
        )


class QuoteBazelrcArgTest(unittest.TestCase):
    def test_plain_arg_unquoted(self) -> None:
        self.assertEqual(
            bi.quote_bazelrc_arg("--host_jvm_args=-XX:UseAVX=2"),
            "--host_jvm_args=-XX:UseAVX=2",
        )

    def test_empty_arg_quoted(self) -> None:
        self.assertEqual(bi.quote_bazelrc_arg(""), '""')

    def test_whitespace_and_hash_quoted(self) -> None:
        self.assertEqual(
            bi.quote_bazelrc_arg("--host_jvm_args=-Dprop=a b"),
            '"--host_jvm_args=-Dprop=a b"',
        )
        self.assertEqual(
            bi.quote_bazelrc_arg("--host_jvm_args=-Dprop=a\tb"),
            '"--host_jvm_args=-Dprop=a\tb"',
        )
        self.assertEqual(
            bi.quote_bazelrc_arg("--host_jvm_args=-Dprop=a#b"),
            '"--host_jvm_args=-Dprop=a#b"',
        )

    def test_quotes_and_backslashes_escaped(self) -> None:
        self.assertEqual(
            bi.quote_bazelrc_arg("--host_jvm_args=-Dprop=a\"b\\c'd"),
            '"--host_jvm_args=-Dprop=a\\"b\\\\c\'d"',
        )
        self.assertEqual(
            bi.quote_bazelrc_arg("--host_jvm_args=-Dprop=trailing\\"),
            '"--host_jvm_args=-Dprop=trailing\\\\"',
        )

    def test_newline_raises(self) -> None:
        with self.assertRaises(ValueError):
            bi.quote_bazelrc_arg("--host_jvm_args=-Dprop=a\nb")
        with self.assertRaises(ValueError):
            bi.quote_bazelrc_arg("--host_jvm_args=-Dprop=a\rb")


if __name__ == "__main__":
    unittest.main()
