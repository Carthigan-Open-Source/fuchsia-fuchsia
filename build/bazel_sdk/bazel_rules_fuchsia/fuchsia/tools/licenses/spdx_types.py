# Copyright 2022 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Classes for using an SPDX document (re-exported from @fuchsia_rules_common)."""

from licenses.tools.spdx_types import (
    SpdxDocument,
    SpdxDocumentBuilder,
    SpdxExtractedLicensingInfo,
    SpdxIdReplacer,
    SpdxIndex,
    SpdxLicenseExpression,
    SpdxPackage,
    SpdxPackageIdFactory,
    SpdxRelationship,
)

__all__ = [
    "SpdxDocument",
    "SpdxDocumentBuilder",
    "SpdxExtractedLicensingInfo",
    "SpdxIdReplacer",
    "SpdxIndex",
    "SpdxLicenseExpression",
    "SpdxPackage",
    "SpdxPackageIdFactory",
    "SpdxRelationship",
]
