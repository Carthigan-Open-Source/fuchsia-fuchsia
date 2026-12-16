#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Probes `rustc --version` and emits parsed version metadata as JSON for GN."""

import argparse
import dataclasses
import json
import os
import subprocess
import sys
from collections.abc import Mapping, Sequence

_MAX_U16 = 0xFFFF


@dataclasses.dataclass(frozen=True)
class RustcVersion:
    description: str
    minor: int
    patch: int
    channel: str
    nightly_year: int | None
    nightly_month: int | None
    nightly_day: int | None

    def version_expr_lines(self) -> Sequence[str]:
        """Formats a `rustversion` `version.expr` literal matching upstream `build/rustc.rs`."""
        channel_lines: Sequence[str]
        if self.channel == "stable":
            channel_lines = ("    channel: crate::version::Channel::Stable,",)
        elif self.channel == "beta":
            channel_lines = ("    channel: crate::version::Channel::Beta,",)
        elif self.channel == "dev":
            channel_lines = ("    channel: crate::version::Channel::Dev,",)
        elif self.channel == "nightly":
            assert self.nightly_year is not None
            assert self.nightly_month is not None
            assert self.nightly_day is not None
            channel_lines = (
                "    channel: crate::version::Channel::Nightly(",
                "        crate::date::Date {",
                f"            year: {self.nightly_year},",
                f"            month: {self.nightly_month},",
                f"            day: {self.nightly_day},",
                "        },",
                "    ),",
            )
        else:
            raise ValueError(f"Unsupported rustc channel: {self.channel!r}")

        return (
            "crate::version::Version {",
            f"    minor: {self.minor},",
            f"    patch: {self.patch},",
            *channel_lines,
            "}",
        )

    def to_json_dict(self) -> Mapping[str, str | int | Sequence[str]]:
        if self.channel == "nightly":
            assert self.nightly_year is not None
            assert self.nightly_month is not None
            assert self.nightly_day is not None
            return {
                "description": self.description,
                "minor": self.minor,
                "patch": self.patch,
                "channel": self.channel,
                "nightly_year": self.nightly_year,
                "nightly_month": self.nightly_month,
                "nightly_day": self.nightly_day,
                "version_expr_lines": self.version_expr_lines(),
            }
        return {
            "description": self.description,
            "minor": self.minor,
            "patch": self.patch,
            "channel": self.channel,
            "version_expr_lines": self.version_expr_lines(),
        }


def _parse_uint(token: str, min_value: int, max_value: int) -> int:
    if not token.isascii() or not token.isdigit():
        raise ValueError(f"Invalid integer token: {token!r}")
    value = int(token)
    if not (min_value <= value <= max_value):
        raise ValueError(
            f"Integer {value} out of range [{min_value}, {max_value}]"
        )
    return value


def parse_rustc_version(version_output: str) -> RustcVersion:
    """Parses the output of `rustc --version`.

    Matches the parsing rules of upstream `rustversion/build/rustc.rs`.

    Args:
        version_output: Full stdout emitted by `rustc --version`.

    Returns:
        Structured `RustcVersion` fields.
    """
    lines = version_output.splitlines()
    last_line = lines[-1].strip() if lines else version_output.strip()
    words = iter(last_line.split(" "))

    if next(words, None) != "rustc":
        raise ValueError(
            f"Unexpected output from `rustc --version`: {version_output!r}"
        )

    version_and_channel = next(words, None)
    if version_and_channel is None:
        raise ValueError(
            f"Missing version in `rustc --version`: {version_output!r}"
        )

    version_parts = version_and_channel.split("-")
    version_str = version_parts[0]
    raw_channel = version_parts[1] if len(version_parts) > 1 else None

    digits = version_str.split(".")
    if len(digits) not in (2, 3) or digits[0] != "1":
        raise ValueError(
            f"Unsupported rustc version in `rustc --version`: {version_output!r}"
        )

    minor = _parse_uint(digits[1], 0, _MAX_U16)
    patch = _parse_uint(digits[2], 0, _MAX_U16) if len(digits) == 3 else 0

    nightly_year: int | None
    nightly_month: int | None
    nightly_day: int | None

    if raw_channel is None:
        channel = "stable"
        nightly_year = None
        nightly_month = None
        nightly_day = None
    elif raw_channel == "dev":
        channel = "dev"
        nightly_year = None
        nightly_month = None
        nightly_day = None
    elif raw_channel.startswith("beta"):
        channel = "beta"
        nightly_year = None
        nightly_month = None
        nightly_day = None
    elif raw_channel == "nightly":
        hash_token = next(words, None)
        if hash_token is None:
            channel = "dev"
            nightly_year = None
            nightly_month = None
            nightly_day = None
        elif hash_token.startswith("("):
            date_token = next(words, None)
            if date_token is None and hash_token.endswith(")"):
                channel = "dev"
                nightly_year = None
                nightly_month = None
                nightly_day = None
            elif date_token is not None and date_token.endswith(")"):
                date_parts = date_token[:-1].split("-")
                if len(date_parts) != 3:
                    raise ValueError(
                        f"Invalid nightly date in `rustc --version`: {version_output!r}"
                    )
                nightly_year = _parse_uint(date_parts[0], 0, _MAX_U16)
                nightly_month = _parse_uint(date_parts[1], 1, 12)
                nightly_day = _parse_uint(date_parts[2], 1, 31)
                channel = "nightly"
            else:
                raise ValueError(
                    f"Unexpected nightly metadata in `rustc --version`: {version_output!r}"
                )
        else:
            raise ValueError(
                f"Unexpected nightly commit hash in `rustc --version`: {version_output!r}"
            )
    else:
        raise ValueError(
            f"Unknown rustc channel {raw_channel!r} in `rustc --version`: {version_output!r}"
        )

    return RustcVersion(
        description=last_line,
        minor=minor,
        patch=patch,
        channel=channel,
        nightly_year=nightly_year,
        nightly_month=nightly_month,
        nightly_day=nightly_day,
    )


def get_rustc_version(rustc_path: str) -> RustcVersion:
    """Runs `<rustc_path> --version` and returns parsed version metadata."""
    try:
        completed = subprocess.run(
            (rustc_path, "--version"),
            check=True,
            capture_output=True,
            text=True,
            env=os.environ | {"RUSTVERSION": "1"},
        )
    except subprocess.CalledProcessError as err:
        detail = (err.stderr or err.stdout or "").strip()
        raise RuntimeError(
            f"`{rustc_path} --version` failed (exit {err.returncode}): {detail}"
        ) from err
    return parse_rustc_version(completed.stdout)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--rustc",
        required=True,
        help="Path to the rustc binary to query.",
    )
    parsed_args = parser.parse_args(argv)
    rustc_version = get_rustc_version(parsed_args.rustc)
    print(json.dumps(rustc_version.to_json_dict()))
    return 0


if __name__ == "__main__":
    sys.exit(main())
