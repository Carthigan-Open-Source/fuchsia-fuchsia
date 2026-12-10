# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import functools
import json
import os
import re
from collections.abc import Mapping
from typing import Self

import environment

MERKLE_ERROR_HELP_SUFFIX = "\nTry running fx build."

_FUCHSIA_PKG_URL_RE = re.compile(
    r"^(?P<prefix>fuchsia-pkg://[^/?#\s]+/"
    r"(?P<name>(?!(?:\.|\.\.)(?:[/?#]|\Z))[A-Za-z0-9._-]+)"
    r"(?:/(?!(?:\.|\.\.)(?:[/?#]|\Z))[A-Za-z0-9._-]+)?)"
    r"(?:\?[^#?\s]*)?"
    r"(?:#(?P<resource>[^#?\s]+))?\Z"
)


def extract_package_name_from_url(url: str) -> str | None:
    """Given a fuchsia-pkg URL, extract and return the package name.

    Example:
      fuchsia-pkg://fuchsia.com/my-package#meta/my-component.cm -> my-package

    Args:
        url: A fuchsia-pkg:// URL.

    Returns:
        str | None: The package name from the URL, or None if parsing failed.
    """
    if (match := _FUCHSIA_PKG_URL_RE.match(url)) is not None:
        return match.group("name")
    return None


class PackageRepositoryError(Exception):
    """Raised when there was an issue processing the package repository."""


class PackageRepository:
    """Wrapper for package repository data created during the build process."""

    def __init__(self, name_to_merkle: dict[str, str]) -> None:
        """Create a representation of a package directory.

        Args:
            name_to_merkle: Mapping of package name to merkle hash.
        """
        self.name_to_merkle: dict[str, str] = name_to_merkle

    @classmethod
    def from_env(cls, exec_env: environment.ExecutionEnvironment) -> Self:
        """Create a package repository wrapper from an environment.

        Args:
            exec_env: Environment to load from.

        Raises:
            PackageRepositoryError: If there was an issue loading the package repository information.
        """
        if exec_env.package_repositories_file is None:
            raise PackageRepositoryError(
                "No package-repositories.json file was found for the build."
            )

        try:
            with open(exec_env.package_repositories_file) as f:
                repos = json.load(f)
            if (
                not isinstance(repos, list)
                or not repos
                or not isinstance(repos[0], Mapping)
                or not isinstance(repos[0].get("targets"), str)
            ):
                raise ValueError("Invalid package-repositories.json structure.")
            targets_path = os.path.join(
                os.path.dirname(exec_env.package_repositories_file),
                repos[0]["targets"],
            )

            with open(targets_path) as f:
                entries = json.load(f)

            if (
                not isinstance(entries, Mapping)
                or not isinstance(signed := entries.get("signed"), Mapping)
                or not isinstance(targets := signed.get("targets"), Mapping)
            ):
                raise ValueError("Invalid targets.json structure.")

            name_to_merkle: dict[str, str] = {}
            for key, value in targets.items():
                if not isinstance(key, str):
                    continue
                custom = (
                    value.get("custom") if isinstance(value, Mapping) else None
                )
                merkle = (
                    custom.get("merkle")
                    if isinstance(custom, Mapping)
                    else None
                )
                name, _, _ = key.partition("/")
                if name and isinstance(merkle, str) and merkle:
                    name_to_merkle[name] = merkle

            return cls(name_to_merkle)
        except (
            OSError,
            json.JSONDecodeError,
            KeyError,
            IndexError,
            TypeError,
            ValueError,
        ) as e:
            raise PackageRepositoryError(
                f"Error loading package repository: {e}"
            ) from e

    @classmethod
    @functools.lru_cache()
    def from_env_cached(
        cls, exec_env: environment.ExecutionEnvironment
    ) -> Self:
        """Create a package repository wrapper from an environment, reusing previous results if present.

        Args:
            exec_env: Environment to load from.

        Raises:
            PackageRepositoryError: If there was an issue loading the package repository information.
        """
        return cls.from_env(exec_env)

    def resolve_component_url(self, component_url: str) -> str:
        """Resolve a component URL to include its Merkle hash.

        Args:
            component_url: The component URL.

        Returns:
            str: The component URL with ?hash=<merkle> inserted.

        Raises:
            PackageRepositoryError: If parsing fails or the Merkle hash is missing.
        """
        match = _FUCHSIA_PKG_URL_RE.match(component_url)
        if match is None or match.group("resource") is None:
            raise PackageRepositoryError(
                f"Failed to parse package name for Merkle root matching: {component_url} "
                f"{MERKLE_ERROR_HELP_SUFFIX}"
            )
        name = match.group("name")
        if name not in self.name_to_merkle:
            raise PackageRepositoryError(
                f"Could not find a Merkle hash for this test: {component_url} "
                f"{MERKLE_ERROR_HELP_SUFFIX}"
            )
        return (
            f"{match.group('prefix')}?hash={self.name_to_merkle[name]}"
            f"#{match.group('resource')}"
        )
