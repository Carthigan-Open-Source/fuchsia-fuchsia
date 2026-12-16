# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule and macro for packaging `fx` host tools as relocatable Bazel build actions."""

load("@fuchsia_rules_common//:local_actions.bzl", "LOCAL_ONLY_ACTION_KWARGS")
load("@rules_python//python:defs.bzl", "py_binary")
load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules:cipd_prebuilt.bzl", "CipdPrebuiltInfo")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load(
    "//build/bazel/rules/python:py_toolchain.bzl",
    "PY_TOOLCHAIN_ATTRS",
    "generate_python_build_action",
)

visibility(["//..."])

FxHostToolInfo = provider(
    doc = "Metadata for an `fx_host_tool` target.",
    fields = {
        "tool_name": "Command/output name installed into host-tools.",
        "launcher": "Launcher executable File.",
        "runtime_dir": "Relocatable runtime directory TreeArtifact.",
        "has_compiled_deps": "Boolean indicating whether this tool or its runtime_tools include compiled targets.",
    },
)

_FxHostToolSourcesInfo = provider(
    doc = "Transitive source files and package paths for an `fx_host_tool` target.",
    fields = {
        "source_files": "depset of source File objects in the main workspace.",
        "packages": "depset of main-workspace package path strings.",
    },
)

_FxPythonStdlibZipInfo = provider(
    doc = "Precompiled compact Python stdlib zip shared by Python `fx_host_tool` targets.",
    fields = {
        "zip": "Precompiled stdlib zip File, or None if the toolchain has no compact stdlib zip.",
        "python_version": "Python `<major>.<minor>` version string matching `lib_python<ver>.zip`.",
    },
)

def _fx_python_stdlib_zip_impl(ctx):
    toolchain_info = ctx.attr._py_toolchain[platform_common.ToolchainInfo]
    if not toolchain_info.py3_runtime:
        fail("A Bazel python3 runtime is required, and none was configured!")

    stdlib_zip = None
    for f in toolchain_info.py3_runtime.files.to_list():
        if f.basename.startswith("lib_python") and f.basename.endswith(".zip"):
            stdlib_zip = f
            break

    if stdlib_zip == None:
        return [
            DefaultInfo(files = depset()),
            _FxPythonStdlibZipInfo(zip = None, python_version = ""),
        ]

    python_version = stdlib_zip.basename.removeprefix("lib_python").removesuffix(".zip")
    out_zip = ctx.actions.declare_file(ctx.attr.name + ".zip")
    generate_python_build_action(
        ctx = ctx,
        py_script = ctx.file._compiler_script,
        arguments = [
            "--input-zip=%s" % stdlib_zip.path,
            "--output-zip=%s" % out_zip.path,
        ],
        inputs = [stdlib_zip],
        outputs = [out_zip],
        mnemonic = "CompileFxPythonStdlibZip",
        progress_message = "Precompiling Python %s stdlib zip for fx_host_tool" % python_version,
        # Avoid shipping the ~90 MB input and ~26 MB output zip over RBE, while
        # still allowing Bazel's local --disk_cache to reuse the output across
        # clean builds until the prebuilt Python toolchain changes.
        execution_requirements = {"no-remote": "1"},
    )
    return [
        DefaultInfo(files = depset([out_zip])),
        _FxPythonStdlibZipInfo(zip = out_zip, python_version = python_version),
    ]

fx_python_stdlib_zip = rule(
    implementation = _fx_python_stdlib_zip_impl,
    doc = "Precompiles the compact Python stdlib zip with deterministic .pyc files for fx_host_tool targets.",
    attrs = {
        "_compiler_script": attr.label(
            default = "//build/bazel/scripts:compile_fx_python_stdlib_zip.py",
            allow_single_file = True,
        ),
    } | PY_TOOLCHAIN_ATTRS,
)

# Attributes to skip when walking the dependency graph (see //build/bazel/aspects:utils.bzl).
_IGNORED_ATTR_NAMES = ("disable_build_flags", "variant_packaging_info")

def _is_main_repo_source_file(f):
    if not f.is_source:
        return False
    if f.owner and f.owner.workspace_name != "":
        return False
    short = f.short_path
    if short.startswith("../") or short.startswith("prebuilt/"):
        return False
    if short == "third_party" or short.startswith("third_party/"):
        return False
    return True

def _is_third_party_or_prebuilt(pkg):
    return (
        pkg == "third_party" or
        pkg.startswith("third_party/") or
        pkg == "prebuilt" or
        pkg.startswith("prebuilt/")
    )

