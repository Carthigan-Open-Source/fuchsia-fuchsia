# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Private rule exposing a CIPD prebuilt FFmpeg profile as a C++ dependency."""

load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaUnstrippedBinaryInfo",
)
load("@rules_cc//cc:find_cc_toolchain.bzl", "CC_TOOLCHAIN_ATTRS", "find_cc_toolchain", "use_cc_toolchain")
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

visibility("private")

def _prebuilt_ffmpeg_impl(ctx):
    include_dir = ctx.file.include_dir
    if not include_dir.is_directory:
        fail("include_dir must be a directory, got {}".format(include_dir.path))
    shared_library = ctx.file.shared_library

    cc_toolchain = find_cc_toolchain(ctx)
    feature_configuration = cc_common.configure_features(
        ctx = ctx,
        cc_toolchain = cc_toolchain,
        requested_features = ctx.features,
        unsupported_features = ctx.disabled_features,
    )

    # Matches the include_dirs of `prebuilt_ffmpeg_config` in
    # //src/media/lib/ffmpeg/BUILD.gn.
    compilation_context = cc_common.create_compilation_context(
        headers = depset([include_dir]),
        includes = depset([
            include_dir.path,
            "{}/fuchsia/config/{}/{}".format(include_dir.path, ctx.attr.profile, ctx.attr.cpu),
        ]),
    )

    # Link against `libffmpeg.so` as an interface library only (like
    # `cc_import(system_provided = True)`). A `dynamic_library` would make
    # `cc_binary()` put a `_solib_` copy in its runfiles, which Fuchsia
    # packaging then re-strips and rejects for lacking a debug file. The
    # already-stripped prebuilt is installed by `FuchsiaUnstrippedBinaryInfo`
    # below instead.
    library_to_link = cc_common.create_library_to_link(
        actions = ctx.actions,
        feature_configuration = feature_configuration,
        cc_toolchain = cc_toolchain,
        interface_library = shared_library,
    )
    linking_context = cc_common.create_linking_context(
        linker_inputs = depset([
            cc_common.create_linker_input(
                owner = ctx.label,
                libraries = depset([library_to_link]),
            ),
        ]),
    )

    return [
        DefaultInfo(files = depset([shared_library])),
        CcInfo(
            compilation_context = compilation_context,
            linking_context = linking_context,
        ),
        # Installs the prebuilt (already stripped) library as-is, like the
        # `dist` target of an SDK prebuilt shared library. No unstripped file
        # exists, so the stripped one stands in for it. Package ELF checks
        # skip debug-file lookups for sources under a `/prebuilt/` path.
        FuchsiaUnstrippedBinaryInfo(
            dest = ctx.attr.lib_dest + "/" + shared_library.basename,
            unstripped_file = shared_library,
            stripped_file = shared_library,
        ),
    ]

prebuilt_ffmpeg = rule(
    implementation = _prebuilt_ffmpeg_impl,
    doc = """Exposes a prebuilt `libffmpeg.so` and its headers as a C++ dependency.

    Provides `CcInfo` (FFmpeg headers plus the per-profile, per-CPU
    `fuchsia/config/<profile>/<cpu>` configuration headers, and
    `libffmpeg.so` to link against) and `FuchsiaUnstrippedBinaryInfo` so
    Fuchsia packages that depend on it install `libffmpeg.so` at
    `<lib_dest>/libffmpeg.so`.
    """,
    attrs = {
        "cpu": attr.string(
            doc = "Fuchsia CPU name (`x64` or `arm64`) selecting the configuration headers.",
            mandatory = True,
            values = ["arm64", "x64"],
        ),
        "include_dir": attr.label(
            doc = "Directory target (such as `cipd_prebuilt_directory()`) containing the FFmpeg `include/` tree.",
            allow_single_file = True,
            mandatory = True,
        ),
        "lib_dest": attr.string(
            doc = "Package directory for `libffmpeg.so` (`lib` or `lib/<variant>`).",
            mandatory = True,
        ),
        "profile": attr.string(
            doc = "FFmpeg build profile name selecting the configuration headers.",
            mandatory = True,
            values = ["default"],
        ),
        "shared_library": attr.label(
            doc = "The prebuilt, already-stripped `libffmpeg.so` matching `profile`, `cpu`, and the active variant.",
            allow_single_file = [".so"],
            mandatory = True,
        ),
    } | CC_TOOLCHAIN_ATTRS,
    fragments = ["cpp"],
    provides = [CcInfo, FuchsiaUnstrippedBinaryInfo],
    toolchains = use_cc_toolchain(),
)
