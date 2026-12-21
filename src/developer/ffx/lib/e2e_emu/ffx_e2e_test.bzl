# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel macro for end-to-end testing of ffx tools using `e2e_emu`."""

load("@fuchsia_build_config//:defs.bzl", "build_config")
load(
    "//build/bazel/debug_symbols:aspects.bzl",
    "DebugSymbolManifestInfo",
    "collect_debug_symbols_manifest_aspect",
)
load(
    "//build/bazel/platforms/transitions:transitions.bzl",
    "host_to_fuchsia_platform_transition",
    "host_to_fuchsia_sdk_transition",
)
load("//build/bazel/rules/host_tests:host_rustc_test.bzl", "host_rustc_test")
load("//build/bazel/rules/host_tests:host_test_data.bzl", "FuchsiaHostTestDataInfo")
load("//build/bazel/rules/host_tests:test_tags.bzl", "E2E_TAG", "NEEDS_ASSEMBLY_TAG")

visibility([
    "//src/developer/ffx/...",
    "//src/memory/tools/dupefinder/tests/e2e",
])

_DEFAULT_PRODUCT_BUNDLE = "//src/developer/ffx/lib/e2e_emu:default_ffx_e2e_emu_product"
_DEFAULT_PACKAGE_REPOSITORY = "//src/developer/ffx/lib/e2e_emu:empty_package_repository"

def _ffx_e2e_test_data_impl(ctx):
    # Materialize GN-built fvm and zbi into bazel-out/ so runtime symlinks
    # remain valid if external/ is replanted.
    fvm_out = ctx.actions.declare_file(ctx.label.name + "/emu-tools/fvm")
    zbi_out = ctx.actions.declare_file(ctx.label.name + "/emu-tools/zbi")
    for src, dst, name in [
        (ctx.file._fvm, fvm_out, "Fvm"),
        (ctx.file._zbi, zbi_out, "Zbi"),
    ]:
        ctx.actions.run_shell(
            inputs = [src],
            outputs = [dst],
            command = 'cp -Lf "$1" "$2" && chmod +x "$2"',
            arguments = [src.path, dst.path],
            mnemonic = "CopyFfxE2e" + name,
            execution_requirements = {
                "local": "1",
                "no-remote": "1",
            },
        )

    overrides_json = ctx.actions.declare_file(ctx.label.name + "/sdk_overrides.json")
    overrides = {
        "aemu_internal": "emu-tools/aemu_internal/emulator",
        "crosvm_internal": "emu-tools/crosvm_internal/crosvm",
        "fvm": "emu-tools/fvm",
        "qemu_internal": "emu-tools/qemu_internal/bin/qemu-system-x86_64",
        "uefi_internal_arm64": "emu-tools/uefi_internal_arm64/QEMU_EFI.fd",
        "uefi_internal_x64": "emu-tools/uefi_internal_x64/OVMF_CODE.fd",
        "zbi": "emu-tools/zbi",
    }
    ctx.actions.write(overrides_json, json.encode_indent(overrides) + "\n")

    # Collect unstripped binaries from product_bundle and package_repository
    # to build a runtime-relative .build-id directory and symbol-index.json.
    pb_depsets = [
        target[DebugSymbolManifestInfo].unstripped_binaries
        for target in ctx.attr.product_bundle + ctx.attr.package_repository
    ]
    unstripped_binaries = depset(transitive = pb_depsets)

    symbol_index_json = ctx.actions.declare_file(ctx.label.name + "/symbol-index/symbol-index.json")
    build_id_dir = ctx.actions.declare_directory(ctx.label.name + "/symbol-index/.build-id")
    sym_args = ctx.actions.args()
    sym_args.add("--output-json", symbol_index_json.path)
    sym_args.add("--output-build-id-dir", build_id_dir.path)
    sym_args.add("--build-id-dir-entry", ".build-id")
    sym_args.add("--build-id-dir-entry", "clang/.build-id")
    sym_args.add("--build-id-dir-entry", "rust/.build-id")
    sym_args.add_all(unstripped_binaries, before_each = "--binary")

    ctx.actions.run(
        executable = ctx.executable._generate_symbol_index,
        inputs = unstripped_binaries,
        outputs = [symbol_index_json, build_id_dir],
        arguments = [sym_args],
        mnemonic = "GenerateFfxE2eSymbolIndex",
        progress_message = "Generating ffx e2e symbol index for %s" % ctx.label.name,
    )

    pb_files = ctx.files.product_bundle
    if not pb_files:
        fail("product_bundle %s produced no files" % ctx.attr.product_bundle[0].label)

    repo_files = ctx.files.package_repository
    if not repo_files:
        fail("package_repository %s produced no files" % ctx.attr.package_repository[0].label)

    dest_map = {
        "emu-tools/aemu_internal": ctx.file._aemu_internal,
        "emu-tools/crosvm_internal": ctx.file._crosvm_internal,
        "emu-tools/fvm": fvm_out,
        "emu-tools/qemu_internal": ctx.file._qemu_internal,
        "emu-tools/uefi_internal_arm64": ctx.file._uefi_internal_arm64,
        "emu-tools/uefi_internal_x64": ctx.file._uefi_internal_x64,
        "emu-tools/zbi": zbi_out,
        "sdk_overrides.json": overrides_json,
        "symbol-index/.build-id": build_id_dir,
        "symbol-index/clang/.build-id": ctx.file._clang_debug_symbols,
        "symbol-index/rust/.build-id": ctx.file._rust_debug_symbols,
        "symbol-index/symbol-index.json": symbol_index_json,
        ctx.attr.package_repository_dir: repo_files[0],
        ctx.attr.product_bundle_dir: pb_files[0],
    }

    # Expose files only through FuchsiaHostTestDataInfo so host_test() does
    # not also stage them into *.runfiles/.
    return [
        DefaultInfo(),
        FuchsiaHostTestDataInfo(
            label = ctx.label,
            files = dest_map,
        ),
    ]