def _fx_host_tool_sources_aspect_impl(target, ctx):
    # Short-circuit external, prebuilt, and third_party subgraphs.
    if target.label.workspace_name != "" or _is_third_party_or_prebuilt(target.label.package):
        return [
            _FxHostToolSourcesInfo(
                source_files = depset(),
                packages = depset(),
            ),
        ]

    direct_files = []
    direct_pkgs = [target.label.package]

    # Collect source files from default outputs if any are direct sources.
    if DefaultInfo in target:
        for f in target[DefaultInfo].files.to_list():
            if _is_main_repo_source_file(f):
                direct_files.append(f)

    # Collect direct files declared on the rule's public attributes.
    if hasattr(ctx, "rule") and hasattr(ctx.rule, "files"):
        for attr_name in dir(ctx.rule.files):
            if attr_name.startswith("_") or attr_name in _IGNORED_ATTR_NAMES:
                continue
            for f in getattr(ctx.rule.files, attr_name):
                if _is_main_repo_source_file(f):
                    direct_files.append(f)

    transitive_files = []
    transitive_pkgs = []

    if hasattr(ctx, "rule") and hasattr(ctx.rule, "attr"):
        for attr_name in dir(ctx.rule.attr):
            if attr_name.startswith("_") or attr_name in _IGNORED_ATTR_NAMES:
                continue
            val = getattr(ctx.rule.attr, attr_name)
            if type(val) == "list":
                deps = val
            elif type(val) == "Target":
                deps = [val]
            elif type(val) == "dict":
                # In Bazel, only keys in label_keyed_string_dict can be Targets.
                deps = val.keys()
            else:
                deps = []
            for dep in deps:
                if type(dep) == "Target" and _FxHostToolSourcesInfo in dep:
                    info = dep[_FxHostToolSourcesInfo]
                    transitive_files.append(info.source_files)
                    transitive_pkgs.append(info.packages)

    return [
        _FxHostToolSourcesInfo(
            source_files = depset(direct = direct_files, transitive = transitive_files),
            packages = depset(direct = direct_pkgs, transitive = transitive_pkgs),
        ),
    ]

_fx_host_tool_sources_aspect = aspect(
    implementation = _fx_host_tool_sources_aspect_impl,
    attr_aspects = ["*"],
    doc = "Walks transitive dependencies to collect all main-repo source files and package paths.",
)

