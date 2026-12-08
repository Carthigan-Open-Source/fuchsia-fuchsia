# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Helper macros for Rust `build_flags()` host tests."""

load(
    "@fuchsia_rules_common//build_flags:aspects.bzl",
    "BuildFlagsLabelsInfo",
    "collect_build_flags_labels_aspect",
)
load(
    "@fuchsia_rules_common//build_flags:providers.bzl",
    "BuildFlagsInfo",
    "BuildFlagsListInfo",
    "ResponseFileContentInfo",
)
load(
    "@fuchsia_rules_common//build_flags:rust.bzl",
    "wrap_rust_macro_args_with_build_flags",
)
load("@rules_rust//rust:rust_binary.bzl", "rust_binary")
load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")

visibility("private")

def build_flags_rust_binary_host_test(
        name,
        *,
        build_flags = [],
        disable_build_flags = [],
        **kwargs):
    """Define a new Rust host test for build_flags() support.

    This creates a rust_binary() target and associated host_test() wrapper.
    This checks the implementation of wrap_rust_macro_args_with_build_flags()
    in isolation, independent of modification to the rustc_binary()
    wrapper macro.

    Args:
       name: (string) Name of the host_test() target, the binary will be named "{name}_bin".
       build_flags: (list[label]) optional list of labels to build_flags() targets.
       disable_build_flags: (list[label]) optional list of labels to build_flags() targets to exclude.
       **kwargs: All other arguments are passed to rust_binary().
    """
    binary_name = "{}_bin".format(name)

    new_kwargs = wrap_rust_macro_args_with_build_flags(
        kwargs = kwargs,
        name = name,
        rust_rule_name = "rust_binary",
        build_flags = build_flags,
        disable_build_flags = disable_build_flags,
        target_type = "rust_executable",
    )

    visibility = new_kwargs.pop("visibility", None)
    target_compatible_with = new_kwargs.pop("target_compatible_with", None)
    if target_compatible_with == None:
        target_compatible_with = HOST_OS_CONSTRAINTS
    tags = (new_kwargs.pop("tags", None) or []) + ["manual"]
    rust_binary(
        name = binary_name,
        tags = tags,
        target_compatible_with = target_compatible_with,
        visibility = ["//visibility:private"],
        **new_kwargs
    )

    host_test(
        name = name,
        binary = binary_name,
        target_compatible_with = target_compatible_with,
        visibility = visibility,
    )

def _platform_transition_impl(_settings, attr):
    return {
        "//command_line_option:features": [],
        "//command_line_option:platforms": str(attr.test_platform),
        "@fuchsia_rules_common//build_flags:enabled_features": [],
    }

_platform_transition = transition(
    implementation = _platform_transition_impl,
    inputs = [],
    outputs = [
        "//command_line_option:features",
        "//command_line_option:platforms",
        "@fuchsia_rules_common//build_flags:enabled_features",
    ],
)

_ProcMacroBuildFlagsInfo = provider(
    doc = "Carries optional BuildFlagsListInfo from slow-path proc-macro targets.",
    fields = {"list_info": "BuildFlagsListInfo | None"},
)

def _collect_proc_macro_build_flags_aspect_impl(_target, ctx):
    for attr_name in ("crate", "shared_library", "actual"):
        attr_val = getattr(ctx.rule.attr, attr_name, None)
        if not attr_val:
            continue
        targets = attr_val if type(attr_val) == "list" else [attr_val]
        for t in targets:
            if _ProcMacroBuildFlagsInfo in t:
                return [t[_ProcMacroBuildFlagsInfo]]
    bf_target = getattr(ctx.rule.attr, "rustc_build_flags_target", None)
    if bf_target != None and BuildFlagsListInfo in bf_target:
        return [_ProcMacroBuildFlagsInfo(list_info = bf_target[BuildFlagsListInfo])]
    return [_ProcMacroBuildFlagsInfo(list_info = None)]

_collect_proc_macro_build_flags_aspect = aspect(
    doc = "Reads BuildFlagsListInfo from a proc-macro target's flag files.",
    implementation = _collect_proc_macro_build_flags_aspect_impl,
    provides = [_ProcMacroBuildFlagsInfo],
    attr_aspects = ["crate", "shared_library", "actual"],
)

