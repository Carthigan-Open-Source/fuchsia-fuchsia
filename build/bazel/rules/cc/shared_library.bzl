# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared library rules for Fuchsia."""

load(
    "@fuchsia_rules_common//:transition_utils.bzl",
    "FEATURES_LIST_TRANSITION_ATTRS",
    "features_list_transition",
)
load("@rules_cc//cc:defs.bzl", "cc_import")
load("@rules_cc//cc:find_cc_toolchain.bzl", "CC_TOOLCHAIN_ATTRS", "find_cc_toolchain", "use_cc_toolchain")
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_cc//cc/common:cc_shared_library_info.bzl", "CcSharedLibraryInfo")
load(
    "//build/bazel/rules:current_platform_info.bzl",
    "CURRENT_PLATFORM_INFO_ATTRS",
    "get_current_platform_info",
)
load("//build/bazel/rules:golden_files.bzl", "verify_golden_files")
load("//build/bazel/rules/cc:providers.bzl", "PrebuiltLibraryInfo")

visibility([
    "//build/bazel/rules/cc/private",
    "//build/bazel/rules/cc/tests/...",
    "//build/bazel/rules/idk/...",
    "//sdk/lib/c/...",
    "//sdk/lib/ld/...",
    "//src/devices/lib/driver/...",
    "//src/microfuchsia/tee/...",
    "//src/zircon/lib/zircon/...",
    "//third_party/boringssl/...",
])

def _to_clang_cpu(cpu):
    if cpu == "arm64":
        return "aarch64"
    elif cpu == "riscv64":
        return "riscv64"
    elif cpu == "x64":
        return "x86_64"
    else:
        fail("Unknown CPU: %s" % cpu)

def _get_stripped_ifs_file_impl(ctx):
    ifs_file = ctx.attr.prebuilt_library[PrebuiltLibraryInfo].stripped_ifs_file
    if not ifs_file:
        fail("`stripped_ifs_file` must not be empty")
    return [DefaultInfo(files = depset([ifs_file]))]

_get_stripped_ifs_file = rule(
    doc = "Simply declares the `stripped_ifs_file` from the `PrebuiltLibraryInfo` " +
          "provider as an output. This allows use of this file in macros.",
    implementation = _get_stripped_ifs_file_impl,
    attrs = {
        "prebuilt_library": attr.label(
            doc = "The prebuilt library target",
            mandatory = True,
            providers = [PrebuiltLibraryInfo],
        ),
    },
)

def _generate_link_stub_and_unstripped_ifs(ctx, shared_library):
    # For convenience, the IFS file name should match the name of the link stub.
    link_stub_name = shared_library.basename
    link_stub_extension = shared_library.extension
    ifs_file_name_base = link_stub_name.removesuffix(link_stub_extension)

    unstripped_ifs_output = ctx.actions.declare_file(ifs_file_name_base + "full_ifs.ifs")
    link_stub_output = ctx.actions.declare_file("link_stub/" + link_stub_name)

    args = ctx.actions.args()
    args.add("--write-if-changed")
    args.add("--output-ifs", unstripped_ifs_output)
    args.add("--output-elf", link_stub_output)
    args.add(shared_library)

    ctx.actions.run(
        inputs = [shared_library],
        outputs = [unstripped_ifs_output, link_stub_output],
        executable = ctx.executable._llvm_ifs,
        arguments = [args],
        mnemonic = "LlvmIfs",
        progress_message = "Generating link stub and IFS file for %{label}",
    )

    return link_stub_output, unstripped_ifs_output

def _generate_link_stubs_for_shared_library_impl(ctx):
    shared_library = ctx.file.shared_library
    link_stub_output, unstripped_ifs_output = _generate_link_stub_and_unstripped_ifs(
        ctx,
        shared_library,
    )

    ifs_file_name_base = shared_library.basename.removesuffix(shared_library.extension)
    stripped_ifs_output = ctx.actions.declare_file(ifs_file_name_base + "ifs")

    strip_args = ctx.actions.args()
    strip_args.add("--strip-undefined")
    strip_args.add("--strip-ifs-target")
    strip_args.add("--strip-needed")
    strip_args.add("--strip-size")
    strip_args.add(unstripped_ifs_output)
    strip_args.add("--output-ifs", stripped_ifs_output)

    ctx.actions.run(
        inputs = [unstripped_ifs_output],
        outputs = [stripped_ifs_output],
        executable = ctx.executable._llvm_ifs,
        arguments = [strip_args],
        mnemonic = "LlvmIfsStrip",
        progress_message = "Stripping IFS file for %{label}",
    )

    return [
        DefaultInfo(files = depset([
            shared_library,
            link_stub_output,
            unstripped_ifs_output,
            stripped_ifs_output,
        ])),
        PrebuiltLibraryInfo(
            type = "shared",
            debug = shared_library,
            link_lib = link_stub_output,
            unstripped_ifs_file = unstripped_ifs_output,
            stripped_ifs_file = stripped_ifs_output,
        ),
    ]