def _fx_host_tool_bundle_impl(ctx):
    tool_name = ctx.attr.tool_name or ctx.attr.name
    out_prefix = (ctx.attr.name + "/") if ctx.attr.name != tool_name else ""
    launcher = ctx.actions.declare_file(out_prefix + tool_name)
    runtime_dir = ctx.actions.declare_directory(out_prefix + tool_name + ".runtime_dir")
    outputs = [launcher, runtime_dir]

    if FxHostToolInfo in ctx.attr.binary:
        fail("`binary` cannot be another `fx_host_tool`; list it in `runtime_tools` instead.")

    binary_info = ctx.attr.binary[DefaultInfo]
    entry_point = binary_info.files_to_run.executable
    if not entry_point:
        direct_files = binary_info.files.to_list()
        if len(direct_files) != 1:
            fail("`binary` must be an executable target or a single file, got %d files" % len(direct_files))
        entry_point = direct_files[0]

    has_compiled_deps = False
    if not ctx.attr.is_script_entry and CipdPrebuiltInfo not in ctx.attr.binary:
        if binary_info.files_to_run.executable != None or not entry_point.is_source:
            has_compiled_deps = True

    binary_runfiles_manifest = binary_info.files_to_run.runfiles_manifest
    binary_repo_mapping_manifest = binary_info.files_to_run.repo_mapping_manifest

    merged_runfiles = ctx.runfiles(
        files = ctx.files.data,
    ).merge_all(
        [binary_info.default_runfiles] +
        [t[DefaultInfo].default_runfiles for t in ctx.attr.data] +
        [
            t[DefaultInfo].default_runfiles
            for t in ctx.attr.runtime_tools
            if FxHostToolInfo not in t and not (CipdPrebuiltInfo in t and t[CipdPrebuiltInfo].source_rel_path)
        ],
    )

    runtime_tool_files = []
    runtime_tool_args = []
    seen_cipd_dirs = {}
    for target in ctx.attr.runtime_tools:
        if FxHostToolInfo in target:
            fx_info = target[FxHostToolInfo]
            runtime_tool_files.extend([fx_info.launcher, fx_info.runtime_dir])
            runtime_tool_args.append(
                "--runtime-fx-tool=%s=%s:%s" % (
                    fx_info.tool_name,
                    fx_info.launcher.path,
                    fx_info.runtime_dir.path,
                ),
            )
            if fx_info.has_compiled_deps:
                has_compiled_deps = True
        else:
            t_info = target[DefaultInfo]
            t_exec = t_info.files_to_run.executable
            t_files = t_info.files.to_list()
            if not t_exec:
                if len(t_files) != 1:
                    fail("Each target in `runtime_tools` must be an executable or single file, got: %s" % target.label)
                t_exec = t_files[0]
            runtime_tool_files.append(t_exec)
            if CipdPrebuiltInfo in target and t_exec.is_directory and target[CipdPrebuiltInfo].source_rel_path:
                source_rel_path = target[CipdPrebuiltInfo].source_rel_path
                if source_rel_path not in seen_cipd_dirs:
                    seen_cipd_dirs[source_rel_path] = True
                    runtime_tool_args.append(
                        "--runtime-cipd-dir=%s=%s:%s" % (
                            source_rel_path,
                            t_exec.path,
                            source_rel_path,
                        ),
                    )
            else:
                runtime_tool_args.append("--runtime-tool=%s=%s" % (t_exec.basename, t_exec.path))
                if t_info.files_to_run.runfiles_manifest:
                    runtime_tool_files.append(t_info.files_to_run.runfiles_manifest)
                    runtime_tool_args.append(
                        "--runtime-tool-manifest=%s=%s" % (
                            t_exec.basename,
                            t_info.files_to_run.runfiles_manifest.path,
                        ),
                    )
                if t_info.files_to_run.repo_mapping_manifest:
                    runtime_tool_files.append(t_info.files_to_run.repo_mapping_manifest)
            if CipdPrebuiltInfo not in target:
                is_raw_source = (
                    t_info.files_to_run.executable == None and
                    len(t_files) == 1 and
                    t_files[0].is_source
                )
                if not is_raw_source:
                    has_compiled_deps = True

    # Compiled targets (such as cc_binary and rustc_binary) do not expose their
    # compile-time source inputs (.cc, .h, .rs, .fidl) or transitive BUILD.bazel
    # packages in DefaultInfo.default_runfiles. Collect them via
    # _fx_host_tool_sources_aspect so generate_fx_host_tool.py can emit complete
    # sources.manifest and packages.manifest files for warm-run staleness checks.
    aspect_source_depsets = []
    aspect_pkg_depsets = []
    all_aspect_targets = [ctx.attr.binary] + ctx.attr.data + ctx.attr.runtime_tools
    for t in all_aspect_targets:
        if _FxHostToolSourcesInfo in t:
            aspect_source_depsets.append(t[_FxHostToolSourcesInfo].source_files)
            aspect_pkg_depsets.append(t[_FxHostToolSourcesInfo].packages)

    direct_inputs = (
        list(runtime_tool_files) +
        list(ctx.files._python_modules) +
        [entry_point] +
        [s.target_file for s in merged_runfiles.symlinks.to_list() if s.target_file] +
        [s.target_file for s in merged_runfiles.root_symlinks.to_list() if s.target_file]
    )
    if binary_runfiles_manifest:
        direct_inputs.append(binary_runfiles_manifest)
    if binary_repo_mapping_manifest:
        direct_inputs.append(binary_repo_mapping_manifest)
    inputs = depset(
        direct = direct_inputs,
        transitive = [binary_info.files, merged_runfiles.files] + aspect_source_depsets,
    ).to_list()

    args = [
        "--entry-point=%s" % entry_point.path,
        "--output-launcher=%s" % launcher.path,
        "--output-runtime-dir=%s" % runtime_dir.path,
        "--bazel-execroot=.",
    ]
    if has_compiled_deps:
        args.append("--always-build")
    if binary_runfiles_manifest:
        args.append("--entry-runfiles-manifest=%s" % binary_runfiles_manifest.path)

    all_packages = depset(
        direct = [ctx.label.package] if ctx.label.workspace_name == "" else [],
        transitive = aspect_pkg_depsets,
    ).to_list()
    for pkg in sorted(all_packages):
        if not _is_third_party_or_prebuilt(pkg):
            args.append("--source-package=%s" % pkg)

    extra_runfile_depsets = (
        [depset(ctx.files.data)] +
        [t[DefaultInfo].default_runfiles.files for t in ctx.attr.data] +
        [
            t[DefaultInfo].default_runfiles.files
            for t in ctx.attr.runtime_tools
            if (
                FxHostToolInfo not in t and
                not (CipdPrebuiltInfo in t and t[CipdPrebuiltInfo].source_rel_path) and
                not t[DefaultInfo].files_to_run.runfiles_manifest
            )
        ]
    )
    extra_runfile_paths = {}
    for f in depset(transitive = extra_runfile_depsets).to_list():
        extra_runfile_paths[f.short_path] = f.path
    for short_path, exec_path in extra_runfile_paths.items():
        args.append("--data-runfile=%s=%s" % (short_path, exec_path))
    args.extend(runtime_tool_args)

    python_module_files = {f: True for f in ctx.files._python_modules}
    has_compact_python_stdlib = False
    for f in inputs:
        if f.basename.startswith("lib_python") and f.basename.endswith(".zip"):
            has_compact_python_stdlib = True
        if f not in python_module_files and _is_main_repo_source_file(f):
            args.append("--source-file=%s=%s" % (f.short_path, f.path))

    if has_compact_python_stdlib:
        stdlib_info = ctx.attr._fx_python_stdlib_zip[_FxPythonStdlibZipInfo]
        if stdlib_info.zip != None:
            inputs = inputs + [stdlib_info.zip]
            args.append(
                "--precompiled-python-stdlib-zip=%s=%s" % (
                    stdlib_info.python_version,
                    stdlib_info.zip.path,
                ),
            )

    generate_python_build_action(
        ctx = ctx,
        py_script = ctx.file._generator_script,
        arguments = args,
        inputs = inputs,
        outputs = outputs,
        **LOCAL_ONLY_ACTION_KWARGS
    )

    out_runfiles = ctx.runfiles(
        files = [launcher, runtime_dir] + runtime_tool_files,
    ).merge(merged_runfiles)

    return [
        DefaultInfo(
            files = depset(outputs),
            runfiles = out_runfiles,
            executable = launcher,
        ),
        FxHostToolInfo(
            tool_name = tool_name,
            launcher = launcher,
            runtime_dir = runtime_dir,
            has_compiled_deps = has_compiled_deps,
        ),
    ]