def _verify_proc_macro_lto_exclusion_impl(ctx):
    default_opt_label = Label("//build/config:default_optimize")
    no_lto_opt_label = Label("//build/config:default_optimize_without_lto")
    inspected_slow_path = False

    for target in ctx.attr.proc_macro_targets:
        labels = target[BuildFlagsLabelsInfo].labels
        if default_opt_label in labels:
            fail(
                "Expected {} absent on proc-macro {} under {}, got {}".format(
                    default_opt_label,
                    target.label,
                    ctx.attr.test_platform,
                    labels,
                ),
            )
        if ctx.attr.expect_default_optimize:
            if no_lto_opt_label not in labels:
                fail(
                    "Expected {} in BuildFlagsLabelsInfo on {} under {}, got {}".format(
                        no_lto_opt_label,
                        target.label,
                        ctx.attr.test_platform,
                        labels,
                    ),
                )
        elif no_lto_opt_label in labels:
            fail(
                "Expected {} disabled in BuildFlagsLabelsInfo on {} under {}, got {}".format(
                    no_lto_opt_label,
                    target.label,
                    ctx.attr.test_platform,
                    labels,
                ),
            )

        list_info = target[_ProcMacroBuildFlagsInfo].list_info
        if list_info == None:
            continue

        inspected_slow_path = True
        default_labels = [info.label for info in list_info.default_infos]
        all_labels = [info.label for info in list_info.infos]
        default_rustflags = [flag for info in list_info.default_infos for flag in info.rustflags]
        all_rustflags = [flag for info in list_info.infos for flag in info.rustflags]

        if default_opt_label in default_labels or default_opt_label in all_labels:
            fail(
                "Expected {} absent on proc-macro under {}, got default_labels={}, all_labels={}".format(
                    default_opt_label,
                    ctx.attr.test_platform,
                    default_labels,
                    all_labels,
                ),
            )
        if ctx.attr.expect_default_optimize:
            if no_lto_opt_label not in default_labels or no_lto_opt_label not in all_labels:
                fail(
                    "Expected {} in proc-macro BuildFlagsListInfo under {} (default_labels={}, all_labels={})".format(
                        no_lto_opt_label,
                        ctx.attr.test_platform,
                        default_labels,
                        all_labels,
                    ),
                )
            for flag in ctx.attr.expected_present_rustflags:
                if flag not in default_rustflags:
                    fail(
                        "Expected {} in proc-macro default_rustflags under {}, got {}".format(
                            flag,
                            ctx.attr.test_platform,
                            default_rustflags,
                        ),
                    )
        elif no_lto_opt_label in default_labels or no_lto_opt_label in all_labels:
            fail(
                "Expected {} to be disabled on proc-macro under {}, got default_labels={}, all_labels={}".format(
                    no_lto_opt_label,
                    ctx.attr.test_platform,
                    default_labels,
                    all_labels,
                ),
            )

        for flag in ctx.attr.expected_stripped_rustflags:
            if flag in default_rustflags or flag in all_rustflags:
                fail(
                    "Expected LTO flag {} stripped from proc-macro under {}, got default_rustflags={}, all_rustflags={}".format(
                        flag,
                        ctx.attr.test_platform,
                        default_rustflags,
                        all_rustflags,
                    ),
                )

    if not inspected_slow_path:
        fail("Expected at least one slow-path proc-macro target in {}".format(ctx.label))

    proc_macro_files = depset(transitive = [t[DefaultInfo].files for t in ctx.attr.proc_macro_targets])
    output = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(
        output = output,
        content = "#!/bin/sh\nexit 0\n",
        is_executable = True,
    )
    return [
        DefaultInfo(
            files = depset([output], transitive = [proc_macro_files]),
            executable = output,
            runfiles = ctx.runfiles(files = [output], transitive_files = proc_macro_files),
        ),
    ]

_verify_proc_macro_lto_exclusion_bin = rule(
    doc = "Asserts proc-macro build_flags() LTO exclusion under an LTO optimize mode.",
    implementation = _verify_proc_macro_lto_exclusion_impl,
    executable = True,
    attrs = {
        "proc_macro_targets": attr.label_list(
            doc = "Proc-macro targets to transition and inspect for LTO exclusion.",
            mandatory = True,
            aspects = [
                collect_build_flags_labels_aspect,
                _collect_proc_macro_build_flags_aspect,
            ],
            cfg = _platform_transition,
        ),
        "test_platform": attr.label(
            doc = "Label of the LTO host platform under test.",
            mandatory = True,
            providers = [platform_common.PlatformInfo],
        ),
        "expect_default_optimize": attr.bool(
            doc = "Whether //build/config:default_optimize_without_lto is expected in final labels.",
            default = True,
        ),
        "expected_present_rustflags": attr.string_list(
            doc = "Rustflags expected on default_optimize_without_lto.",
            default = [],
        ),
        "expected_stripped_rustflags": attr.string_list(
            doc = "LTO rustflags expected to be stripped from proc-macro targets.",
            default = [],
        ),
        "_allowlist_function_transition": attr.label(
            default = "@bazel_tools//tools/allowlists/function_transition_allowlist",
        ),
    },
)