generate_link_stubs_for_shared_library = rule(
    doc = "Generates link stub `.so` and `.ifs` files for a shared library.",
    implementation = _generate_link_stubs_for_shared_library_impl,
    attrs = {
        "shared_library": attr.label(
            doc = "The shared library file for which to create link stubs.",
            allow_single_file = True,
            providers = [CcSharedLibraryInfo],
            mandatory = True,
        ),
        "_llvm_ifs": attr.label(
            default = "@prebuilt_clang//:bin/llvm-ifs",
            executable = True,
            allow_single_file = True,
            cfg = "exec",
        ),
    },
)

def _merge_library_info_for_shared_library_impl(ctx):
    prebuilt_library_info = ctx.attr.link_stub_info[PrebuiltLibraryInfo]

    if prebuilt_library_info.type != "shared":
        fail("`link_stub_info` must be a shared library.")
    if hasattr(prebuilt_library_info, "stripped"):
        fail("`link_stub_info` must not already contain `stripped`.")

    return [
        DefaultInfo(files = depset(transitive = [
            ctx.attr.link_stub_info[DefaultInfo].files,
            ctx.attr.stripped_binary[DefaultInfo].files,
        ])),
        # LINT.IfChange(prebuilt_library_info)
        PrebuiltLibraryInfo(
            type = prebuilt_library_info.type,
            debug = prebuilt_library_info.debug,
            stripped = ctx.attr.stripped_binary[DefaultInfo].files.to_list()[0],
            link_lib = prebuilt_library_info.link_lib,
            unstripped_ifs_file = prebuilt_library_info.unstripped_ifs_file,
            stripped_ifs_file = prebuilt_library_info.stripped_ifs_file,
        ),
        # LINT.ThenChange(//build/bazel/rules/cc/providers.bzl:prebuilt_library_info)
    ]

_merge_library_info_for_shared_library = rule(
    doc = "Returns a fully populated `PrebuiltLibraryInfo` for a shared library.",
    implementation = _merge_library_info_for_shared_library_impl,
    attrs = {
        "link_stub_info": attr.label(
            doc = "A target containing `PrebuiltLibraryInfo` for the shared library and its stubs.",
            providers = [PrebuiltLibraryInfo],
            mandatory = True,
        ),
        "stripped_binary": attr.label(
            doc = "The stripped binary for the shared library.",
            allow_single_file = True,
            mandatory = True,
        ),
    },
)

def _generate_companion_files_for_shared_library_impl(
        name,
        shared_library,
        testonly,
        visibility):
    link_stubs_target_name = name + ".generate_link_stubs"
    generate_link_stubs_for_shared_library(
        name = link_stubs_target_name,
        shared_library = shared_library,
        testonly = testonly,
    )

    _merge_library_info_for_shared_library(
        name = name,
        link_stub_info = link_stubs_target_name,
        # TODO(https://fxbug.dev/443982549): Use the stripped binary once it is available.
        stripped_binary = shared_library,
        testonly = testonly,
        visibility = visibility,
    )

generate_companion_files_for_shared_library = macro(
    doc = "Generates a link stub, IFS file, and stripped binary for a shared library.",
    implementation = _generate_companion_files_for_shared_library_impl,
    attrs = {
        "shared_library": attr.label(
            doc = "The shared library file for which to create companion files.",
            allow_single_file = True,
            providers = [CcSharedLibraryInfo],
            mandatory = True,
            configurable = False,
        ),
        "testonly": attr.bool(
            doc = "Standard meaning.",
            default = False,
            configurable = False,
        ),
    },
)

# Strip all active variant features so GN's `-novariant-shared` toolchain gets
# the same uninstrumented library as Bazel targets with `exclude_toolchain_tags`.
# LINT.IfChange(novariant_exclude_toolchain_tags)
_NOVARIANT_EXCLUDE_TOOLCHAIN_TAGS = [
    "instrumented",
    "lto",
]
# LINT.ThenChange(//build/bazel_sdk/fuchsia_rules_common/build_flags/variant_defs.bzl:feature_to_implied_gn_tags)

