# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import os
import tempfile
import unittest

import environment
import package_repository
from parameterized import parameterized


def _make_exec_env(
    fuchsia_dir: str, repo_file: str | None
) -> environment.ExecutionEnvironment:
    return environment.ExecutionEnvironment(
        fuchsia_dir=fuchsia_dir,
        out_dir=fuchsia_dir,
        test_json_file="",
        disabled_ctf_tests_file="",
        package_repositories_file=repo_file,
    )


class TestPackageRepository(unittest.TestCase):
    def setUp(self) -> None:
        self.addCleanup(
            package_repository.PackageRepository.from_env_cached.cache_clear
        )

    @parameterized.expand(
        [
            (
                "standard_url",
                "fuchsia-pkg://fuchsia.com/my-pkg#meta/my-component.cm",
                "my-pkg",
            ),
            (
                "custom_domain",
                "fuchsia-pkg://custom-repo.org/custom-pkg#meta/test.cm",
                "custom-pkg",
            ),
            (
                "dotted_package_and_nested_component",
                "fuchsia-pkg://fuchsia.com/my.pkg.name#meta/sub/my.comp.cm",
                "my.pkg.name",
            ),
            (
                "variant_zero",
                "fuchsia-pkg://fuchsia.com/my.pkg/0#meta/test.cm",
                "my.pkg",
            ),
            (
                "pre_existing_hash",
                "fuchsia-pkg://fuchsia.com/my.pkg?hash=oldhash#meta/test.cm",
                "my.pkg",
            ),
            (
                "variant_and_hash",
                "fuchsia-pkg://fuchsia.com/my.pkg/0?hash=oldhash#meta/test.cm",
                "my.pkg",
            ),
            (
                "package_only_url",
                "fuchsia-pkg://fuchsia.com/my.pkg",
                "my.pkg",
            ),
            ("invalid_scheme", "http://fuchsia.com/my-pkg#meta/test.cm", None),
            ("empty_package", "fuchsia-pkg://fuchsia.com/#meta/test.cm", None),
            (
                "multi_slash_path",
                "fuchsia-pkg://fuchsia.com/a/b/c#meta/test.cm",
                None,
            ),
            ("plain_string", "foo_test", None),
            ("dot_package", "fuchsia-pkg://fuchsia.com/.#meta/test.cm", None),
            (
                "dotdot_package",
                "fuchsia-pkg://fuchsia.com/..#meta/test.cm",
                None,
            ),
            (
                "dotdot_variant",
                "fuchsia-pkg://fuchsia.com/my.pkg/..#meta/test.cm",
                None,
            ),
            (
                "whitespace_in_resource",
                "fuchsia-pkg://fuchsia.com/my.pkg#meta/my comp.cm",
                None,
            ),
            (
                "trailing_newline_pkg_only",
                "fuchsia-pkg://fuchsia.com/my.pkg\n",
                None,
            ),
            (
                "trailing_newline_with_fragment",
                "fuchsia-pkg://fuchsia.com/my.pkg#meta/test.cm\n",
                None,
            ),
            (
                "query_after_fragment",
                "fuchsia-pkg://fuchsia.com/my.pkg#meta/test.cm?hash=1234",
                None,
            ),
        ]
    )
    def test_extract_package_name_from_url(
        self, _name: str, url: str, expected: str | None
    ) -> None:
        self.assertEqual(
            package_repository.extract_package_name_from_url(url), expected
        )

    @parameterized.expand(
        [
            (
                "custom_domain",
                "fuchsia-pkg://custom-domain.com/my-pkg#meta/test.cm",
                "fuchsia-pkg://custom-domain.com/my-pkg?hash=12345#meta/test.cm",
            ),
            (
                "dotted_pkg_and_nested_cm",
                "fuchsia-pkg://fuchsia.com/my.pkg.name#meta/sub/my.comp.cm",
                "fuchsia-pkg://fuchsia.com/my.pkg.name?hash=67890#meta/sub/my.comp.cm",
            ),
            (
                "variant_zero",
                "fuchsia-pkg://fuchsia.com/my.pkg.name/0#meta/test.cm",
                "fuchsia-pkg://fuchsia.com/my.pkg.name/0?hash=67890#meta/test.cm",
            ),
            (
                "replaces_existing_hash_without_duplicating",
                "fuchsia-pkg://fuchsia.com/my-pkg?hash=oldhash#meta/test.cm",
                "fuchsia-pkg://fuchsia.com/my-pkg?hash=12345#meta/test.cm",
            ),
            (
                "variant_and_existing_hash",
                "fuchsia-pkg://fuchsia.com/my.pkg.name/0?hash=oldhash#meta/sub/my.comp.cm",
                "fuchsia-pkg://fuchsia.com/my.pkg.name/0?hash=67890#meta/sub/my.comp.cm",
            ),
        ]
    )
    def test_resolve_component_url(
        self, _name: str, input_url: str, expected_url: str
    ) -> None:
        repo = package_repository.PackageRepository(
            {"my-pkg": "12345", "my.pkg.name": "67890"}
        )
        self.assertEqual(repo.resolve_component_url(input_url), expected_url)

    def test_resolve_component_url_errors(self) -> None:
        repo = package_repository.PackageRepository({"my-pkg": "12345"})
        for bad_url in (
            "foo_test",
            "fuchsia-pkg://fuchsia.com/my-pkg",
            "fuchsia-pkg://fuchsia.com/..#meta/test.cm",
            "fuchsia-pkg://fuchsia.com/my-pkg#meta/my comp.cm",
            "fuchsia-pkg://fuchsia.com/my-pkg#meta/test.cm\n",
            "fuchsia-pkg://fuchsia.com/my-pkg#meta/test.cm?hash=1234",
        ):
            with self.subTest(bad_url=bad_url):
                with self.assertRaisesRegex(
                    package_repository.PackageRepositoryError,
                    r"Failed to parse package name for Merkle root matching:",
                ):
                    repo.resolve_component_url(bad_url)

        with self.assertRaisesRegex(
            package_repository.PackageRepositoryError,
            r"Could not find a Merkle hash for this test:",
        ):
            repo.resolve_component_url(
                "fuchsia-pkg://fuchsia.com/missing-pkg#meta/test.cm"
            )

    def test_from_env_resilience_and_caching(self) -> None:
        """Test multi-slash target keys, incomplete custom dicts, caching, and error paths."""
        with tempfile.TemporaryDirectory() as td:
            repo_file = os.path.join(td, "package-repositories.json")
            targets_file = os.path.join(td, "targets.json")

            with open(repo_file, "w") as f:
                json.dump([{"targets": "targets.json"}], f)

            with open(targets_file, "w") as f:
                json.dump(
                    {
                        "signed": {
                            "targets": {
                                "multi/part/target/0": {
                                    "custom": {"merkle": "abc123merkle"}
                                },
                                "empty_custom/0": {"custom": {}},
                                "null_custom/0": {"custom": None},
                                "no_custom/0": {},
                            }
                        }
                    },
                    f,
                )

            exec_env = _make_exec_env(td, repo_file)
            repo = package_repository.PackageRepository.from_env_cached(
                exec_env
            )
            self.assertIs(
                repo,
                package_repository.PackageRepository.from_env_cached(exec_env),
            )
            self.assertEqual(repo.name_to_merkle, {"multi": "abc123merkle"})

            with self.assertRaisesRegex(
                package_repository.PackageRepositoryError,
                r"^No package-repositories\.json file",
            ):
                package_repository.PackageRepository.from_env(
                    _make_exec_env(td, None)
                )

            empty_repo_file = os.path.join(td, "empty-repos.json")
            with open(empty_repo_file, "w") as f:
                json.dump([], f)
            with self.assertRaisesRegex(
                package_repository.PackageRepositoryError,
                r"^Error loading package repository:",
            ):
                package_repository.PackageRepository.from_env(
                    _make_exec_env(td, empty_repo_file)
                )

            for raw_bad_targets in (
                '{"signed": {"targets": null}}',
                '{"signed": {"targets": []}}',
                '{"signed": {"targets": "bad"}}',
                '{"signed": null}',
            ):
                with self.subTest(raw_bad_targets=raw_bad_targets):
                    with open(targets_file, "w") as f:
                        f.write(raw_bad_targets)
                    with self.assertRaisesRegex(
                        package_repository.PackageRepositoryError,
                        r"^Error loading package repository:",
                    ):
                        package_repository.PackageRepository.from_env(exec_env)


if __name__ == "__main__":
    unittest.main()
