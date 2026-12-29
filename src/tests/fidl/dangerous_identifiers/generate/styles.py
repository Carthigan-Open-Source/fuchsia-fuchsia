# Copyright 2020 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

__all__ = ["STYLES"]

from collections.abc import Callable

from common import Style

# Define ways that identifiers may be rendered
STYLES: list[Style] = []


def style(func: Callable[[list[str]], str]):
    STYLES.append(Style(func.__name__, (func,)))


@style
def lower(ident: list[str]) -> str:
    return "_".join(w.lower() for w in ident)


@style
def upper(ident: list[str]) -> str:
    return "_".join(w.upper() for w in ident)


@style
def camel(ident: list[str]) -> str:
    return "".join(w.capitalize() for w in ident)