fx_host_tool_bundle = rule(
    implementation = _fx_host_tool_bundle_impl,
    executable = True,
    doc = "Packages a host executable, script, or prebuilt with its runfiles and runtime tools for installation into `host-tools`.",
    attrs = {
        "binary": attr.label(
            mandatory = True,
            allow_files = True,
            aspects = [_fx_host_tool_sources_aspect],
            doc = "Executable target or single-file script/binary to wrap.",
        ),
        "tool_name": attr.string(
            default = "",
            doc = "Optional output binary name; defaults to `name`.",
        ),
        "is_script_entry": attr.bool(
            default = False,
            doc = "True when `binary` was synthesized from `fx_script_host_tool`.",
        ),
        "data": attr.label_list(
            default = [],
            allow_files = True,
            aspects = [_fx_host_tool_sources_aspect],
            doc = "Additional runtime data files exposed in runfiles.",
        ),
        "runtime_tools": attr.label_list(
            default = [],
            allow_files = True,
            aspects = [_fx_host_tool_sources_aspect],
            doc = "Executable, `cipd_prebuilt_file`, or `cipd_prebuilt_directory` targets added to `PATH` at launch time.",
        ),
        "_generator_script": attr.label(
            default = "//build/bazel/scripts:generate_fx_host_tool.py",
            allow_single_file = True,
        ),
        "_python_modules": attr.label_list(
            allow_files = True,
            default = [
                "//build/bazel/scripts:runfiles_utils.py",
            ],
        ),
        "_fx_python_stdlib_zip": attr.label(
            default = "//build/bazel/rules/host:fx_python_stdlib_zip",
            providers = [_FxPythonStdlibZipInfo],
        ),
    } | PY_TOOLCHAIN_ATTRS,
)

