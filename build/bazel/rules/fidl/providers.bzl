# Copyright 2021 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Providers shared by FIDL Bazel rules."""

visibility([
    "//build/bazel/rules/fidl",
    "//build/vx",
])

FidlLibraryInfo = provider(
    "Contains information about a FIDL library",
    fields = {
        "name": "Name of the FIDL library",
        "ir": "The compiled `.fidl.json` intermediate representation `File`.",
        "dep_irs": "Depset of transitive dependency `.fidl.json` IR `File`s.",
        "srcs_depset": "Depset of FIDL source files.",
        "libraries_file": "Path to the .libraries file, in which each line contains a library's source files separated by spaces.",
    },
)