def verify_proc_macro_lto_exclusion_test(name, **kwargs):
    """Verify proc-macro compilation and flag filtering under an LTO optimize mode.

    Args:
      name: (string) Name of the generated host_test() target.
      **kwargs: Additional attributes forwarded to the test binary rule.
    """
    bin_name = name + "_bin"
    visibility = kwargs.pop("visibility", None)
    target_compatible_with = kwargs.pop("target_compatible_with", None)
    if target_compatible_with == None:
        target_compatible_with = HOST_OS_CONSTRAINTS
    _verify_proc_macro_lto_exclusion_bin(
        name = bin_name,
        tags = ["manual"],
        target_compatible_with = target_compatible_with,
        testonly = True,
        visibility = ["//visibility:private"],
        **kwargs
    )
    host_test(
        name = name,
        binary = ":" + bin_name,
        target_compatible_with = target_compatible_with,
        visibility = visibility,
    )

_ExecResponseFileFlagsInfo = provider(
    doc = "Captures emitted default response-file flags from an exec target.",
    fields = {
        "has_default_response_file": "(bool) Whether .rust_default_compile.build_flags was emitted.",
        "default_flags": "(list[string]) Flags emitted in .rust_default_compile.build_flags.",
    },
)

def _collect_exec_response_file_flags_aspect_impl(_target, ctx):
    for attr_name in ("crate", "shared_library", "actual"):
        attr_val = getattr(ctx.rule.attr, attr_name, None)
        if not attr_val:
            continue
        targets = attr_val if type(attr_val) == "list" else [attr_val]
        for t in targets:
            if _ExecResponseFileFlagsInfo in t:
                return [t[_ExecResponseFileFlagsInfo]]

    bf_target = getattr(ctx.rule.attr, "rustc_build_flags_target", None)
    if bf_target != None and ResponseFileContentInfo in bf_target:
        for path, flags in bf_target[ResponseFileContentInfo].files.items():
            if path.endswith(".rust_default_compile.build_flags"):
                return [
                    _ExecResponseFileFlagsInfo(
                        has_default_response_file = True,
                        default_flags = list(flags),
                    ),
                ]
    return [
        _ExecResponseFileFlagsInfo(
            has_default_response_file = False,
            default_flags = [],
        ),
    ]

_collect_exec_response_file_flags_aspect = aspect(
    doc = "Collects emitted default response-file flags from rustc_build_flags_target.",
    implementation = _collect_exec_response_file_flags_aspect_impl,
    attr_aspects = ["crate", "shared_library", "actual"],
    provides = [_ExecResponseFileFlagsInfo],
)

def _verify_exec_build_flags_bin_impl(ctx):
    actual_labels = ctx.attr.exec_target[BuildFlagsLabelsInfo].labels
    failures = []

    seen_labels = {}
    for label in actual_labels:
        seen_labels[label] = seen_labels.get(label, 0) + 1
    duplicate_labels = [label for label, count in seen_labels.items() if count > 1]
    if duplicate_labels:
        failures.append("Duplicate build_flags labels {} in exec {}".format(
            duplicate_labels,
            actual_labels,
        ))

    prev_index = -1
    prev_label = None
    for expected_target in ctx.attr.expected_ordered_labels:
        expected_label = expected_target[BuildFlagsInfo].label
        if expected_label not in actual_labels:
            failures.append("Expected build_flags label {} not found in exec {}".format(
                expected_label,
                actual_labels,
            ))
            continue
        idx = actual_labels.index(expected_label)
        if idx <= prev_index:
            failures.append(
                "Expected build_flags label {} (index {}) to appear after {} (index {}) in exec {}".format(
                    expected_label,
                    idx,
                    prev_label,
                    prev_index,
                    actual_labels,
                ),
            )
        prev_index = idx
        prev_label = expected_label

    for unexpected_target in ctx.attr.unexpected_labels:
        unexpected_label = unexpected_target[BuildFlagsInfo].label
        if unexpected_label in actual_labels:
            failures.append("Unexpected build_flags label {} found in exec {}".format(
                unexpected_label,
                actual_labels,
            ))

    if ctx.attr.unexpected_default_response_flags:
        resp_info = ctx.attr.exec_target[_ExecResponseFileFlagsInfo]
        if not resp_info.has_default_response_file:
            failures.append("Expected emitted .rust_default_compile.build_flags on exec target")
        else:
            for unexpected_flag in ctx.attr.unexpected_default_response_flags:
                if unexpected_flag in resp_info.default_flags:
                    failures.append("Unexpected flag {} in .rust_default_compile.build_flags: {}".format(
                        unexpected_flag,
                        resp_info.default_flags,
                    ))

    if failures:
        fail("Final exec build_flags mismatch on {}:\n  {}".format(
            ctx.attr.exec_target.label,
            "\n  ".join(failures),
        ))

    output = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(
        output = output,
        content = "#!/bin/sh\nexit 0\n",
        is_executable = True,
    )
    return [
        DefaultInfo(
            files = depset([output] + ctx.files.exec_target),
            executable = output,
            runfiles = ctx.runfiles(files = [output] + ctx.files.exec_target),
        ),
    ]

