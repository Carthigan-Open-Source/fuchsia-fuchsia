# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `//build/bazel/rules/go:golden_go_proto.bzl`."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")

visibility("private")

def _golden_go_proto_actions_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    actions = analysistest.target_actions(env)

    default_files = sorted([f.basename for f in target[DefaultInfo].files.to_list()])
    validation_files = sorted([f.basename for f in target[OutputGroupInfo]._validation.to_list()])
    generated_files = sorted([f.basename for f in target[OutputGroupInfo].generated.to_list()])

    asserts.equals(env, sorted(ctx.attr.expected_stamps), default_files)
    asserts.equals(env, sorted(ctx.attr.expected_stamps), validation_files)
    asserts.equals(env, sorted(ctx.attr.expected_generated), generated_files)

    protoc_actions = [a for a in actions if a.mnemonic == "ProtocGo"]
    asserts.equals(env, 1, len(protoc_actions))
    protoc_argv = protoc_actions[0].argv

    plugin_args = [arg for arg in protoc_argv if arg.startswith("--plugin=protoc-gen-plugin=")]
    asserts.equals(env, 1, len(plugin_args))
    asserts.true(
        env,
        plugin_args[0].endswith("/" + ctx.attr.expected_plugin_basename),
        "Expected plugin ending with /%s, got %r" % (
            ctx.attr.expected_plugin_basename,
            plugin_args[0],
        ),
    )

    plugin_out_args = [arg for arg in protoc_argv if arg.startswith("--plugin_out=paths=source_relative:")]
    asserts.equals(env, 1, len(plugin_out_args))

    desc_args = [arg for arg in protoc_argv if arg.startswith("--descriptor_set_out=")]
    if ctx.attr.expected_descriptor_basename:
        asserts.equals(env, 1, len(desc_args))
        asserts.true(
            env,
            desc_args[0].endswith("/" + ctx.attr.expected_descriptor_basename),
            "Expected descriptor_set_out ending with /%s, got %r" % (
                ctx.attr.expected_descriptor_basename,
                desc_args[0],
            ),
        )
    else:
        asserts.equals(env, 0, len(desc_args))

    proto_paths = [arg[len("--proto_path="):] for arg in protoc_argv if arg.startswith("--proto_path=")]
    for expected_path in ctx.attr.expected_proto_paths:
        asserts.true(
            env,
            expected_path in proto_paths,
            "Expected --proto_path=%s in %r" % (expected_path, proto_paths),
        )
    if ctx.attr.expect_protobuf_root:
        has_protobuf_root = any([p.endswith("/src") or "protobuf" in p for p in proto_paths])
        asserts.true(
            env,
            has_protobuf_root,
            "Expected protobuf well-known proto root in %r" % (proto_paths,),
        )
        asserts.equals(env, len(ctx.attr.expected_proto_paths) + 1, len(proto_paths))
    else:
        asserts.equals(env, len(ctx.attr.expected_proto_paths), len(proto_paths))

    verify_proto_actions = [a for a in actions if a.mnemonic == "VerifyGoldenGoProtoFile"]
    asserts.equals(env, ctx.attr.expected_verify_go_count, len(verify_proto_actions))
    for action in verify_proto_actions:
        argv = action.argv
        asserts.true(env, "--fuchsia-dir" in argv, "Expected --fuchsia-dir in %r" % (argv,))
        fuchsia_dir_idx = argv.index("--fuchsia-dir")
        asserts.equals(env, ".", argv[fuchsia_dir_idx + 1])

    verify_desc_actions = [a for a in actions if a.mnemonic == "VerifyGoldenFiles"]
    if ctx.attr.expected_descriptor_basename:
        asserts.equals(env, 1, len(verify_desc_actions))
        argv = verify_desc_actions[0].argv
        asserts.true(env, "--binary" in argv, "Expected --binary in %r" % (argv,))
        asserts.true(
            env,
            "--paths-relative-to-source-root" in argv,
            "Expected --paths-relative-to-source-root in %r" % (argv,),
        )
        asserts.true(env, "--source-root" in argv, "Expected --source-root in %r" % (argv,))
        source_root_idx = argv.index("--source-root")
        asserts.equals(env, ".", argv[source_root_idx + 1])
    else:
        asserts.equals(env, 0, len(verify_desc_actions))

    return analysistest.end(env)

golden_go_proto_actions_test = analysistest.make(
    _golden_go_proto_actions_test_impl,
    doc = "Verifies outputs and action arguments emitted by `golden_go_proto()`.",
    attrs = {
        "expected_stamps": attr.string_list(
            doc = "Expected verification stamp basenames in DefaultInfo and _validation.",
            mandatory = True,
        ),
        "expected_generated": attr.string_list(
            doc = "Expected generated file basenames in OutputGroupInfo.generated.",
            mandatory = True,
        ),
        "expected_plugin_basename": attr.string(
            doc = "Expected basename of the protoc plugin executable.",
            mandatory = True,
        ),
        "expected_descriptor_basename": attr.string(
            doc = "Expected basename of the descriptor set file, or empty if disabled.",
            default = "",
        ),
        "expected_proto_paths": attr.string_list(
            doc = "Expected explicit `--proto_path=` entries.",
            default = [],
        ),
        "expect_protobuf_root": attr.bool(
            doc = "If True, expects one additional `--proto_path=` entry for `@com_google_protobuf`.",
            default = False,
        ),
        "expected_verify_go_count": attr.int(
            doc = "Expected number of `VerifyGoldenGoProtoFile` actions.",
            mandatory = True,
        ),
    },
)
