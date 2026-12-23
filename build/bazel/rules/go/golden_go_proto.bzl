# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel equivalent of the GN `golden_go_proto()` template."""

load("@bazel_skylib//lib:paths.bzl", "paths")
load("@fuchsia_build_info//:args.bzl", "update_goldens")

visibility([
    "//build/bazel/rules/go/...",
    "//tools/...",
])

def _golden_go_proto_impl(ctx):
    srcs = ctx.files.srcs
    goldens = ctx.files.goldens
    if not srcs:
        fail("golden_go_proto() requires at least one `.proto` file in `srcs`.")
    if len(srcs) != len(goldens):
        fail("golden_go_proto() internal error: expected %d goldens, got %d." % (
            len(srcs),
            len(goldens),
        ))

    proto_dir = srcs[0].dirname or "."
    for src in srcs:
        src_dir = src.dirname or "."
        if src_dir != proto_dir:
            fail("All `srcs` in golden_go_proto() must be in the same directory, got %r and %r." % (
                proto_dir,
                src_dir,
            ))
        if not src.basename.endswith(".proto"):
            fail("golden_go_proto() srcs must have `.proto` extension, got %r." % src.short_path)

    candidate_pb_files = []
    for src in srcs:
        stem, _ = paths.split_extension(src.basename)
        candidate_pb_files.append(
            ctx.actions.declare_file(ctx.label.name + "_gen/" + stem + ".pb.go"),
        )

    protoc_outputs = list(candidate_pb_files)
    descriptor_candidate = None
    if ctx.file.descriptor_golden:
        descriptor_candidate = ctx.actions.declare_file(
            ctx.label.name + "_gen/" + ctx.file.descriptor_golden.basename,
        )
        protoc_outputs.append(descriptor_candidate)

    plugin_files_to_run = ctx.attr._protoc_gen_go[DefaultInfo].files_to_run
    plugin_executable = plugin_files_to_run.executable

    proto_paths = [proto_dir]
    protoc_inputs = list(srcs)
    if ctx.attr.import_protobuf_full:
        well_known_protos = ctx.files._well_known_protos
        protoc_inputs.extend(well_known_protos)
        for f in well_known_protos:
            suffix = "/google/protobuf/" + f.basename
            if not f.path.endswith(suffix):
                fail("Unexpected well-known proto path: %r" % f.path)
            proto_root = f.path[:-len(suffix)] or "."
            if proto_root not in proto_paths:
                proto_paths.append(proto_root)

    out_dir = candidate_pb_files[0].dirname
    protoc_args = ctx.actions.args()
    protoc_args.add(plugin_executable, format = "--plugin=protoc-gen-plugin=%s")
    protoc_args.add("--plugin_out=paths=source_relative:" + out_dir)
    if descriptor_candidate:
        protoc_args.add(descriptor_candidate, format = "--descriptor_set_out=%s")
    for proto_path in proto_paths:
        protoc_args.add("--proto_path=" + proto_path)
    protoc_args.add_all(srcs)

    ctx.actions.run(
        executable = ctx.executable._protoc,
        arguments = [protoc_args],
        inputs = protoc_inputs,
        tools = [plugin_files_to_run],
        outputs = protoc_outputs,
        mnemonic = "ProtocGo",
        progress_message = "Generating Go proto files for %{label}",
    )

    update_execution_requirements = {
        "no-sandbox": "1",
        "no-remote": "1",
        "no-cache": "1",
    } if update_goldens else {}

    stamps = []
    for candidate, golden in zip(candidate_pb_files, goldens):
        stamp = ctx.actions.declare_file(ctx.label.name + "/" + candidate.basename + ".verified")
        verify_args = ctx.actions.args()
        verify_args.add("--golden", golden)
        verify_args.add("--candidate", candidate)
        verify_args.add("--stamp", stamp)
        verify_args.add("--fuchsia-dir", ".")
        if update_goldens:
            verify_args.add("--update")

        ctx.actions.run(
            executable = ctx.executable._verify_go_proto_script,
            arguments = [verify_args],
            inputs = [candidate, golden],
            outputs = [stamp],
            mnemonic = "VerifyGoldenGoProtoFile",
            progress_message = "Verifying golden Go proto %s" % golden.basename,
            execution_requirements = update_execution_requirements,
        )
        stamps.append(stamp)

    if descriptor_candidate:
        desc_golden = ctx.file.descriptor_golden
        desc_stamp = ctx.actions.declare_file(ctx.label.name + "/" + descriptor_candidate.basename + ".verified")
        comparisons = ctx.actions.declare_file(ctx.label.name + "/" + descriptor_candidate.basename + ".comparisons.json")
        ctx.actions.write(
            output = comparisons,
            content = json.encode_indent(
                [{"candidate": descriptor_candidate.path, "golden": desc_golden.path}],
                indent = "  ",
            ),
        )

        desc_args = ctx.actions.args()
        desc_args.add("--stamp-file", desc_stamp)
        desc_args.add("--source-root", ".")
        desc_args.add("--label", ctx.label)
        desc_args.add("--comparisons", comparisons)
        desc_args.add("--binary")
        desc_args.add("--paths-relative-to-source-root")
        if update_goldens:
            desc_args.add("--bless")

        ctx.actions.run(
            executable = ctx.executable._verify_golden_files_script,
            arguments = [desc_args],
            inputs = [descriptor_candidate, desc_golden, comparisons],
            outputs = [desc_stamp],
            mnemonic = "VerifyGoldenFiles",
            progress_message = "Verifying golden Go proto descriptor %s" % desc_golden.basename,
            execution_requirements = update_execution_requirements,
        )
        stamps.append(desc_stamp)

    return [
        DefaultInfo(files = depset(stamps)),
        OutputGroupInfo(
            _validation = depset(stamps),
            generated = depset(protoc_outputs),
        ),
    ]

