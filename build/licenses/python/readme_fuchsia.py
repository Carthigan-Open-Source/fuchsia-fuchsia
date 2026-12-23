#!/usr/bin/env fuchsia-vendored-python
# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import dataclasses
import logging
import posixpath
import re
from typing import ClassVar

from file_access import FileAccess
from gn_label import GnLabel

_DIVIDER_RE = re.compile(
    r"(?m)^[ \t]*-------------------- DEPENDENCY DIVIDER --------------------[ \t]*$"
)
_MULTILINE_DIRECTIVES = frozenset(
    {"DESCRIPTION", "LOCAL MODIFICATIONS", "MODIFICATIONS", "DEPRECATED"}
)
_HANDLED_DIRECTIVES = _MULTILINE_DIRECTIVES | frozenset(
    {"NAME", "FIRST PARTY", "LOCATION", "LICENSE FILE", "GENERATED NOTICE FILE"}
)


def _resolve_location(base: GnLabel, loc: str) -> GnLabel:
    norm = posixpath.normpath(loc) if loc else ""
    return base if norm in ("", ".") else base.create_child_from_str(norm)


@dataclasses.dataclass
class Readme:
    readme_label: GnLabel
    package_name: str | None
    license_files: tuple[GnLabel, ...]
    first_party: bool = False

    @staticmethod
    def from_text(
        readme_label: GnLabel,
        applicable_target: GnLabel,
        file_text: str,
        file_access: FileAccess | None = None,
    ) -> Readme:
        package_name: str | None = None
        first_party = False
        license_files: list[GnLabel] = []
        base_notice_dir = (
            readme_label.parent_label()
            if readme_label.has_parent_label()
            else readme_label
        )
        for idx, block_text in enumerate(_DIVIDER_RE.split(file_text)):
            loc = ""
            entries: list[tuple[str, str]] = []
            notices: list[str] = []
            in_multiline = False
            can_attach_url = False
            for line in block_text.splitlines():
                if in_multiline:
                    if not line.strip() or line[0] in " \t" or ":" not in line:
                        continue
                    if (
                        line.split(":", 1)[0].strip().upper()
                        not in _HANDLED_DIRECTIVES
                    ):
                        continue
                    in_multiline = False
                if ":" not in line:
                    continue
                raw_key, raw_val = line.split(":", 1)
                key, val = raw_key.strip().upper(), raw_val.strip()
                if key in _MULTILINE_DIRECTIVES:
                    can_attach_url, in_multiline = False, True
                    continue
                if not val:
                    continue
                if key == "NAME" and idx == 0:
                    package_name = val
                elif key == "FIRST PARTY" and idx == 0:
                    first_party = val.lower() == "yes"
                elif key == "LOCATION":
                    loc = val
                elif key == "LICENSE FILE":
                    items = [p.strip() for p in val.split(",") if p.strip()]
                    entries.extend((item, "") for item in items)
                    can_attach_url = bool(items)
                elif key == "LICENSE FILE URL" and can_attach_url:
                    entries[-1] = (entries[-1][0], val)
                elif key == "GENERATED NOTICE FILE":
                    can_attach_url = False
                    notices.extend(
                        p for s in val.split(",") if (p := s.strip())
                    )

            target = (
                applicable_target
                if idx == 0
                else _resolve_location(applicable_target, loc)
            )
            license_files.extend(
                target.create_child_from_str(p, url=u) for p, u in entries
            )
            if notices:
                sub = _resolve_location(base_notice_dir, loc)
                use_sub = (
                    idx > 0
                    and sub != base_notice_dir
                    and (
                        file_access is None or file_access.directory_exists(sub)
                    )
                )
                notice_dir = sub if use_sub else base_notice_dir
                license_files.extend(
                    notice_dir.create_child_from_str(p) for p in notices
                )

        return Readme(
            readme_label, package_name, tuple(license_files), first_party
        )


@dataclasses.dataclass
class ReadmesDB:
    file_access: FileAccess
    cache: dict[GnLabel, Readme | None] = dataclasses.field(
        default_factory=dict
    )
    _vendor_readme_roots_cache: tuple[str, ...] | None = dataclasses.field(
        default=None, init=False, repr=False
    )

    _barrier_dir_names: ClassVar[set[str]] = set(
        [
            "third_party",
            "thirdparty",
            "prebuilt",
            "prebuilts",
            # "contrib", TODO(134885): Also add contrib as a boundary name.
        ]
    )

    def _vendor_readme_roots(self) -> tuple[str, ...]:
        if self._vendor_readme_roots_cache is None:
            self._vendor_readme_roots_cache = tuple(
                root
                for v in self.file_access.list_subdirectories(
                    GnLabel.from_path("vendor")
                )
                if self.file_access.directory_exists(
                    GnLabel.from_path(
                        root := f"vendor/{v}/tools/check-licenses/assets/readmes"
                    )
                )
            )
        return self._vendor_readme_roots_cache

    def find_readme_for_label(self, target_label: GnLabel) -> Readme | None:
        GnLabel.check_type(target_label)

        logging.debug("Finding readme for %s", target_label)
        if target_label.toolchain:
            target_label = target_label.without_toolchain()
        if target_label.is_local_name:
            target_label = target_label.parent_label()
        assert not target_label.is_local_name

        value = self.cache.get(target_label, False)
        if value != False:
            logging.debug("Found %s in cache", value)
            assert not isinstance(value, bool)  # quiet mypy false positive.
            return value

        if target_label.path_str:
            readme_fuchsia_suffix = f"{target_label.path_str}/README.fuchsia"
        else:
            readme_fuchsia_suffix = "README.fuchsia"

        potential_readme_files = [
            *(
                f"{root}/{readme_fuchsia_suffix}"
                for root in self._vendor_readme_roots()
            ),
            f"tools/check-licenses/assets/readmes/{readme_fuchsia_suffix}",
            readme_fuchsia_suffix,
        ]
        for readme_source_path in potential_readme_files:
            readme_label = GnLabel.from_path(readme_source_path)

            if self.file_access.file_exists(readme_label):
                readme = Readme.from_text(
                    readme_label,
                    applicable_target=target_label,
                    file_text=self.file_access.read_text(readme_label),
                    file_access=self.file_access,
                )
                logging.debug(
                    "%s found with name=%s files=%s",
                    readme_label,
                    readme.package_name,
                    readme.license_files,
                )
                self.cache[target_label] = readme
                return readme

            logging.debug("%s does not exist", readme_label)

        if target_label.name in ReadmesDB._barrier_dir_names:
            logging.debug("%s is a barrier path", target_label)
            self.cache[target_label] = None
            return None

        if target_label.has_parent_label():
            parent = target_label.parent_label()
            logging.debug(
                "Trying with parent of %s: %s...", target_label, parent
            )

            parent_result = self.find_readme_for_label(parent)
            logging.debug(
                "Parent of %s readme is %s", target_label, parent_result
            )
            self.cache[target_label] = parent_result
            return parent_result

        logging.debug("No readme found for %s", target_label)
        self.cache[target_label] = None
        return None
