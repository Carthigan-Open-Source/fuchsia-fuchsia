# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Repository rule generating `@fuchsia_icu_config` for `//third_party/icu`.

Generates:
- `//:constants.bzl` exposing `icu_flavors`, `icu_commits`, `icu_major_versions`,
  and `icu_source_lists`
- `//default` and `//latest` subpackages exposing ICU C++ headers, source files,
  and `icudtl.dat` data bundles for `//src/lib/icu`.
"""

visibility(["//", "//build/bazel"])

_ICU_FLAVORS = ["default", "latest"]

_CONSTANTS_BZL_TEMPLATE = """# AUTO_GENERATED - DO NOT EDIT!

visibility("public")

icu_flavors = {icu_flavors}

icu_commits = {icu_commits}

icu_major_versions = {icu_major_versions}

icu_source_lists = {icu_source_lists}
"""

_ROOT_BUILD_TEMPLATE = """# DO NOT EDIT! Automatically generated.

exports_files(
    ["constants.bzl"],
    visibility = ["@@//:__subpackages__"],
)
"""

_FLAVOR_BUILD_TEMPLATE = """# DO NOT EDIT! Automatically generated.

load("@rules_cc//cc:defs.bzl", "cc_library")

exports_files(
    ["icudtl.dat"],
    visibility = ["@@//:__subpackages__"],
)

exports_files(
    {exported_cpp_files},
    visibility = ["@@//src/lib/icu:__subpackages__"],
)

cc_library(
    name = "headers",
    hdrs = {public_hdrs},
    textual_hdrs = {private_hdrs},
    includes = [
        ".",
        "third_party/icu/{flavor}/source/common",
        "third_party/icu/{flavor}/source/i18n",
    ],
    visibility = ["@@//src/lib/icu:__subpackages__"],
)
"""

def _parse_sources_gni(contents):
    """Parses string-list assignments in `third_party/icu/*/sources.gni`."""
    result = {}
    current_key = None
    current_list = []
    for line in contents.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if current_key == None:
            if "=" in stripped and stripped.endswith("["):
                current_key = stripped.partition("=")[0].strip()
                current_list = []
        elif stripped == "]":
            result[current_key] = current_list
            current_key = None
        elif stripped.startswith('"'):
            end_quote = stripped.find('"', 1)
            if end_quote > 1:
                current_list.append(stripped[1:end_quote])
    return result

def _fuchsia_icu_config_impl(repo_ctx):
    icu_build_config_file = repo_ctx.path(Label("@//:" + repo_ctx.attr.icu_build_config_json))
    icu_commits = json.decode(repo_ctx.read(icu_build_config_file))

    workspace_dir = str(repo_ctx.workspace_root)
    icu_major_versions = {}
    icu_source_lists = {}

    for flavor in _ICU_FLAVORS:
        icu_dir = "%s/third_party/icu/%s" % (workspace_dir, flavor)
        version_data = json.decode(repo_ctx.read("%s/version.json" % icu_dir))
        icu_major_versions[flavor] = str(version_data["major_version"])

        sources_data = _parse_sources_gni(repo_ctx.read("%s/sources.gni" % icu_dir))
        icuuc_all = sources_data.get("icuuc_sources", [])
        icuuc_pub = sources_data.get("icuuc_public", [])
        icu18n_all = sources_data.get("icu18n_sources", [])
        icu18n_pub = sources_data.get("icu18n_public", [])

        prefix = "third_party/icu/%s/" % flavor

        all_rel_files = {}
        for rel in icuuc_all + icuuc_pub + icu18n_all + icu18n_pub + [
            "source/stubdata/stubdata.cpp",
            "source/stubdata/stubdata.h",
        ]:
            all_rel_files[rel] = True

        for rel in sorted(all_rel_files.keys()):
            repo_ctx.symlink(
                "%s/%s" % (icu_dir, rel),
                "%s/%s%s" % (flavor, prefix, rel),
            )

        repo_ctx.symlink(
            "%s/common/icudtl.dat" % icu_dir,
            "%s/icudtl.dat" % flavor,
        )

        icuuc_cpp = [prefix + f for f in icuuc_all if not f.endswith(".h")]
        icuuc_priv_hdrs = [prefix + f for f in icuuc_all if f.endswith(".h")]
        icu18n_cpp = [prefix + f for f in icu18n_all if not f.endswith(".h")]
        icu18n_priv_hdrs = [prefix + f for f in icu18n_all if f.endswith(".h")]
        public_hdrs = [prefix + f for f in icuuc_pub + icu18n_pub]
        stubdata_cpp = prefix + "source/stubdata/stubdata.cpp"
        stubdata_h = prefix + "source/stubdata/stubdata.h"

        exported_cpp_files = [stubdata_cpp] + icuuc_cpp + icu18n_cpp
        repo_ctx.file(
            "%s/BUILD.bazel" % flavor,
            _FLAVOR_BUILD_TEMPLATE.format(
                exported_cpp_files = json.encode_indent(exported_cpp_files, indent = "    "),
                public_hdrs = json.encode_indent(public_hdrs, indent = "    "),
                private_hdrs = json.encode_indent(icuuc_priv_hdrs + icu18n_priv_hdrs + [stubdata_h], indent = "    "),
                flavor = flavor,
            ),
        )

        pkg_prefix = "@fuchsia_icu_config//%s:" % flavor
        icu_source_lists[flavor] = {
            "icuuc_srcs": [pkg_prefix + f for f in icuuc_cpp + [stubdata_cpp]],
            "icu18n_srcs": [pkg_prefix + f for f in icu18n_cpp],
        }

    constants_bzl = _CONSTANTS_BZL_TEMPLATE.format(
        icu_flavors = json.encode(_ICU_FLAVORS),
        icu_commits = json.encode_indent(icu_commits, indent = "    "),
        icu_major_versions = json.encode_indent(icu_major_versions, indent = "    "),
        icu_source_lists = json.encode_indent(icu_source_lists, indent = "    "),
    )

    repo_ctx.file("constants.bzl", constants_bzl)
    repo_ctx.file("WORKSPACE.bazel", """# DO NOT EDIT! Automatically generated.
workspace(name = "fuchsia_icu_config")
""")
    repo_ctx.file("BUILD.bazel", _ROOT_BUILD_TEMPLATE)

fuchsia_icu_config_repository = repository_rule(
    implementation = _fuchsia_icu_config_impl,
    doc = "Creates the @fuchsia_icu_config repository containing ICU metadata, sources, and data bundles.",
    attrs = {
        "icu_build_config_json": attr.string(
            doc = "Path to the ICU configuration file, relative to the workspace root.",
            mandatory = False,
        ),
    },
)
