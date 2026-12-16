# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Transport-agnostic OpenThread CLI response parsers."""

from __future__ import annotations

import enum
import ipaddress
import re
from typing import TypeVar

from honeydew.affordances.connectivity.thread import errors, types

_ERROR_LINE_RE = re.compile(r"^Error\s+\d+\s*:.*|^Error:.*")
_StrEnumT = TypeVar("_StrEnumT", bound=enum.StrEnum)


# Black in python_format does not yet parse PEP 695 type parameter lists.
def _parse_str_enum(  # noqa: UP047
    command: str,
    raw_output: str,
    enum_cls: type[_StrEnumT],
    label: str,
) -> _StrEnumT:
    lines = parse_response(command, raw_output)
    if not lines:
        raise errors.HoneydewThreadError(
            f"Empty response for '{command}': {raw_output!r}"
        )
    value_str = lines[-1].strip().lower()
    try:
        return enum_cls(value_str)
    except ValueError as err:
        raise errors.HoneydewThreadError(
            f"Unknown {label} '{value_str}' from '{command}'"
        ) from err


def _parse_optional_ipv6_prefix(
    command: str, value: str
) -> ipaddress.IPv6Network | None:
    if not value or value.lower() == "none":
        return None
    token = value.split()[0]
    try:
        network = ipaddress.IPv6Network(token, strict=True)
    except ValueError as err:
        raise errors.HoneydewThreadError(
            f"Invalid IPv6 prefix '{token}' from '{command}'"
        ) from err
    if network.prefixlen == 0:
        return None
    return network


def parse_response(command: str, raw_output: str) -> list[str]:
    """Validates an OpenThread CLI response, strips prompts/Done, and returns lines."""
    normalized = raw_output.replace("\r\n", "\n").replace("\r", "\n")
    raw_lines = [line.rstrip() for line in normalized.split("\n")]

    cleaned_lines: list[str] = []
    cmd_stripped = command.strip()

    for idx, line in enumerate(raw_lines):
        stripped = line.strip()
        if not stripped or stripped == ">":
            continue

        if idx == 0 and stripped.startswith(">"):
            after_prompt = stripped.lstrip(">").strip()
            if not after_prompt or after_prompt == cmd_stripped:
                continue
            line = after_prompt
            stripped = after_prompt
        elif idx == 0 and stripped == cmd_stripped:
            continue

        if _ERROR_LINE_RE.match(stripped):
            raise errors.ThreadCommandError(command, stripped)

        if stripped == "Done":
            break

        cleaned_lines.append(line)

    return cleaned_lines


def parse_role(command: str, raw_output: str) -> types.ThreadRole:
    """Parses `state` output into a `ThreadRole`."""
    return _parse_str_enum(command, raw_output, types.ThreadRole, "Thread role")


def parse_border_routing_state(
    command: str, raw_output: str
) -> types.BorderRoutingState:
    """Parses `br state` output into a `BorderRoutingState`."""
    return _parse_str_enum(
        command,
        raw_output,
        types.BorderRoutingState,
        "border routing state",
    )


def parse_br_prefixes(
    command: str, raw_output: str
) -> types.BorderRoutingPrefixes:
    """Parses `br omrprefix`, `br onlinkprefix`, or `br nat64prefix` output."""
    lines = parse_response(command, raw_output)
    local: ipaddress.IPv6Network | None = None
    favored: ipaddress.IPv6Network | None = None
    for line in lines:
        text = line.strip()
        lower = text.lower()
        if lower.startswith("local:"):
            local = _parse_optional_ipv6_prefix(
                command, text.split(":", 1)[1].strip()
            )
        elif lower.startswith("favored:"):
            favored = _parse_optional_ipv6_prefix(
                command, text.split(":", 1)[1].strip()
            )
        else:
            raise errors.HoneydewThreadError(
                f"Unexpected border routing prefix line '{text}' from '{command}'"
            )
    return types.BorderRoutingPrefixes(local=local, favored=favored)
