# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Link-only prebuilt Clang C++ toolchain config for update-rustc-third-party.

This toolchain intentionally configures only link and archiver actions for
building the pure-Rust `cargo-gnaw` binary without depending on the main
Fuchsia C++ toolchain configuration. It does not stage C/C++ headers,
`cxx_builtin_include_directories`, or `-MMD` dependency_file handling, so if
`cargo-gnaw` ever gains a C/C++ library dependency or a `cc`-crate `build.rs`,
those compile-action inputs and features must be added here (or in BUILD.bazel).
"""

load("@rules_cc//cc:action_names.bzl", "ACTION_NAMES")
load(
    "@rules_cc//cc:cc_toolchain_config_lib.bzl",
    "feature",
    "flag_group",
    "flag_set",
    "tool_path",
)
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/toolchains:cc_toolchain_config_info.bzl", "CcToolchainConfigInfo")

visibility("private")

def _cc_toolchain_config_impl(ctx):
    tool_paths = [
        tool_path(name = "ar", path = "clang_toolchain/bin/llvm-ar"),
        tool_path(name = "cpp", path = "clang_toolchain/bin/clang"),
        tool_path(name = "gcc", path = "clang_toolchain/bin/clang"),
        tool_path(name = "gcov", path = "clang_toolchain/bin/llvm-cov"),
        tool_path(name = "ld", path = "clang_toolchain/bin/clang"),
        tool_path(name = "nm", path = "clang_toolchain/bin/llvm-nm"),
        tool_path(name = "objdump", path = "clang_toolchain/bin/llvm-objdump"),
        tool_path(name = "strip", path = "clang_toolchain/bin/llvm-strip"),
    ]

    link_actions = [
        ACTION_NAMES.cpp_link_executable,
        ACTION_NAMES.cpp_link_dynamic_library,
        ACTION_NAMES.cpp_link_nodeps_dynamic_library,
    ]

    default_link_flags_feature = feature(
        name = "default_link_flags",
        enabled = True,
        flag_sets = [
            flag_set(
                actions = link_actions,
                flag_groups = [
                    flag_group(
                        flags = [
                            "--target=x86_64-unknown-linux-gnu",
                            "--sysroot=linux_sysroot",
                            "-fuse-ld=lld",
                            "-rtlib=compiler-rt",
                            "-unwindlib=libunwind",
                            "-static-libgcc",
                            "-no-canonical-prefixes",
                        ],
                    ),
                ],
            ),
        ],
    )

    supports_pic_feature = feature(
        name = "supports_pic",
        enabled = True,
    )

    pic_feature = feature(
        name = "pic",
        enabled = True,
        flag_sets = [
            flag_set(
                actions = [
                    ACTION_NAMES.cpp_link_dynamic_library,
                    ACTION_NAMES.cpp_link_nodeps_dynamic_library,
                ],
                flag_groups = [
                    flag_group(flags = ["-fPIC"]),
                ],
            ),
            flag_set(
                actions = [ACTION_NAMES.cpp_link_executable],
                flag_groups = [
                    flag_group(flags = ["-fPIE", "-pie"]),
                ],
            ),
        ],
    )

    return cc_common.create_cc_toolchain_config_info(
        ctx = ctx,
        abi_libc_version = "local",
        abi_version = "local",
        action_configs = [],
        builtin_sysroot = "linux_sysroot",
        compiler = "clang",
        features = [
            default_link_flags_feature,
            supports_pic_feature,
            pic_feature,
        ],
        host_system_name = "x86_64-unknown-linux-gnu",
        target_cpu = "k8",
        target_libc = "glibc",
        target_system_name = "x86_64-unknown-linux-gnu",
        tool_paths = tool_paths,
        toolchain_identifier = "update_rustc_third_party_clang_linux_x64",
    )

cc_toolchain_config = rule(
    doc = "Configures a link-only prebuilt Clang C++ toolchain for update-rustc-third-party.",
    implementation = _cc_toolchain_config_impl,
    attrs = {},
    provides = [CcToolchainConfigInfo],
)