# LINT.IfChange(gn_outputs)
_SharedLibraryGnOutputsInfo = provider(
    doc = "Outputs of a `shared_library_gn_outputs()` target.",
    fields = {
        "stripped": "Stripped shared library File.",
        "unstripped": "Unstripped shared library File.",
        "link_stub": "Link stub File.",
        "unstripped_ifs": "Unstripped IFS File.",
    },
)

def _declare_gn_output_symlinks(ctx, entries):
    outputs = []
    for rel_path, target_file in entries:
        out = ctx.actions.declare_file(ctx.label.name + "/" + rel_path)
        ctx.actions.symlink(output = out, target_file = target_file)
        outputs.append(out)
    return outputs

def _shared_library_gn_outputs_impl(ctx):
    if bool(ctx.attr.shared_library) == bool(ctx.attr.prebuilt_library):
        fail("Exactly one of `shared_library` or `prebuilt_library` must be specified.")

    if ctx.attr.prebuilt_library:
        lib_info = ctx.attr.prebuilt_library[PrebuiltLibraryInfo]
        if lib_info.type != "shared":
            fail("`prebuilt_library` must be a shared library.")
        unstripped = lib_info.debug
        link_lib = lib_info.link_lib
        unstripped_ifs_file = lib_info.unstripped_ifs_file
    else:
        unstripped = ctx.file.shared_library
        link_lib, unstripped_ifs_file = _generate_link_stub_and_unstripped_ifs(
            ctx,
            unstripped,
        )

    lib_name = unstripped.basename

    # Strip the library the same way GN strips the output of its `solink` tool
    # (see //build/toolchain/clang_toolchain.gni).
    stripped = ctx.actions.declare_file(ctx.label.name + "/" + lib_name)
    strip_args = ctx.actions.args()
    strip_args.add("--strip-all")
    strip_args.add(unstripped)
    strip_args.add(stripped)
    ctx.actions.run(
        inputs = [unstripped],
        outputs = [stripped],
        executable = ctx.executable._llvm_objcopy,
        arguments = [strip_args],
        mnemonic = "LlvmObjcopyStrip",
        progress_message = "Stripping shared library for %{label}",
    )

    # Expose all four outputs under `<name>/` so `bazel_shared_library_copy_outputs()`
    # can copy both `<name>` and `<name>.novariant` with the same layout.
    symlinked = _declare_gn_output_symlinks(ctx, [
        ("lib.unstripped/" + lib_name, unstripped),
        ("link_stub/" + lib_name, link_lib),
        (unstripped_ifs_file.basename, unstripped_ifs_file),
    ])

    return [
        DefaultInfo(files = depset([stripped] + symlinked)),
        _SharedLibraryGnOutputsInfo(
            stripped = stripped,
            unstripped = symlinked[0],
            link_stub = symlinked[1],
            unstripped_ifs = symlinked[2],
        ),
    ]

_shared_library_gn_outputs = rule(
    doc = "Internal rule for `shared_library_gn_outputs()`.",
    implementation = _shared_library_gn_outputs_impl,
    attrs = {
        "shared_library": attr.label(
            doc = "The `cc_shared_library()` target to export to GN. Mutually exclusive with `prebuilt_library`.",
            allow_single_file = True,
            providers = [CcSharedLibraryInfo],
        ),
        "prebuilt_library": attr.label(
            doc = "A target providing `PrebuiltLibraryInfo` for a shared library (e.g. from `generate_companion_files_for_shared_library()`). Mutually exclusive with `shared_library`.",
            providers = [PrebuiltLibraryInfo],
        ),
        "_llvm_ifs": attr.label(
            default = "@prebuilt_clang//:bin/llvm-ifs",
            executable = True,
            allow_single_file = True,
            cfg = "exec",
        ),
        "_llvm_objcopy": attr.label(
            default = "@prebuilt_clang//:bin/llvm-objcopy",
            executable = True,
            allow_single_file = True,
            cfg = "exec",
        ),
    },
)

def _shared_library_gn_outputs_novariant_impl(ctx):
    info = ctx.attr.actual[0][_SharedLibraryGnOutputsInfo]
    lib_name = info.unstripped.basename

    # Re-expose the transitioned outputs under this target's own output
    # directory so `bazel_shared_library_copy_outputs()` can reference them
    # via `{{BAZEL_TARGET_OUT_PATH}}` without knowing the transitioned
    # `ST-<hash>` configuration path.
    outputs = _declare_gn_output_symlinks(ctx, [
        (lib_name, info.stripped),
        ("lib.unstripped/" + lib_name, info.unstripped),
        ("link_stub/" + lib_name, info.link_stub),
        (info.unstripped_ifs.basename, info.unstripped_ifs),
    ])

    return [DefaultInfo(files = depset(outputs))]

