# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Providers for the build_flags() feature."""

# Feature name disabled on custom-flag targets so toolchain-level default flags
# are omitted cleanly and replaced by response files.
#
# C++ and Rust toolchains intentionally share this feature name: @rules_rust
# links Rust binaries, tests, shared libraries, and proc-macros via cc_toolchain
# and forwards ctx.disabled_features to cc_common.configure_features(). Sharing
# the feature ensures disabling it on a linking Rust target also disables
# cc_toolchain's default cxx_* link flags so disable_build_flags can remove
# default linker flags instead of having cc_toolchain re-inject them, while
# rust_default_compile supplies the remaining active Rust linker flags.
BUILD_FLAGS_FEATURE_NAME = "fuchsia_default_build_flags"

#############################################################################
#############################################################################
#####
#####    BuildFlagsInfo
#####

_BUILD_FLAGS_INFO_DOC = """A provider to store compiler and linker flags for C++ and Rust.

Similar to GN configs, except for subtle differences documented in
//build/bazel_sdk/fuchsia_rules_common/build_flags/README.md.

Note also that Bazel targets cannot set 'all_dependent_configs' and 'public_configs', as these
modify the build graphs in ways that Bazel doesn't support. However, most GN use cases are covered
by using Bazel builtin attributes, such as 'defines' or 'includes' in 'cc_library()' which apply to
the target and all its dependents (unlike 'local_defines').

For the other rare cases where these are used in the GN graph, a Bazel-specific solution is
required to implement the same feature.
"""

def _check_list(value, name):
    if type(value) != "list":
        fail("{} value is not a list: {}".format(name, repr(value)))
    return value

def _build_flags_info_init(
        *,
        label,
        defines = [],
        cflags = [],
        cflags_c = [],
        cflags_cc = [],
        include_dirs = [],
        ldflags = [],
        lib_dirs = [],
        link_inputs = [],
        link_deps = [],
        link_deps_runfiles = [],
        executable_link_deps = [],
        executable_link_deps_runfiles = [],
        rustenv = [],
        rustflags = []):
    # Consistency check for rustenv list.
    for item in rustenv:
        equal_pos = item.find("=")
        if equal_pos < 1:
            fail("Invalid rustenv item {}, must follow NAME=value format".format(item))

    return {
        "label": label,
        "defines": defines,
        "cflags": _check_list(cflags, "cflags"),
        "cflags_c": _check_list(cflags_c, "cflags_c"),
        "cflags_cc": _check_list(cflags_cc, "cflags_cc"),
        "include_dirs": _check_list(include_dirs, "include_dirs"),
        "ldflags": _check_list(ldflags, "ldflags"),
        "lib_dirs": _check_list(lib_dirs, "lib_dirs"),
        "link_inputs": _check_list(link_inputs, "link_inputs"),
        "link_deps": _check_list(link_deps, "link_deps"),
        "link_deps_runfiles": _check_list(link_deps_runfiles, "link_deps_runfiles"),
        "executable_link_deps": _check_list(executable_link_deps, "executable_link_deps"),
        "executable_link_deps_runfiles": _check_list(executable_link_deps_runfiles, "executable_link_deps_runfiles"),
        "rustenv": rustenv,
        "rustflags": _check_list(rustflags, "rustflags"),
    }

BuildFlagsInfo, _ = provider(
    doc = _BUILD_FLAGS_INFO_DOC,
    # LINT.IfChange(BuildFlagsInfo)
    fields = {
        "label": "(Label) The canonical Label of the build_flags() rule, used for deduplication and debugging.",
        "defines": "(list[string]) A list of macro definitions for C and C++ compile actions (e.g ['FOO=1']).",
        "cflags": "(list[string]) A list of C and C++ compiler flags.",
        "cflags_c": "(list[string]) A list of C compiler flags.",
        "cflags_cc": "(list[string]) A list of C++ compiler flags.",
        "include_dirs": "(list[string]) A list of include directories, relative to the workspace root.",
        "ldflags": "(list[string]) A list of linker flags.",
        "lib_dirs": "(list[string]) A list of library search directories, relative to the workspace root.",
        "link_inputs": "(list[File]) A list of additional input files required by linker actions.",
        "link_deps": "(list[CcInfo]) A list of C++ library dependencies (CcInfo providers) to link into all dependent linking targets (executables and shared libraries).",
        "link_deps_runfiles": "(list[runfiles]) A list of default_runfiles from link_deps targets.",
        "executable_link_deps": "(list[CcInfo]) A list of C++ library dependencies (CcInfo providers) to link into dependent executable targets only.",
        "executable_link_deps_runfiles": "(list[runfiles]) A list of default_runfiles from executable_link_deps targets.",
        "rustenv": "(list[string]) A list of strings in the format 'VARNAME=VARVALUE'.",
        "rustflags": "(list[string]) A list of Rust compiler flags.",
    },
    # LINT.ThenChange(
    #    //build/bazel/starlark/expand_build_args.cquery:BuildFlagsInfo,
    #    //build/bazel/starlark/expand_build_args_json.cquery:BuildFlagsInfo,
    # )
    init = _build_flags_info_init,
)

