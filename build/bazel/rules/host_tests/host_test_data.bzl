# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rules and aspects for defining runtime test data for Fuchsia `host_test()` targets."""

load("@fuchsia_rules_common//assembly:providers.bzl", "FuchsiaProductBundleInfo")
load("//build/bazel/aspects:utils.bzl", "get_target_deps_from_attributes")
load("//build/bazel/platforms/transitions:transitions.bzl", "host_to_fuchsia_sdk_transition")

visibility(["//..."])

FuchsiaHostTestDataInfo = provider(
    doc = "Runtime test data information for Fuchsia host_test() targets.",
    fields = {
        # LINT.IfChange(FuchsiaHostTestDataInfo)
        "label": "A Label value for the target providing this value. Used for debugging.",
        "files": """
            A { test_data_path -> artifact } dictionary, whose keys are path strings,
            relative to the test runtime directory, and whose values are Files pointing
            to a Bazel artifact or source file that will appear there.
        """,
        # LINT.ThenChange(//build/bazel/scripts/generate_host_test_wrapper.py:FuchsiaHostTestDataInfo)
    },
)

def _normalize_rel_dir(raw_path, attr_name, label):
    if not raw_path:
        return ""
    if raw_path.startswith("/"):
        fail("host_test_data_files() target '{}' `{}` must be a relative path, got '{}'".format(
            label,
            attr_name,
            raw_path,
        ))
    normalized = raw_path.rstrip("/")
    for seg in normalized.split("/"):
        if seg in ("", ".", ".."):
            fail("host_test_data_files() target '{}' `{}` contains invalid path segment '{}': '{}'".format(
                label,
                attr_name,
                seg,
                raw_path,
            ))
    return normalized

def _host_test_data_map_impl(ctx):
    files = {}
    for dest_path, src in ctx.attr.files_map.items():
        if DefaultInfo in src:
            files[dest_path] = src[DefaultInfo].files.to_list()[0]
        else:
            fail("No DefaultInfo in {}".format(src))

    return FuchsiaHostTestDataInfo(
        label = ctx.label,
        files = files,
    )

host_test_data_map = rule(
    implementation = _host_test_data_map_impl,
    doc = """
        Define runtime test data for Fuchsia host_test() targets using a dictionary.
        This rule is used to copy source files or Bazel artifacts to the test's runtime directory.

        This rule provides an explicit mapping from Bazel labels to paths relative to
        the host test's current directory at runtime. For example:

           host_test(
                name = "my_test",
                ...
                data = [ ":my_test_data" ]
           )

           genrule(
               name = "generator",
               ...
               outs = [ "generated1", "generated2" ],
           )

           host_test_data_map(
                name = "my_test_data",
                files_map = {
                    "generated": ":generator",
                    "test_data/file1": "data_file_1.txt",
                }
           )

        Will ensure that `my_test` will be able to directly load `generated` and `test_data/file1`
        at runtime, whose content will match the `generated1` artifact, and the `data_file_1.txt`
        source file, respectively.

        Note that only files, not directories, are supported by this rule.
        """,
    provides = [FuchsiaHostTestDataInfo],
    attrs = {
        "files_map": attr.string_keyed_label_dict(
            doc = """
                A dictionary mapping runtime paths to source or target labels.

                Each key is a file path, relative to the test's runtime directory.
                Each value is a label that can point to a source file, or to a Bazel target,
                in which case only the first artifact it generates will be used as the source.
                """,
            allow_files = True,
            mandatory = True,
        ),
    },
)