# LINT.IfChange(golden_go_proto_rule)
_golden_go_proto = rule(
    doc = "Compiles `.proto` files for Go and verifies them against checked-in golden files. Use `golden_go_proto()` instead.",
    implementation = _golden_go_proto_impl,
    attrs = {
        "srcs": attr.label_list(
            doc = "`.proto` source files to compile. All files must reside in the same directory.",
            allow_files = [".proto"],
            mandatory = True,
        ),
        "goldens": attr.label_list(
            doc = "Checked-in golden `.pb.go` files corresponding 1:1 with `srcs`.",
            allow_files = [".go"],
            mandatory = True,
        ),
        "descriptor_golden": attr.label(
            doc = "Checked-in golden `.desc.pb` file to generate and verify, if any.",
            allow_single_file = [".desc.pb"],
        ),
        # LINT.ThenChange(//tools/devshell/contrib/check-goldens.py:bazel_golden_rules)
        "import_protobuf_full": attr.bool(
            doc = "If True, adds well-known protobuf `.proto` files and their include root.",
            default = False,
        ),
        "_protoc": attr.label(
            default = "@com_google_protobuf//:protoc",
            executable = True,
            cfg = "exec",
        ),
        "_protoc_gen_go": attr.label(
            default = "//third_party/golibs/vendor/google.golang.org/protobuf/cmd/protoc-gen-go:protoc-gen-go",
            executable = True,
            cfg = "exec",
        ),
        "_verify_go_proto_script": attr.label(
            default = "//build/go:verify_golden_go_proto_file",
            executable = True,
            cfg = "exec",
        ),
        "_verify_golden_files_script": attr.label(
            default = "//build/testing:verify_golden_files",
            executable = True,
            cfg = "exec",
        ),
        "_well_known_protos": attr.label_list(
            default = [
                "@com_google_protobuf//:descriptor_proto_srcs",
                "@com_google_protobuf//:well_known_type_protos",
            ],
            allow_files = [".proto"],
        ),
    },
)

def golden_go_proto(
        *,
        name,
        srcs,
        generate_descriptor_set = False,
        import_protobuf_full = False,
        target_compatible_with = None,
        tags = None,
        testonly = False,
        visibility = None):
    """Compiles protocol buffers for Go and verifies them against checked-in golden files.

    Equivalent to GN `golden_go_proto()` in //build/go/golden_go_proto.gni,
    which `bazel2gn` generates from this macro.

    For each `.proto` file in `srcs`, compiles it with `protoc` using
    `protoc-gen-go` and verifies the generated `.pb.go` against the
    checked-in file in the same directory as the `.proto` file. When
    `generate_descriptor_set` is True, also generates and verifies
    `<dir>/<name>.desc.pb`.

    Args:
        name: Name of the target.
        srcs: List of `.proto` source file paths in the current package. All
            files must reside in the same directory.
        generate_descriptor_set: If True, also generates and verifies a protobuf
            descriptor set file (`<dir>/<name>.desc.pb`).
        import_protobuf_full: If True, allows `srcs` to import well-known
            protobuf `.proto` files from `@com_google_protobuf`.
        target_compatible_with: Platform constraints for this target.
        tags: Standard Bazel target tags.
        testonly: Standard Bazel `testonly` flag.
        visibility: Standard Bazel visibility list.
    """
    if not srcs:
        fail("golden_go_proto() requires at least one `.proto` file in `srcs`.")

    current_pkg = native.package_name()
    proto_dir = None
    goldens = []
    for src in srcs:
        lbl = native.package_relative_label(src)
        if lbl.repo_name or lbl.package != current_pkg:
            fail("golden_go_proto() `srcs` must be in the current package (//%s), got: %s" % (
                current_pkg,
                src,
            ))
        src_rel = lbl.name
        if not src_rel.endswith(".proto"):
            fail("golden_go_proto() `srcs` must end with `.proto`, got: %s" % src)
        src_dir = paths.dirname(src_rel)
        if proto_dir == None:
            proto_dir = src_dir
        elif src_dir != proto_dir:
            fail("All `srcs` in golden_go_proto() must be in the same directory, got %r and %r." % (
                proto_dir,
                src_dir,
            ))
        stem, _ = paths.split_extension(paths.basename(src_rel))
        goldens.append(paths.join(src_dir, stem + ".pb.go"))

    descriptor_golden = None
    if generate_descriptor_set:
        descriptor_golden = paths.join(proto_dir, name + ".desc.pb")

    _golden_go_proto(
        name = name,
        srcs = srcs,
        goldens = goldens,
        descriptor_golden = descriptor_golden,
        import_protobuf_full = import_protobuf_full,
        target_compatible_with = target_compatible_with,
        tags = tags,
        testonly = testonly,
        visibility = visibility,
    )
