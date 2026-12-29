# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Repository rule to expose //third_party/cobalt C++ targets to Bazel."""

visibility(["//", "//build/bazel"])

_COBALT_PUBLIC_HEADERS = [
    "src/lib/client/cpp/buckets_config.h",
    "src/lib/util/datetime_util.h",
    "src/public/lib/clock_interfaces.h",
    "src/public/lib/http_client.h",
    "src/public/lib/report_spec.h",
    "src/public/lib/status.h",
    "src/public/lib/status_codes.h",
    "src/public/lib/statusor/status_macros.h",
    "src/public/lib/statusor/statusor.h",
    "src/public/lib/statusor/statusor_internals.h",
]

_COBALT_FILES = _COBALT_PUBLIC_HEADERS + [
    "src/lib/client/cpp/buckets_config.cc",
    "src/lib/util/datetime_util.cc",
    "src/logging.h",
    "src/public/lib/compat/clock.h",
    "src/public/lib/status.cc",
    "src/public/lib/status_codes.cc",
    "src/public/lib/statusor/status_macros.cc",
    "src/public/lib/statusor/statusor.cc",
    "src/registry/cobalt_registry.proto",
    "src/registry/metric_definition.proto",
    "src/registry/project.proto",
    "src/registry/report_definition.proto",
    "src/registry/window_size.proto",
]

def _cobalt_repository_impl(repo_ctx):
    workspace_dir = str(repo_ctx.workspace_root)
    cobalt_dir = "%s/third_party/cobalt" % workspace_dir

    for rel_path in _COBALT_FILES:
        repo_ctx.symlink("%s/%s" % (cobalt_dir, rel_path), rel_path)

    # Also expose headers under third_party/cobalt/... so in-tree consumers
    # can `#include "third_party/cobalt/src/..."`.
    for rel_path in _COBALT_PUBLIC_HEADERS:
        repo_ctx.symlink(
            "%s/%s" % (cobalt_dir, rel_path),
            "third_party/cobalt/%s" % rel_path,
        )

    repo_ctx.symlink(
        repo_ctx.path(Label("@//build/bazel/rules/cobalt:third-party-cobalt.BUILD.bazel")),
        "BUILD.bazel",
    )

cobalt_repository = repository_rule(
    implementation = _cobalt_repository_impl,
    doc = "Creates the @cobalt repository exposing //third_party/cobalt C++ and proto targets.",
)