def _host_test_data_files_impl(ctx):
    if ctx.attr.preserve_package_relative_paths and ctx.attr.strip_prefix:
        fail(
            "host_test_data_files() target '{}' cannot set both `preserve_package_relative_paths = True` and `strip_prefix`".format(
                ctx.label,
            ),
        )
    if ctx.attr.preserve_package_relative_paths and ctx.attr.preserve_repo_relative_paths:
        fail(
            "host_test_data_files() target '{}' cannot set both `preserve_package_relative_paths = True` and `preserve_repo_relative_paths = True`".format(
                ctx.label,
            ),
        )
    if ctx.attr.preserve_repo_relative_paths and ctx.attr.strip_prefix:
        fail(
            "host_test_data_files() target '{}' cannot set both `preserve_repo_relative_paths = True` and `strip_prefix`".format(
                ctx.label,
            ),
        )

    dest_dir = _normalize_rel_dir(ctx.attr.dest_dir, "dest_dir", ctx.label)
    strip_prefix = _normalize_rel_dir(ctx.attr.strip_prefix, "strip_prefix", ctx.label)

    if not ctx.files.srcs:
        fail("host_test_data_files() target '{}' requires at least one file in `srcs`".format(ctx.label))

    pkg_prefix = ctx.label.package + "/" if ctx.label.package else ""
    files = {}
    for src in ctx.files.srcs:
        if not (ctx.attr.preserve_package_relative_paths or ctx.attr.preserve_repo_relative_paths or strip_prefix):
            dest_rel = src.basename
        elif src.owner.workspace_root:
            fail(
                (
                    "host_test_data_files() target '{}' does not support external repository " +
                    "source '{}' in path-preserving mode; use default basename flattening or " +
                    "`host_test_data_map()` instead."
                ).format(ctx.label, src.short_path),
            )
        elif ctx.attr.preserve_repo_relative_paths:
            dest_rel = src.short_path
        else:
            if src.owner.package != ctx.label.package:
                fail(
                    (
                        "host_test_data_files() target '{}' source '{}' is outside package '//{}'; " +
                        "use default basename flattening, `preserve_repo_relative_paths = True`, " +
                        "or `host_test_data_map()` instead."
                    ).format(
                        ctx.label,
                        src.short_path,
                        ctx.label.package,
                    ),
                )
            pkg_rel = src.short_path.removeprefix(pkg_prefix)
            if strip_prefix:
                prefix = strip_prefix + "/"
                if not pkg_rel.startswith(prefix):
                    fail(
                        (
                            "host_test_data_files() target '{}' source '{}' (package-relative '{}') " +
                            "does not start with `strip_prefix` '{}'"
                        ).format(
                            ctx.label,
                            src.short_path,
                            pkg_rel,
                            strip_prefix,
                        ),
                    )
                dest_rel = pkg_rel.removeprefix(prefix)
            else:
                dest_rel = pkg_rel

        dest_path = "{}/{}".format(dest_dir, dest_rel) if dest_dir else dest_rel
        if dest_path in files and files[dest_path] != src:
            fail(
                "host_test_data_files() target '{}' maps multiple sources to '{}': '{}' and '{}'".format(
                    ctx.label,
                    dest_path,
                    files[dest_path].short_path,
                    src.short_path,
                ),
            )
        files[dest_path] = src

    return [FuchsiaHostTestDataInfo(
        label = ctx.label,
        files = files,
    )]