#############################################################################
#############################################################################
#####
#####    BuildFlagsListInfo
#####

BuildFlagsListInfo = provider(
    doc = "A provider for a list of BuildFlagsInfo values.",
    fields = {
        "infos": "A list of BuildFlagsInfo values.",
        "extra_cpp_link_flags": "Optional list of extra linker flag strings from link_deps for static cquery command reconstruction when cc_shared_library serializes link_deps into its link response file (see 'Supporting cc_shared_library() targets' in build_flags/README.md).",
        "extra_cpp_link_items": "Optional list of extra linker flag strings and File artifacts from link_deps written to cc_shared_library link response files via Args so File paths remain RBE path-mapped (see 'Supporting cc_shared_library() targets' in build_flags/README.md).",
        "default_infos": "Optional subset of BuildFlagsInfo values representing toolchain and macro defaults (applied before lint_config).",
        "target_infos": "Optional subset of BuildFlagsInfo values representing target-specific build_flags (applied after lint_config).",
        "disabled_labels": "Optional list of BuildFlagsInfo labels disabled on this target via disable_build_flags (including those inherited from a wrapped crate).",
    },
)

#############################################################################
#############################################################################
#####
#####    ResponseFileContentInfo
#####

ResponseFileContentInfo = provider(
    doc = "Maps generated build_flags response/env file execpaths to their exact emitted flag/env lists.",
    fields = {
        "files": "(dict[str, list[str]]) Mapping from response file execpath to its exact emitted argument list.",
        "env_files": "(dict[str, list[str]]) Mapping from env file execpath to its exact emitted NAME=value lines.",
    },
)

#############################################################################
#############################################################################
#####
#####    DefaultBuildFlagsSetInfo
#####

# LINT.IfChange(DefaultBuildFlagsSetInfo)
DefaultBuildFlagsSetInfo = provider(
    doc = "A set of default build_flags() targets for different target types.",
    fields = {
        "cxx_common_infos": """
            (list[BuildFlagsInfo]) list of build flags common to all C/C++ target types
            (libraries, shared libraries and executables).""",
        "cxx_shared_library_infos": """
            (list[BuildFlagsInfo]) list of extra build flags used for C/C++ shared libraries.""",
        "cxx_executable_infos": """
            (list[BuildFlagsInfo]) list of extra build flags used for C/C++ executables.""",
        "rust_common_infos": """
            (list[BuildFlagsInfo]) list of build flags common to all Rust target types
            (libraries, shared libraries and executables).""",
        "rust_proc_macro_infos": """
            (list[BuildFlagsInfo]) list of build flags used for Rust proc-macro and exec targets.
            Keeps the canonical optimize target (see rust_non_lto_optimize_source_label) until
            apply_rust_non_lto_optimize_swap() runs after disable_build_flags filtering.""",
        "rust_non_lto_optimize_source_label": """
            (Label | None) Optional canonical optimization BuildFlagsInfo label replaced on Rust
            proc-macro and exec targets after disable_build_flags is applied (see
            //build/bazel_sdk/fuchsia_rules_common/build_flags/README.md and
            //build/config/lto/README.md).""",
        "rust_non_lto_optimize_target_info": """
            (BuildFlagsInfo | None) Optional non-LTO optimization BuildFlagsInfo substituted for
            rust_non_lto_optimize_source_label on Rust proc-macro and exec targets.""",
        "rust_shared_library_infos": """
            (list[BuildFlagsInfo]) list of extra build flags used for Rust shared libraries.""",
        "rust_executable_infos": """
            (list[BuildFlagsInfo]) list of extra build flags used for Rust executables.""",
        "rust_exec_excluded_flags": """
            (list[string]) Optional Rust compiler flags omitted from default build_flags() in the
            Bazel exec configuration (e.g. `--remap-path-prefix==../..`).""",
    },
)
# LINT.ThenChange(//build/bazel/scripts/bazel_build_flags.py:DefaultBuildFlagsSet)
