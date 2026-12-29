# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rules for composing and compiling SELinux binary policies with checkpolicy."""

visibility([
    "//src/starnix/lib/selinux/...",
    "//src/starnix/tests/selinux/...",
])

_SepolicySourcesInfo = provider(
    doc = "Transitive SELinux policy fragment `.conf` files.",
    fields = {
        "srcs": "Depset of SELinux policy fragment `.conf` files.",
    },
)

def _sepolicy_source_set_impl(ctx):
    srcs = depset(
        direct = ctx.files.srcs,
        transitive = [dep[_SepolicySourcesInfo].srcs for dep in ctx.attr.deps],
    )
    return [
        _SepolicySourcesInfo(srcs = srcs),
        DefaultInfo(files = srcs),
    ]

sepolicy_source_set = rule(
    doc = "Declares a set of SELinux policy fragment `.conf` sources.",
    implementation = _sepolicy_source_set_impl,
    attrs = {
        "srcs": attr.label_list(
            doc = "SELinux policy fragment `.conf` files.",
            allow_files = [".conf"],
            default = [],
        ),
        "deps": attr.label_list(
            doc = "Dependencies on other `sepolicy_source_set` targets.",
            providers = [_SepolicySourcesInfo],
            default = [],
        ),
    },
)

def _sepolicy_binary_impl(ctx):
    has_src = ctx.file.src != None
    has_fragments = bool(ctx.files.srcs) or bool(ctx.attr.deps)
    if not has_src and not has_fragments:
        fail("sepolicy_binary(%s) must specify 'src', 'srcs', or 'deps'" % ctx.label.name)
    if has_src and has_fragments:
        fail("sepolicy_binary(%s) cannot mix 'src' with 'srcs' or 'deps'" % ctx.label.name)

    output_name = ctx.attr.output_name if ctx.attr.output_name else ctx.label.name
    output_policy = ctx.actions.declare_file(output_name)

    args = ctx.actions.args()
    args.add("--checkpolicy", ctx.file._checkpolicy)
    args.add("--output", output_policy)
    args.add("--handle-unknown", ctx.attr.handle_unknown)

    if has_src:
        args.add("--source", ctx.file.src)
        inputs = depset([ctx.file.src])
    else:
        all_fragments = depset(
            direct = ctx.files.srcs,
            transitive = [dep[_SepolicySourcesInfo].srcs for dep in ctx.attr.deps],
        )
        args.add("--initial-sids", ctx.file._initial_sids)
        args.add_all("--inputs", all_fragments)
        inputs = depset(
            direct = [ctx.file._initial_sids],
            transitive = [all_fragments],
        )

    ctx.actions.run(
        executable = ctx.executable._merge_policies,
        arguments = [args],
        inputs = inputs,
        tools = [ctx.file._checkpolicy],
        outputs = [output_policy],
        mnemonic = "SepolicyCompile",
        progress_message = "Compiling SELinux policy %{label}",
    )

    return [
        DefaultInfo(
            files = depset([output_policy]),
            runfiles = ctx.runfiles(files = [output_policy]),
        ),
    ]

sepolicy_binary = rule(
    doc = """Compiles a SELinux text policy into a binary policy using prebuilt `checkpolicy`.

    If `src` is specified, the policy is compiled directly as a standalone policy.
    Otherwise, fragments from `srcs` and transitive `deps` are merged with
    `initial_sids` before compilation.
    """,
    implementation = _sepolicy_binary_impl,
    attrs = {
        "src": attr.label(
            doc = "Single standalone `.conf` policy file. Cannot be combined with `srcs` or `deps`.",
            allow_single_file = [".conf"],
        ),
        "srcs": attr.label_list(
            doc = "SELinux policy fragment `.conf` files to merge before compilation.",
            allow_files = [".conf"],
            default = [],
        ),
        "deps": attr.label_list(
            doc = "`sepolicy_source_set` dependencies providing policy fragments.",
            providers = [_SepolicySourcesInfo],
            default = [],
        ),
        "handle_unknown": attr.string(
            doc = "How the policy handles unknown classes/permissions ('deny', 'allow', or 'reject').",
            default = "deny",
            values = ["allow", "deny", "reject"],
        ),
        "output_name": attr.string(
            doc = "Output binary filename (defaults to the target name).",
            default = "",
        ),
        "_merge_policies": attr.label(
            default = "//src/starnix/lib/selinux/scripts:merge_policies",
            executable = True,
            cfg = "exec",
        ),
        "_checkpolicy": attr.label(
            default = "//build/prebuilt/third_party/checkpolicy:checkpolicy",
            allow_single_file = True,
            cfg = "exec",
        ),
        "_initial_sids": attr.label(
            default = "//src/starnix/lib/selinux/testdata:initial_sids",
            allow_single_file = True,
        ),
    },
)
