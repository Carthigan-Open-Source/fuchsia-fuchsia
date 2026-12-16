#!/usr/bin/env fuchsia-vendored-python
# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Generates licenses SPDX from GN metadata."""

import dataclasses
import hashlib
import json
import os
import posixpath

from file_access import FileAccess
from gn_label import GnLabel
from spdx_types.spdx_types import (
    SpdxDocument,
    SpdxDocumentBuilder,
    SpdxExtractedLicensingInfo,
    SpdxLicenseExpression,
    SpdxPackage,
)


def _normalize_cipd_prebuilt_root(
    cipd_prebuilt_root: str | None,
) -> str | None:
    """Normalizes a Fuchsia source-root-relative CIPD prebuilt root path.

    Args:
        cipd_prebuilt_root: Optional POSIX path relative to the Fuchsia source
            root (e.g., "out/default/gen" or "out/default/gen/"), optionally
            prefixed with GN's "//" (e.g., "//out/default/gen"). OS absolute
            paths (starting with a single "/") and malformed "///" prefixes are
            not valid.

    Returns:
        Normalized source-root-relative path without a leading "//" or trailing
        "/", or None when `cipd_prebuilt_root` is None, empty, "//", or ".".

    Raises:
        ValueError: If `cipd_prebuilt_root` is an absolute filesystem path,
            starts with "///", or escapes the source root via "..".
    """
    if cipd_prebuilt_root is None:
        return None
    without_gn_prefix = cipd_prebuilt_root.removeprefix("//")
    if without_gn_prefix.startswith("/"):
        raise ValueError(
            "cipd_prebuilt_root must be a source-relative or //-prefixed "
            f"path, got {cipd_prebuilt_root!r}"
        )
    stripped = without_gn_prefix.rstrip("/")
    if not stripped:
        return None
    normalized = posixpath.normpath(stripped)
    if normalized == ".." or normalized.startswith("../"):
        raise ValueError(
            "cipd_prebuilt_root must stay within the source root, "
            f"got {cipd_prebuilt_root!r}"
        )
    if normalized == ".":
        return None
    return normalized


@dataclasses.dataclass(frozen=False)
class SpdxWriter:
    "SPDX json file writer"

    file_access: FileAccess
    builder: SpdxDocumentBuilder
    cipd_prebuilt_root: str | None

    @staticmethod
    def create(
        root_package_name: str,
        file_access: FileAccess,
        cipd_prebuilt_root: str | None = None,
    ) -> SpdxWriter:
        builder = SpdxDocumentBuilder.create(
            root_package_name=root_package_name,
            creators=[f"Tool: {os.path.basename(__file__)}"],
        )
        writer = SpdxWriter(
            file_access=file_access,
            builder=builder,
            cipd_prebuilt_root=_normalize_cipd_prebuilt_root(
                cipd_prebuilt_root
            ),
        )
        return writer

    def _license_cross_ref_url(self, license_label: GnLabel) -> str:
        if license_label.url_str:
            return license_label.url_str
        if self.cipd_prebuilt_root is not None:
            prefix = f"{self.cipd_prebuilt_root}/prebuilt/"
            if license_label.path_str.startswith(prefix):
                canonical_path = license_label.path_str[
                    len(self.cipd_prebuilt_root) + 1 :
                ]
                return GnLabel.from_path(canonical_path).url()
        return license_label.url()

    def add_package_with_licenses(
        self,
        public_package_name: str,
        license_labels: tuple[GnLabel, ...],
        collection_hints: list[str] | None,
    ) -> None:
        license_ids: list[str] = []
        nested_doc_paths: list[GnLabel] = []

        for license_label in license_labels:
            if license_label.is_spdx_json_document():
                nested_doc_paths.append(license_label)
                continue

            license_text = self.file_access.read_text(license_label)

            license = SpdxExtractedLicensingInfo(
                license_id=SpdxExtractedLicensingInfo.content_based_license_id(
                    public_package_name, license_text
                ),
                name=public_package_name,
                extracted_text=license_text,
                cross_refs=[self._license_cross_ref_url(license_label)],
                debug_hint=collection_hints,
            )
            self.builder.add_license(license)

            license_ids.append(license.license_id)

        package = SpdxPackage(
            spdx_id=self.builder.next_package_id(),
            name=public_package_name,
            license_concluded=SpdxLicenseExpression.create(
                " AND ".join(sorted(license_ids))
            )
            if license_ids
            else None,
            debug_hint=collection_hints,
        )
        if not self.builder.has_package(package):
            self.builder.add_package(package)
            self.builder.add_contained_by_root_package_relationship(
                package.spdx_id
            )

        for nested_doc_path in nested_doc_paths:
            nested_doc = SpdxDocument.from_json_dict(
                nested_doc_path.path_str,
                self.file_access.read_json(nested_doc_path),
            )
            self.builder.add_document(parent_package=package, doc=nested_doc)

    def save(self, file_path: str) -> None:
        with open(file_path, "w") as f:
            json.dump(self.builder.build().to_json_dict(), f, indent=4)

    def save_to_string(self) -> str:
        return json.dumps(self.builder.build().to_json_dict(), indent=4)

    def _spdx_package_id(
        self, public_package_name: str, license_labels: tuple[GnLabel, ...]
    ) -> str:
        md5 = hashlib.md5()
        md5.update(public_package_name.strip().encode("utf-8"))
        for ll in license_labels:
            md5.update(str(ll.path_str).encode("utf-8"))
        digest = md5.hexdigest()
        return f"SPDXRef-Package-{digest}"

    def _spdx_license_ref(
        self, public_package_name: str, license_label: GnLabel
    ) -> str:
        md5 = hashlib.md5()
        md5.update(public_package_name.strip().encode("utf-8"))
        md5.update(str(license_label.path_str).encode("utf-8"))
        digest = md5.hexdigest()
        return f"LicenseRef-{digest}"