_shared_library_gn_outputs_novariant = rule(
    doc = "Internal transitioned wrapper for `shared_library_gn_outputs()` in the novariant configuration.",
    implementation = _shared_library_gn_outputs_novariant_impl,
    attrs = {
        "actual": attr.label(
            doc = "The underlying `_shared_library_gn_outputs` target.",
            cfg = features_list_transition,
            providers = [_SharedLibraryGnOutputsInfo],
            mandatory = True,
        ),
    } | FEATURES_LIST_TRANSITION_ATTRS,
)

# Legacy macro rather than a Bazel 8 symbolic `macro()` because third-party
# packages (e.g. //third_party/boringssl) set `default_applicable_licenses` to a
# package-private `:license` target, which fails visibility checks inside a
# symbolic macro defined in `//build/bazel/rules/cc`.
def shared_library_gn_outputs(
        *,
        name,
        shared_library = None,
        prebuilt_library = None,
        tags = None,
        visibility = None,
        testonly = None,
        target_compatible_with = None,
        deprecation = None,
        **kwargs):
    """Exposes the files needed to import a Bazel-built shared library into GN.

    This is the Bazel side of the GN `bazel_shared_library` support (see
    //build/bazel/bazel_shared_library.gni). Its default outputs are all placed
    under `<name>/` (relative to the package's output directory):

    - `<name>/lib<output_name>.so`: The stripped library, built the same way as
      GN's `solink` tool does.
    - `<name>/lib.unstripped/lib<output_name>.so`: The unstripped library.
    - `<name>/link_stub/lib<output_name>.so`: The link stub.
    - `<name>/lib<output_name>.full_ifs.ifs`: The unstripped IFS file, which
      matches the `.ifs` file generated by GN's `solink` tool.

    Also defines a `manual` `<name>.novariant` target that transitions the
    library out of any active variant features and exposes the same four outputs
    under `<name>.novariant/`, for GN's `${target_toolchain}-novariant-shared`
    toolchain when a global Fuchsia variant is active.

    Args:
        name: Name of the target.
        shared_library: The `cc_shared_library()` target to export to GN.
            Mutually exclusive with `prebuilt_library`.
        prebuilt_library: A target providing `PrebuiltLibraryInfo` for a shared
            library (e.g. from `generate_companion_files_for_shared_library()`).
            Mutually exclusive with `shared_library`.
        tags: Standard meaning.
        visibility: Standard meaning.
        testonly: Standard meaning.
        target_compatible_with: Standard meaning.
        deprecation: Standard meaning.
        **kwargs: Additional common rule attributes forwarded to the underlying
            targets.
    """
    _shared_library_gn_outputs(
        name = name,
        shared_library = shared_library,
        prebuilt_library = prebuilt_library,
        deprecation = deprecation,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
        **kwargs
    )

    novariant_tags = list(tags) if tags else []
    if "manual" not in novariant_tags:
        novariant_tags.append("manual")

    _shared_library_gn_outputs_novariant(
        name = name + ".novariant",
        actual = ":" + name,
        deprecation = deprecation,
        exclude_toolchain_tags = _NOVARIANT_EXCLUDE_TOOLCHAIN_TAGS,
        tags = novariant_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
        **kwargs
    )

# LINT.ThenChange(//build/bazel/bazel_shared_library.gni:gn_outputs)

def _get_library_info_for_static_library_impl(ctx):
    static_library = ctx.file.static_library
    return [
        DefaultInfo(files = depset([static_library])),
        PrebuiltLibraryInfo(
            type = "static",
            link_lib = static_library,
        ),
    ]

get_library_info_for_static_library = rule(
    doc = "Returns `PrebuiltLibraryInfo` for a static library." +
          "This is useful when a rule supports passing both static and shared libraries.",
    implementation = _get_library_info_for_static_library_impl,
    attrs = {
        "static_library": attr.label(
            doc = "The static library file for which to create library info.",
            allow_single_file = True,
            mandatory = True,
        ),
    },
)