_verify_exec_build_flags_bin = rule(
    doc = "Asserts ordered presence and absence of build_flags() labels on an exec target.",
    implementation = _verify_exec_build_flags_bin_impl,
    executable = True,
    attrs = {
        "exec_target": attr.label(
            doc = "Target transitioned into the exec configuration.",
            mandatory = True,
            cfg = "exec",
            aspects = [
                collect_build_flags_labels_aspect,
                _collect_exec_response_file_flags_aspect,
            ],
        ),
        "expected_ordered_labels": attr.label_list(
            doc = "build_flags() targets that must be applied in exec config, in this relative order.",
            providers = [BuildFlagsInfo],
            default = [],
        ),
        "unexpected_labels": attr.label_list(
            doc = "build_flags() targets that must not be applied in exec config.",
            providers = [BuildFlagsInfo],
            default = [],
        ),
        "unexpected_default_response_flags": attr.string_list(
            doc = "Flags that must be omitted from the exec target's emitted .rust_default_compile.build_flags response file.",
            default = [],
        ),
    },
)

def verify_exec_build_flags_test(
        name,
        exec_target,
        *,
        expected_ordered_labels = [],
        unexpected_labels = [],
        unexpected_default_response_flags = [],
        target_compatible_with = None,
        visibility = None):
    """Define a host test asserting build_flags() applied to an exec-transitioned target.

    Args:
        name: (string) Name of the host_test() target.
        exec_target: (label) Target compiled in the exec configuration.
        expected_ordered_labels: (list[label]) `build_flags` labels expected in order.
        unexpected_labels: (list[label]) `build_flags` labels expected to be absent.
        unexpected_default_response_flags: (list[string]) Flags expected to be
            omitted from `.rust_default_compile.build_flags`.
        target_compatible_with: (Optional[list[string]]) Platform constraints.
            Defaults to HOST_OS_CONSTRAINTS.
        visibility: (Optional[list[string]]) Visibility of the host_test() target.
    """
    bin_name = name + "_bin"
    if target_compatible_with == None:
        target_compatible_with = HOST_OS_CONSTRAINTS
    _verify_exec_build_flags_bin(
        name = bin_name,
        tags = ["manual"],
        target_compatible_with = target_compatible_with,
        testonly = True,
        visibility = ["//visibility:private"],
        exec_target = exec_target,
        expected_ordered_labels = expected_ordered_labels,
        unexpected_labels = unexpected_labels,
        unexpected_default_response_flags = unexpected_default_response_flags,
    )
    host_test(
        name = name,
        binary = ":" + bin_name,
        target_compatible_with = target_compatible_with,
        visibility = visibility,
    )

_RustcActionArgvInfo = provider(
    doc = "Captures Rustc action argv lists from a target for host_test verification.",
    fields = {"argvs": "List[List[str]]: argv lists of Rustc actions on the target."},
)

def _collect_rustc_action_argv_aspect_impl(target, _ctx):
    return [
        _RustcActionArgvInfo(
            argvs = [a.argv for a in target.actions if a.mnemonic == "Rustc"],
        ),
    ]

_collect_rustc_action_argv_aspect = aspect(
    doc = "Collects Rustc action argv lists from a target.",
    implementation = _collect_rustc_action_argv_aspect_impl,
    provides = [_RustcActionArgvInfo],
)

