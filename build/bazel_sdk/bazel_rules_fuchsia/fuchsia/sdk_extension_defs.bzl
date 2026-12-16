# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Internal definitions for extending Fuchsia SDK rules in google3.

This file should be limited to providers and rule helper functions for
performance reasons (see go/widely-loaded-bzl-files)."""

load("@fuchsia_rules_common//packages:providers.bzl", _FuchsiaPackageInfo = "FuchsiaPackageInfo")
load(
    "//fuchsia/private:providers.bzl",
    _FuchsiaComponentManifestShardCollectionInfo = "FuchsiaComponentManifestShardCollectionInfo",
    _FuchsiaComponentManifestShardInfo = "FuchsiaComponentManifestShardInfo",
    _FuchsiaFidlLibraryInfo = "FuchsiaFidlLibraryInfo",
    _FuchsiaUnstrippedBinaryInfo = "FuchsiaUnstrippedBinaryInfo",
)

# fuchsia_rules_common/packages/providers.bzl
FuchsiaPackageInfo = _FuchsiaPackageInfo

# bazel_rules_fuchsia/fuchsia/private/providers.bzl
FuchsiaComponentManifestShardCollectionInfo = _FuchsiaComponentManifestShardCollectionInfo
FuchsiaComponentManifestShardInfo = _FuchsiaComponentManifestShardInfo
FuchsiaFidlLibraryInfo = _FuchsiaFidlLibraryInfo
FuchsiaUnstrippedBinaryInfo = _FuchsiaUnstrippedBinaryInfo