host_test_data_files = rule(
    doc = """Define runtime test data for Fuchsia `host_test()` targets using a label list.

    By default, stages each source file directly under `dest_dir` (or the test
    runtime directory when `dest_dir` is empty) using only its basename
    (matching GN `{{source_file_part}}`). Optional attributes select alternate
    subdirectory-preserving staging layouts:

    - `preserve_package_relative_paths = True`: preserve each source's
      package-relative directory tree under `dest_dir` (matching GN
      `{{source_target_relative}}`), rejecting sources outside the package.
    - `strip_prefix`: strip a leading package-relative directory prefix before
      joining with `dest_dir` while preserving remaining subdirectories.
    - `preserve_repo_relative_paths = True`: preserve each source's
      repository-relative path under `dest_dir` (matching GN
      `{{source_root_relative_dir}}/{{source_file_part}}`), allowing files from
      other packages.

    Use `host_test_data_map()` when per-file renaming is needed. Only files, not
    directories, are supported by this rule.
    """,
    implementation = _host_test_data_files_impl,
    provides = [FuchsiaHostTestDataInfo],
    attrs = {
        "srcs": attr.label_list(
            doc = """A list of source files or target labels whose output files are staged as
            host test runtime data.
            """,
            mandatory = True,
            allow_files = True,
        ),
        "dest_dir": attr.string(
            doc = "Optional installation sub-directory, relative to the test's runtime directory.",
            default = "",
        ),
        "preserve_package_relative_paths": attr.bool(
            doc = """Preserve each source file's package-relative path under `dest_dir`
            (matching GN `{{source_target_relative}}`). Mutually exclusive with `strip_prefix`
            and `preserve_repo_relative_paths`.
            """,
            default = False,
        ),
        "strip_prefix": attr.string(
            doc = """Optional package-relative directory prefix stripped from each source path
            before joining with `dest_dir`. Mutually exclusive with
            `preserve_package_relative_paths` and `preserve_repo_relative_paths`.
            """,
            default = "",
        ),
        "preserve_repo_relative_paths": attr.bool(
            doc = """Preserve each source file's repository-relative path under `dest_dir`
            (matching GN `{{source_root_relative_dir}}/{{source_file_part}}`). Mutually exclusive
            with `preserve_package_relative_paths` and `strip_prefix`.
            """,
            default = False,
        ),
        "deps": attr.label_list(
            doc = """Optional transitive host test data dependencies.

            Collected transitively by `collect_fuchsia_host_test_data_aspect`
            rather than read in `_host_test_data_files_impl` or merged into this
            target's `FuchsiaHostTestDataInfo`.
            """,
            default = [],
        ),
    },
)

def _host_test_data_product_bundle_impl(ctx):
    pb_target = ctx.attr.product_bundle[0]
    pb_info = pb_target[FuchsiaProductBundleInfo]
    if pb_info.is_remote or not pb_info.product_bundle:
        fail("product_bundle {} does not provide a local product bundle directory".format(pb_target.label))
    pb_dir = pb_info.product_bundle
    dest = ctx.attr.dest_dir or pb_dir.basename

    # Only expose FuchsiaHostTestDataInfo (not DefaultInfo.files) so
    # host_test_impl doesn't double-stage pb_dir into both *.runfiles/ and
    # runtime_dir/<dest>.
    return [
        FuchsiaHostTestDataInfo(
            label = ctx.label,
            files = {dest: pb_dir},
        ),
    ]

host_test_data_product_bundle = rule(
    doc = """Stage a local Fuchsia product bundle directory into a host_test() runtime directory.""",
    implementation = _host_test_data_product_bundle_impl,
    provides = [FuchsiaHostTestDataInfo],
    attrs = {
        "product_bundle": attr.label(
            doc = "Product bundle target providing FuchsiaProductBundleInfo.",
            providers = [FuchsiaProductBundleInfo],
            cfg = host_to_fuchsia_sdk_transition,
            mandatory = True,
        ),
        "dest_dir": attr.string(
            doc = "Sub-directory relative to the test runtime directory; defaults to the product bundle directory basename.",
            default = "",
        ),
    },
)

CollectedFuchsiaHostTestDataInfo = provider(
    doc = "Collected FuchsiaHostTestDataInfo providers from dependencies.",
    fields = {
        "infos": "A depset[FuchsiaHostTestDataInfo]",
    },
)

# An aspect to collect FuchsiaHostTestDataInfo values from dependencies.
def _collect_fuchsia_host_test_data_aspect_impl(target, aspect_ctx):
    target_deps = get_target_deps_from_attributes(aspect_ctx.rule.attr)
    direct_infos = []
    if FuchsiaHostTestDataInfo in target:
        direct_infos = [target[FuchsiaHostTestDataInfo]]

    transitive_infos = [
        dep[CollectedFuchsiaHostTestDataInfo].infos
        for dep in target_deps
        if CollectedFuchsiaHostTestDataInfo in dep
    ]
    return [CollectedFuchsiaHostTestDataInfo(
        infos = depset(direct_infos, transitive = transitive_infos),
    )]

collect_fuchsia_host_test_data_aspect = aspect(
    doc = "An aspect used to collect FuchsiaHostTestDataInfo values from dependencies.",
    implementation = _collect_fuchsia_host_test_data_aspect_impl,
    attr_aspects = ["*"],
    provides = [CollectedFuchsiaHostTestDataInfo],
)