def _define_fx_host_tool_verify_test(
        *,
        name,
        tool_name,
        verify_args,
        verify_data,
        verify_env,
        verify_expected_exit_code,
        expect_runtime_tools):
    if type(verify_args) != "list":
        fail("`verify_args` must be a list of strings, got: %r" % (verify_args,))
    for arg in verify_args:
        if arg in ("-h", "--help"):
            fail(
                "`verify_args` must not contain %r because --help is " % arg +
                "already verified automatically; pass [] (default), " +
                "[\"--dry-run\"], or a minimal non-help invocation.",
            )

    pkg = native.package_name()
    resolved_tool_name = tool_name or name
    if resolved_tool_name != name:
        rel_suffix = "%s/%s" % (name, resolved_tool_name)
    else:
        rel_suffix = name
    launcher_relpath = "%s/%s" % (pkg, rel_suffix) if pkg else rel_suffix

    test_args = [
        "--launcher-relpath=%s" % launcher_relpath,
        "--expected-exit-code=%d" % verify_expected_exit_code,
    ]
    if expect_runtime_tools:
        test_args.append("--expect-runtime-tools")
    for arg in verify_args:
        test_args.append("--verify-arg=%s" % arg)
    for k in sorted(verify_env.keys()):
        test_args.append("--verify-env=%s=%s" % (k, verify_env[k]))

    host_test(
        name = name + "_verify_test",
        binary = "//build/bazel/scripts:verify_fx_host_tool",
        data = [":" + name] + verify_data,
        test_args = test_args,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        visibility = ["//visibility:private"],
    )

def _fx_host_tool_impl(
        name,
        visibility,
        binary,
        data,
        runtime_tools,
        tool_name,
        verify_args,
        verify_data,
        verify_env,
        verify_expected_exit_code,
        testonly):
    fx_host_tool_bundle(
        name = name,
        binary = binary,
        tool_name = tool_name or name,
        is_script_entry = False,
        data = data,
        runtime_tools = runtime_tools,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        visibility = visibility,
        testonly = testonly,
    )
    _define_fx_host_tool_verify_test(
        name = name,
        tool_name = tool_name,
        verify_args = verify_args,
        verify_data = verify_data,
        verify_env = verify_env,
        verify_expected_exit_code = verify_expected_exit_code,
        expect_runtime_tools = bool(runtime_tools),
    )

fx_host_tool = macro(
    implementation = _fx_host_tool_impl,
    doc = """Packages a compiled binary or CIPD prebuilt into a self-contained fx host tool bundle.

    Produces:
      - `<tool_name>` (executable launcher script)
      - `<tool_name>.runtime_dir/` (TreeArtifact with staged runtime, runfiles,
        and `sources.manifest` for fast staleness checks)
      - `<name>_verify_test` (auto-generated hermetic `host_test` verifying
        `--help` and `verify_args` under a scrubbed PATH)

    For Python (`.py`) or shell (`.sh`) scripts that require Bazel `deps`,
    `data`, or `runtime_tools`, use `fx_script_host_tool` instead.
    """,
    attrs = {
        "binary": attr.label(
            mandatory = True,
            allow_files = True,
            doc = "Label of an executable target (`cc_binary`, `rust_binary`, `go_binary`, `py_binary`, `sh_binary`, or `cipd_prebuilt_file`).",
        ),
        "data": attr.label_list(
            default = [],
            allow_files = True,
            doc = "Additional runtime data files/targets.",
        ),
        "runtime_tools": attr.label_list(
            default = [],
            allow_files = True,
            configurable = False,
            doc = "Other host tool executable targets required at runtime (staged into `<tool_name>.runtime_dir/.bin/` and prepended to `PATH`).",
        ),
        "tool_name": attr.string(
            default = "",
            configurable = False,
            doc = "Override output launcher name (defaults to `name`).",
        ),
        "verify_args": attr.string_list(
            default = [],
            configurable = False,
            doc = "Arguments passed by `<name>_verify_test` (default `[]`). Pass `[\"--dry-run\"]` for mutating commands or a minimal non-help invocation for pass-through wrappers. `-h`/`--help` are rejected because `--help` is always tested automatically.",
        ),
        "verify_data": attr.label_list(
            default = [],
            allow_files = True,
            doc = "Optional extra data targets for `<name>_verify_test`.",
        ),
        "verify_env": attr.string_dict(
            default = {},
            configurable = False,
            doc = "Optional dict of extra environment variables for `<name>_verify_test`.",
        ),
        "verify_expected_exit_code": attr.int(
            default = 0,
            configurable = False,
            doc = "Expected exit code for `verify_args` (default `0`).",
        ),
        "testonly": attr.bool(
            default = False,
            configurable = False,
            doc = "Standard Bazel testonly flag.",
        ),
    },
)