def _verify_public_symbols_impl(
        name,
        prebuilt_library,
        reference,
        library_name,
        testonly,
        visibility):
    ifs_file_target_name = name + ".currentifs_file"

    _get_stripped_ifs_file(
        name = ifs_file_target_name,
        prebuilt_library = prebuilt_library,
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    verify_golden_files(
        name = name,
        candidate_files = [ifs_file_target_name],
        golden_file = reference,
        message = "ABI has changed! In library {}".format(library_name),
        testonly = testonly,
        visibility = visibility,
    )

verify_public_symbols = macro(
    doc = """Verifies the list of public symbols from a prebuilt library against a golden file.

When adding a new library to be tracked by this macro, you can create an empty
file (usually named `[lib]${library_name}.ifs`), run the build, then run the
`cp` command suggested by the build failure message to populate the golden file.""",
    implementation = _verify_public_symbols_impl,
    attrs = {
        "prebuilt_library": attr.label(
            doc = "The prebuilt library target",
            mandatory = True,
            providers = [PrebuiltLibraryInfo],
        ),
        "reference": attr.label(
            doc = "The checked-in reference IFS file.",
            mandatory = True,
            allow_single_file = True,
        ),
        "library_name": attr.string(
            doc = "A human-readable library name for debugging purposes.",
            mandatory = True,
            configurable = False,
        ),
        "testonly": attr.bool(
            doc = "Usual Bazel meaning.",
            default = False,
            configurable = False,
        ),
    },
)

def _link_stub_from_ifs_file_impl(ctx):
    ifs_file = ctx.file.ifs_file
    if ctx.attr.stub_name:
        stub_name = ctx.attr.stub_name
    else:
        # Like GN's `ifs_shared_library()`, always name the stub
        # `lib<name>.so` so that `-l<name>` (e.g., as passed by @rules_rust)
        # finds it. The DT_NEEDED entry comes from the `.ifs` file's `SoName`,
        # not from this file name.
        stub_name = ifs_file.basename.removesuffix("." + ifs_file.extension)
        if not stub_name.startswith("lib"):
            stub_name = "lib" + stub_name
    link_stub_file_name = stub_name + ".so"

    link_stub_output = ctx.actions.declare_file(ctx.label.name + "/" + link_stub_file_name)

    current_cpu = get_current_platform_info(ctx).cpu
    clang_cpu = _to_clang_cpu(current_cpu)

    args = ctx.actions.args()
    args.add("--input-format=IFS")
    args.add("--target=%s-fuchsia" % clang_cpu)
    args.add("--write-if-changed")
    args.add("--output-elf", link_stub_output)
    args.add(ifs_file)

    ctx.actions.run(
        inputs = [ifs_file],
        outputs = [link_stub_output],
        executable = ctx.executable._llvm_ifs,
        arguments = [args],
        mnemonic = "LlvmIfs",
        progress_message = "Generating link stub for %{label}",
    )

    return [DefaultInfo(files = depset([link_stub_output]))]

link_stub_from_ifs_file = rule(
    doc = "Generates link stub `.so` file from an `.ifs` file. " +
          "By default, the stub file is named `lib<name>.so`, where `<name>` " +
          "is the base name of the `.ifs` file without any `lib` prefix. " +
          "The file is not usable with Bazel cc rules/macros. " +
          "For that, use cc_link_stub_from_ifs_file().",
    implementation = _link_stub_from_ifs_file_impl,
    attrs = {
        "ifs_file": attr.label(
            doc = "The `.ifs` file from which to create the link stub.",
            allow_single_file = True,
            mandatory = True,
        ),
        "stub_name": attr.string(
            doc = "The base name of the stub file. `.so` will be appended. " +
                  "If not specified, the base name of the `.ifs` file will be " +
                  "used, with a `lib` prefix added if not already present.",
            mandatory = False,
        ),
        "_llvm_ifs": attr.label(
            default = "@prebuilt_clang//:bin/llvm-ifs",
            executable = True,
            allow_single_file = True,
            cfg = "exec",
        ),
    } | CURRENT_PLATFORM_INFO_ATTRS,
)

def _cc_as_needed_link_stub_impl(ctx):
    link_stub = ctx.file.link_stub
    script = ctx.actions.declare_file(ctx.label.name + ".as_needed/" + link_stub.basename)

    # Bazel symlinks interface libraries into `_solib_<cpu>/<mangled>/`, so a
    # path relative to the script's own output directory would not resolve when
    # opened via `_solib_*`. Using the execroot-relative `link_stub.path` works
    # regardless of how the script is opened, because `ld.lld` falls back from
    # the script's directory to the link action's working directory (execroot),
    # where `additional_inputs` stages `link_stub`.
    ctx.actions.write(
        output = script,
        content = "\n".join([
            "/* " + str(ctx.label),
            " * uses this to link in the shared library only if referenced.",
            " */",
            'INPUT(AS_NEEDED("' + link_stub.path + '"))',
            "",
        ]),
    )

    cc_toolchain = find_cc_toolchain(ctx)
    feature_configuration = cc_common.configure_features(
        ctx = ctx,
        cc_toolchain = cc_toolchain,
        requested_features = ctx.features,
        unsupported_features = ctx.disabled_features,
    )
    library_to_link = cc_common.create_library_to_link(
        actions = ctx.actions,
        feature_configuration = feature_configuration,
        cc_toolchain = cc_toolchain,
        interface_library = script,
    )
    linker_input = cc_common.create_linker_input(
        owner = ctx.label,
        libraries = depset([library_to_link]),
        additional_inputs = depset([link_stub]),
    )
    own_cc_info = CcInfo(
        linking_context = cc_common.create_linking_context(
            linker_inputs = depset([linker_input]),
        ),
    )
    cc_info = cc_common.merge_cc_infos(
        direct_cc_infos = [own_cc_info] + [dep[CcInfo] for dep in ctx.attr.deps],
    )
    runfiles = ctx.runfiles().merge_all([
        dep[DefaultInfo].default_runfiles
        for dep in ctx.attr.deps
    ])
    return [
        DefaultInfo(
            files = depset([script, link_stub]),
            runfiles = runfiles,
        ),
        cc_info,
    ]

_cc_as_needed_link_stub = rule(
    doc = "Wraps a generated link stub `.so` in an `INPUT(AS_NEEDED(...))` linker script and exposes it as a system-provided interface library.",
    implementation = _cc_as_needed_link_stub_impl,
    attrs = {
        "deps": attr.label_list(
            doc = "Standard meaning.",
            providers = [CcInfo],
            default = [],
        ),
        "link_stub": attr.label(
            doc = "The generated ELF link stub `.so` file in the same package.",
            allow_single_file = True,
            mandatory = True,
        ),
    } | CC_TOOLCHAIN_ATTRS,
    fragments = ["cpp"],
    provides = [CcInfo],
    toolchains = use_cc_toolchain(),
)

def _cc_link_stub_from_ifs_file_impl(
        name,
        deps,
        dynamic_link_for_side_effects,
        system_provided,
        tags,
        target_compatible_with,
        testonly,
        visibility,
        **kwargs):
    stub_rule_name = name + ".link_stub"
    link_stub_from_ifs_file(
        name = stub_rule_name,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
        **kwargs
    )

    if not dynamic_link_for_side_effects:
        if not system_provided:
            fail("`system_provided = False` requires `dynamic_link_for_side_effects = True`")
        _cc_as_needed_link_stub(
            name = name,
            deps = deps,
            link_stub = stub_rule_name,
            tags = tags,
            target_compatible_with = target_compatible_with,
            testonly = testonly,
            visibility = visibility,
        )
    else:
        cc_import(
            name = name,
            deps = deps,
            shared_library = stub_rule_name if not system_provided else None,
            interface_library = stub_rule_name if system_provided else None,
            system_provided = system_provided,
            tags = tags,
            target_compatible_with = target_compatible_with,
            testonly = testonly,
            visibility = visibility,
        )

cc_link_stub_from_ifs_file = macro(
    doc = """Generates link stub `.so` file from an `.ifs` file and imports it for use in cc rules.

    See `link_stub_from_ifs_file()` for how the stub file is named.
    """,
    inherit_attrs = link_stub_from_ifs_file,
    implementation = _cc_link_stub_from_ifs_file_impl,
    attrs = {
        "deps": attr.label_list(
            doc = "Standard meaning.",
            default = [],
        ),
        "dynamic_link_for_side_effects": attr.bool(
            doc = """By default (False), wrap the link stub in an `INPUT(AS_NEEDED(...))` linker script so DT_NEEDED is only emitted when a symbol is referenced.

            Set to True only for unusual cases that require eager DT_NEEDED linking even without symbol references (e.g. dynamic linker tests or libraries linked for initializer or weak-override side effects), and include a comment explaining why.
            """,
            default = False,
            configurable = False,
        ),
        "system_provided": attr.bool(
            doc = "See `cc_import()`.",
            mandatory = True,
            configurable = False,
        ),
        "target_compatible_with": attr.label_list(
            doc = "Standard meaning.",
            default = [],
        ),
    },
)