_ffx_e2e_test_data = rule(
    doc = "Stages product bundle, emulator tools, and symbol index as FuchsiaHostTestDataInfo.",
    implementation = _ffx_e2e_test_data_impl,
    provides = [DefaultInfo, FuchsiaHostTestDataInfo],
    attrs = {
        "product_bundle": attr.label(
            doc = "The fuchsia_product_bundle() target for the emulator.",
            mandatory = True,
            aspects = [collect_debug_symbols_manifest_aspect],
            cfg = host_to_fuchsia_sdk_transition,
        ),
        "package_repository": attr.label(
            doc = "The ffx_e2e_package_repository() target for debug symbol collection.",
            mandatory = True,
            aspects = [collect_debug_symbols_manifest_aspect],
            cfg = host_to_fuchsia_platform_transition,
        ),
        "package_repository_dir": attr.string(
            doc = "Runtime directory path where the package repository is staged.",
            mandatory = True,
        ),
        "product_bundle_dir": attr.string(
            doc = "Runtime directory path where the product bundle is staged.",
            mandatory = True,
        ),
        "_aemu_internal": attr.label(
            default = Label("//build/prebuilt/third_party/android/aemu/release-gfxstream:femu"),
            allow_single_file = True,
        ),
        "_clang_debug_symbols": attr.label(
            default = Label("//build/prebuilt/third_party/clang/debug_symbols:clang_debug_symbols"),
            allow_single_file = True,
        ),
        "_crosvm_internal": attr.label(
            default = Label("//build/prebuilt/third_party/crosvm:crosvm_internal"),
            allow_single_file = True,
        ),
        "_fvm": attr.label(
            default = Label("@gn_targets//toolchain_host_%s/src/storage/bin/fvm:fvm" % build_config.host_arch),
            allow_single_file = True,
        ),
        "_generate_symbol_index": attr.label(
            default = Label("//src/developer/ffx/lib/e2e_emu:generate_symbol_index"),
            executable = True,
            cfg = "exec",
        ),
        "_host_tools": attr.label_list(
            default = [Label("//src/developer/ffx/plugins/log:ffx_log_tool_test_data")],
        ),
        "_qemu_internal": attr.label(
            default = Label("//build/prebuilt/third_party/qemu:qemu"),
            allow_single_file = True,
        ),
        "_rust_debug_symbols": attr.label(
            default = Label("//build/prebuilt/third_party/rust:rust_debug_symbols"),
            allow_single_file = True,
        ),
        "_uefi_internal_arm64": attr.label(
            default = Label("//build/prebuilt/third_party/edk2:uefi_internal_arm64"),
            allow_single_file = True,
        ),
        "_uefi_internal_x64": attr.label(
            default = Label("//build/prebuilt/third_party/edk2:uefi_internal_x64"),
            allow_single_file = True,
        ),
        "_zbi": attr.label(
            default = Label("@gn_targets//toolchain_host_%s/zircon/tools/zbi:zbi" % build_config.host_arch),
            allow_single_file = True,
        ),
    },
)