def _verify_rustc_action_argv_bin_impl(ctx):
    argvs = ctx.attr.target_under_test[_RustcActionArgvInfo].argvs
    failures = []
    if len(argvs) != 1:
        failures.append(
            "Expected 1 Rustc action on {}, got {}".format(
                ctx.attr.target_under_test.label,
                len(argvs),
            ),
        )
    else:
        argv = argvs[0]
        for expected in ctx.attr.expected_argv_substrings:
            if not any([expected in arg for arg in argv]):
                failures.append(
                    "Expected substring '{}' in Rustc argv for {}: {}".format(
                        expected,
                        ctx.attr.target_under_test.label,
                        argv,
                    ),
                )
        for unexpected in ctx.attr.unexpected_argv_substrings:
            if any([unexpected in arg for arg in argv]):
                failures.append(
                    "Did not expect substring '{}' in Rustc argv for {}: {}".format(
                        unexpected,
                        ctx.attr.target_under_test.label,
                        argv,
                    ),
                )

    if ctx.attr.expected_default_response_flags:
        resp_info = ctx.attr.target_under_test[_ExecResponseFileFlagsInfo]
        if not resp_info.has_default_response_file:
            failures.append(
                "Expected emitted .rust_default_compile.build_flags on {}".format(
                    ctx.attr.target_under_test.label,
                ),
            )
        else:
            for expected_flag in ctx.attr.expected_default_response_flags:
                if expected_flag not in resp_info.default_flags:
                    failures.append(
                        "Expected flag {} in .rust_default_compile.build_flags for {}: {}".format(
                            expected_flag,
                            ctx.attr.target_under_test.label,
                            resp_info.default_flags,
                        ),
                    )

    if failures:
        fail("Rustc argv assertion failed on {}:\n  {}".format(
            ctx.attr.target_under_test.label,
            "\n  ".join(failures),
        ))

    output = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(
        output = output,
        content = "#!/bin/sh\nexit 0\n",
        is_executable = True,
    )
    return [
        DefaultInfo(
            files = depset([output]),
            executable = output,
            runfiles = ctx.runfiles(files = [output]),
        ),
    ]

_verify_rustc_action_argv_bin = rule(
    doc = "Asserts expected and unexpected substrings in a target's Rustc action argv and default response file.",
    implementation = _verify_rustc_action_argv_bin_impl,
    executable = True,
    attrs = {
        "expected_argv_substrings": attr.string_list(
            doc = "Substrings that must appear in at least one Rustc action argv entry.",
            default = [],
        ),
        "expected_default_response_flags": attr.string_list(
            doc = "Flags that must appear in the target's emitted .rust_default_compile.build_flags response file.",
            default = [],
        ),
        "target_under_test": attr.label(
            doc = "Rust target whose Rustc action argv is inspected.",
            mandatory = True,
            aspects = [
                _collect_rustc_action_argv_aspect,
                _collect_exec_response_file_flags_aspect,
            ],
        ),
        "unexpected_argv_substrings": attr.string_list(
            doc = "Substrings that must not appear in any Rustc action argv entry.",
            default = [],
        ),
    },
)

def verify_rustc_action_argv_test(
        name,
        target_under_test,
        *,
        expected_argv_substrings = [],
        expected_default_response_flags = [],
        unexpected_argv_substrings = [],
        target_compatible_with = None,
        visibility = None):
    """Define a host_test asserting substrings in `target_under_test`'s Rustc argv.

    Args:
        name: (string) Name of the generated host_test() target.
        target_under_test: (label) Rust target whose Rustc action argv is inspected.
        expected_argv_substrings: (list[string]) Substrings required in Rustc argv.
        expected_default_response_flags: (list[string]) Exact flags required in
            `.rust_default_compile.build_flags` when present.
        unexpected_argv_substrings: (list[string]) Substrings forbidden in Rustc argv.
        target_compatible_with: (Optional[list[string]]) Platform constraints.
            Defaults to HOST_OS_CONSTRAINTS.
        visibility: (Optional[list[string]]) Visibility of the host_test() target.
    """
    bin_name = name + "_bin"
    if target_compatible_with == None:
        target_compatible_with = HOST_OS_CONSTRAINTS
    _verify_rustc_action_argv_bin(
        name = bin_name,
        tags = ["manual"],
        target_compatible_with = target_compatible_with,
        testonly = True,
        visibility = ["//visibility:private"],
        target_under_test = target_under_test,
        expected_argv_substrings = expected_argv_substrings,
        expected_default_response_flags = expected_default_response_flags,
        unexpected_argv_substrings = unexpected_argv_substrings,
    )
    host_test(
        name = name,
        binary = ":" + bin_name,
        target_compatible_with = target_compatible_with,
        visibility = visibility,
    )