def _fx_script_host_tool_impl(
        name,
        visibility,
        script,
        srcs,
        deps,
        data,
        runtime_tools,
        tool_name,
        verify_args,
        verify_data,
        verify_env,
        verify_expected_exit_code,
        testonly):
    script_name = script.name
    if not (script_name.endswith(".py") or script_name.endswith(".sh")):
        fail("fx_script_host_tool `script` must be a .py or .sh file (got %r); use fx_host_tool with `binary` for compiled targets." % str(script))

    wrapped_binary = script
    extra_data = list(data)

    if script_name.endswith(".py"):
        bin_target_name = name + "_fx_py_bin"
        py_binary(
            name = bin_target_name,
            main = script,
            srcs = [script] + [s for s in srcs if s != script],
            imports = ["."],
            deps = deps,
            data = data,
            target_compatible_with = HOST_OS_CONSTRAINTS,
            testonly = testonly,
            visibility = ["//visibility:private"],
        )
        wrapped_binary = ":" + bin_target_name
    elif script_name.endswith(".sh"):
        sh_extra = []
        for item in srcs + deps:
            if item != script and item not in sh_extra and item not in extra_data:
                sh_extra.append(item)
        if sh_extra:
            extra_data = extra_data + sh_extra

    fx_host_tool_bundle(
        name = name,
        binary = wrapped_binary,
        tool_name = tool_name or name,
        is_script_entry = True,
        data = extra_data,
        runtime_tools = runtime_tools,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        visibility = visibility,
        testonly = testonly,
    )
    _define_fx_host_tool_verify_test(
        name = name,
        tool_name = tool_name,
        verify_args = verify_args,
        verify_data = verify_data,
        verify_env = verify_env,
        verify_expected_exit_code = verify_expected_exit_code,
        expect_runtime_tools = bool(runtime_tools),
    )

fx_script_host_tool = macro(
    implementation = _fx_script_host_tool_impl,
    doc = """Packages a `.py` or `.sh` script with Bazel dependencies into an fx host tool bundle.

    Note on `fx_script_host_tool` vs `"script"` in `fx_host_tools.json`:
      - Use `"script"` in `fx_host_tools.json` for standalone scripts in the
        checkout that can be executed directly without Bazel build steps,
        library `deps`, `data` runfiles, or staged `runtime_tools`.
      - Use `fx_script_host_tool` when a Python or shell script needs Bazel
        `deps` (e.g., `py_library`), `data` runfiles, or `runtime_tools`
        (such as CIPD prebuilts or other `fx_host_tool` targets) staged into a
        hermetic `<tool_name>.runtime_dir/` bundle.
    """,
    attrs = {
        "script": attr.label(
            mandatory = True,
            allow_single_file = True,
            configurable = False,
            doc = "Direct `.py` or `.sh` source file for the entry script.",
        ),
        "srcs": attr.label_list(
            default = [],
            allow_files = True,
            configurable = False,
            doc = "Additional source files when `script` is a `.py` or `.sh` file.",
        ),
        "deps": attr.label_list(
            default = [],
            configurable = False,
            doc = "Library dependencies when `script` is a `.py` or `.sh` file.",
        ),
        "data": attr.label_list(
            default = [],
            allow_files = True,
            configurable = False,
            doc = "Additional runtime data files/targets.",
        ),
        "runtime_tools": attr.label_list(
            default = [],
            allow_files = True,
            configurable = False,
            doc = "Other host tool executable targets required at runtime (staged into `<tool_name>.runtime_dir/.bin/` and prepended to `PATH`).",
        ),
        "tool_name": attr.string(
            default = "",
            configurable = False,
            doc = "Override output launcher name (defaults to `name`).",
        ),
        "verify_args": attr.string_list(
            default = [],
            configurable = False,
            doc = "Arguments passed by `<name>_verify_test` (default `[]`). Pass `[\"--dry-run\"]` for mutating commands or a minimal non-help invocation for pass-through wrappers. `-h`/`--help` are rejected because `--help` is always tested automatically.",
        ),
        "verify_data": attr.label_list(
            default = [],
            allow_files = True,
            doc = "Optional extra data targets for `<name>_verify_test`.",
        ),
        "verify_env": attr.string_dict(
            default = {},
            configurable = False,
            doc = "Optional dict of extra environment variables for `<name>_verify_test`.",
        ),
        "verify_expected_exit_code": attr.int(
            default = 0,
            configurable = False,
            doc = "Expected exit code for `verify_args` (default `0`).",
        ),
        "testonly": attr.bool(
            default = False,
            configurable = False,
            doc = "Standard Bazel testonly flag.",
        ),
    },
)
