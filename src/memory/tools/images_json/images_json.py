# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import itertools
import json
from collections.abc import Iterable, Iterator
from dataclasses import dataclass
from pathlib import Path

from dataclasses_json_lite import Undefined, dataclass_json


@dataclass_json(undefined=Undefined.RAISE)
@dataclass
class Blob:
    merkle: str
    path: str
    used_space_in_blobfs: int


@dataclass_json(undefined=Undefined.RAISE)
@dataclass
class Package:
    name: str
    manifest: str
    blobs: list[Blob]


@dataclass_json(undefined=Undefined.RAISE)
@dataclass
class Packages:
    base: list[Package]
    cache: list[Package]


@dataclass_json(undefined=Undefined.RAISE)
@dataclass
class Contents:
    packages: Packages
    maximum_contents_size: int


@dataclass_json(undefined=Undefined.RAISE)
@dataclass
class Image:
    type: str
    name: str
    path: str
    contents: Contents | None = None
    signed: bool | None = None


def all_blobs(images: Iterable[Image]) -> Iterator[Blob]:
    """Iterates on all blobs of the specified image."""
    for image in images:
        contents = image.contents
        if contents:
            for package in itertools.chain(
                contents.packages.base, contents.packages.cache
            ):
                yield from package.blobs


def parse(path: Path) -> list[Image]:
    """Parses `images.json`."""
    with open(path) as f:
        return [
            # `from_dict` is added by `@dataclass_json` at runtime.
            Image.from_dict(image_data)  # pyrefly: ignore[missing-attribute]
            for image_data in json.load(f)
        ]