def ffx_e2e_test(
        *,
        name,
        product_bundle = _DEFAULT_PRODUCT_BUNDLE,
        package_repository = _DEFAULT_PACKAGE_REPOSITORY,
        env = [],
        deps = [],
        test_data = [],
        test_args = [],
        visibility = None,
        **kwargs):
    """Defines an end-to-end host Rust test for ffx tools using `e2e_emu`.

    Args:
      name: (string) Target name for the host_test().
      product_bundle: (label) Optional product bundle label. Defaults to
        `//src/developer/ffx/lib/e2e_emu:default_ffx_e2e_emu_product`.
      package_repository: (label) Optional ffx_e2e_package_repository() label.
        Defaults to `//src/developer/ffx/lib/e2e_emu:empty_package_repository`.
      env: (list[string]) Optional list of `"KEY=VALUE"` strings to pass to
        the host test environment.
      deps: (list[label]) Rust dependencies; `//src/developer/ffx/lib/e2e_emu`
        is added automatically.
      test_data: (list[label]) Additional host_test_data() dependencies.
      test_args: (list[string]) Additional arguments passed to the test binary.
      visibility: (list[string]) Visibility of the generated host_test() target.
      **kwargs: Additional arguments forwarded to `host_rustc_test()`.
    """
    pb_dir = name + "_product_bundle"
    repo_dir = name + "_package_repository"
    data_label = name + "_emulator_data"
    target_compatible_with = kwargs.pop(
        "target_compatible_with",
        ["@platforms//os:linux"],
    )
    tags = list(kwargs.pop("tags", []))
    if NEEDS_ASSEMBLY_TAG not in tags:
        tags.append(NEEDS_ASSEMBLY_TAG)
    if E2E_TAG not in tags:
        tags.append(E2E_TAG)

    _ffx_e2e_test_data(
        name = data_label,
        testonly = True,
        package_repository = package_repository,
        package_repository_dir = repo_dir,
        product_bundle = product_bundle,
        product_bundle_dir = pb_dir,
        target_compatible_with = target_compatible_with,
        visibility = ["//visibility:private"],
    )

    e2e_env_args = [
        "env PRODUCT_BUNDLE_PATH=" + pb_dir,
        "env SYMBOL_INDEX_PATH=symbol-index/symbol-index.json",
        "env PACKAGE_REPOSITORY_PATH=" + repo_dir,
        "env FFX_SDK_OVERRIDES_PATH=sdk_overrides.json",
    ] + ["env " + var for var in env]

    host_rustc_test(
        name = name,
        deps = ["//src/developer/ffx/lib/e2e_emu"] + deps,
        test_data = [
            ":" + data_label,
            "//src/developer/ffx:suite_test_data",
        ] + test_data,
        test_args = e2e_env_args + test_args,
        tags = tags,
        target_compatible_with = target_compatible_with,
        visibility = visibility,
        **kwargs
    )
