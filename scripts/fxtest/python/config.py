# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import dataclasses
import os
import shlex

import args


def _is_help_token(token: str) -> bool:
    if token in ("-h", "--help", "--help-advanced") or token.startswith(
        ("--help=", "--help-advanced=")
    ):
        return True
    if token.startswith("-") and not token.startswith("--"):
        cluster = token[1:].partition("=")[0]
        if cluster.startswith("h"):
            return True
        if "h" in cluster:
            before_h = cluster.partition("h")[0]
            return bool(before_h) and all(
                ch in args.ZERO_ARG_SHORT_FLAGS for ch in before_h
            )
    return False


@dataclasses.dataclass
class ConfigFile:
    # The path searched for the config file, if one was searched.
    path: str | None

    # The flags provided by the configuration file, or None if it could not be loaded.
    default_flags: args.Flags | None = None

    # The command line arguments provided in the config file.
    command_line: list[str] = dataclasses.field(default_factory=list)

    def is_loaded(self) -> bool:
        """Determine if a config was loaded.

        Returns:
            bool: True if this config was loaded, False otherwise.
        """
        return self.default_flags is not None


def load_config(path: str | os.PathLike[str] | None = None) -> ConfigFile:
    """Load a set of default flags from a config file.

    Args:
        path (str | os.PathLike[str], optional): If set, load config from this
            path instead of searching HOME.

    Returns:
        ConfigFile: Details on the loaded config, including whether
            it was successfully loaded.
    """
    target_path = os.fspath(path) if path is not None else None
    if not target_path:
        home_dir = os.getenv("HOME")
        if home_dir is None:
            return ConfigFile(target_path)
        target_path = os.path.join(home_dir, ".fxtestrc")

    if not os.path.isfile(target_path):
        return ConfigFile(target_path)

    command_line: list[str] = []
    try:
        with open(target_path, encoding="utf-8-sig") as f:
            for line_num, line in enumerate(f, start=1):
                try:
                    command_line.extend(shlex.split(line, comments=True))
                except ValueError as e:
                    raise argparse.ArgumentError(
                        None,
                        f"Error occurred while parsing line {line_num} in config file {target_path}: {e}",
                    ) from e
    except (OSError, UnicodeDecodeError) as e:
        raise argparse.ArgumentError(
            None,
            f"Error occurred while reading config file {target_path}: {e}",
        ) from e

    options_head = (
        command_line[: command_line.index("--")]
        if "--" in command_line
        else command_line
    )
    if any(_is_help_token(tok) for tok in options_head):
        raise argparse.ArgumentError(
            None,
            f"Error occurred while applying flags from config file {target_path}: help flags are not allowed in config files",
        )

    try:
        defaults = args.parse_args(command_line)
    except argparse.ArgumentError as e:
        raise argparse.ArgumentError(
            None,
            f"Error occurred while applying flags from config file {target_path}: {e.message}",
        ) from e

    return ConfigFile(
        path=target_path, default_flags=defaults, command_line=command_line
    )
