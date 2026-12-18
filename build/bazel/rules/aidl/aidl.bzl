# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel rules and macros for compiling AIDL interfaces and parcelables.

Equivalent to the GN templates in //src/lib/android/aidl/aidl.gni: `aidl()`,
`aidl_cpp()`, `aidl_ndk()`, and `aidl_rust()`.
"""

load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")
load(":providers.bzl", "AidlGenInfo", "AidlLibraryInfo")

visibility([
    "//build/bazel/rules/aidl/...",
    "//src/...",
    "//vendor/...",
])

_DEFAULT_AIDL_GEN = "//src/lib/android/aidl:aidl_gen"
_DEFAULT_AIDL_WRAPPER = "//src/lib/android/aidl:aidl_wrapper"
_DEFAULT_AIDL_RUST_GLUE = "//src/lib/android/aidl:aidl_rust_glue"
_DEFAULT_PERSISTABLE_BUNDLE_AIDL = "//:android_persistable_bundle_aidl"

_DEFAULT_CPP_RUNTIME_DEPS = [
    "//src/lib/android/binder",
    "//src/lib/android/core",
    "//src/lib/android/libbase",
]

_DEFAULT_RUST_RUNTIME_DEPS = [
    "//src/lib/android/binder/rust:binder",
    "//third_party/rust_crates/vendor:static_assertions",
]

_DEFAULT_RUST_PROC_MACRO_DEPS = [
    "//third_party/rust_crates/vendor:async-trait",
]

_VALID_BACKENDS = ["cpp", "rust", "ndk"]

def _combine_bases(base, bases):
    """Combines `base` and `bases` into a list."""
    return list(bases) + ([base] if base else [])

def _strip_dot_slash(path):
    """Strips leading `./` segments from a relative path."""
    clean = path.rstrip("/")
    for _ in range(len(clean)):
        if not clean.startswith("./"):
            break
        clean = clean[2:]
    return clean

def _resolve_base_dir(package, base):
    """Resolves a GN/Bazel `base` path string into a workspace-relative dir."""
    if base.startswith("//"):
        return base[2:].rstrip("/")
    clean = _strip_dot_slash(base)
    if clean == "." or clean == "":
        return package
    return (package + "/" + clean) if package else clean

def _find_relative_aidl_path(aidl_file, resolved_bases):
    """Returns `(sub_directory, stem)` of `aidl_file` relative to a matching base."""
    short_path = aidl_file.short_path
    for resolved_base in resolved_bases:
        if resolved_base == "":
            rel = short_path
        elif short_path.startswith(resolved_base + "/"):
            rel = short_path[len(resolved_base) + 1:]
        else:
            continue

        filename = rel.rsplit("/", 1)[-1]
        sub_directory = rel.rsplit("/", 1)[0] if "/" in rel else ""
        stem = filename[:-len(".aidl")] if filename.endswith(".aidl") else filename
        return sub_directory, stem

    fail("AIDL file `%s` is not under any configured base directory: %s" % (
        short_path,
        resolved_bases,
    ))

def _default_hash_files(base, bases, version, hash_files):
    """Infers package-local `.hash` file labels when `version` is set."""
    if hash_files != None:
        return hash_files
    if not version:
        return []
    result = []
    for entry in _combine_bases(base, bases):
        if entry.startswith("//"):
            continue
        clean = _strip_dot_slash(entry)
        if clean == "." or clean == "":
            result.append(".hash")
        else:
            result.append(clean + "/.hash")
    return result

def _resolve_execroot_dirs(resolved_dirs, files):
    """Maps workspace-relative dirs to deduplicated execroot-relative dirs.

    Matches each dir against `files` to preserve generated-file root prefixes
    (e.g. `bazel-out/...`), falling back to the raw workspace-relative dir when
    no file matches.

    Returns:
        `(execroot_dirs, matched_execroot_dirs)`, where `matched_execroot_dirs`
        contains only dirs that matched at least one file in `files`.
    """
    execroot_dirs = []
    seen_execroot_dirs = {}
    matched_execroot_dirs = []
    seen_matched_execroot_dirs = {}
    for resolved_dir in resolved_dirs:
        matched_any = False
        for f in files:
            if resolved_dir == "" or f.short_path.startswith(resolved_dir + "/"):
                matched_any = True
                matched_prefix = f.path[:-len(f.short_path)]
                execroot_dir = (matched_prefix + resolved_dir) if resolved_dir else matched_prefix.rstrip("/")
                if execroot_dir not in seen_execroot_dirs:
                    seen_execroot_dirs[execroot_dir] = True
                    execroot_dirs.append(execroot_dir)
                if execroot_dir not in seen_matched_execroot_dirs:
                    seen_matched_execroot_dirs[execroot_dir] = True
                    matched_execroot_dirs.append(execroot_dir)
        if not matched_any and resolved_dir not in seen_execroot_dirs:
            seen_execroot_dirs[resolved_dir] = True
            execroot_dirs.append(resolved_dir)
    return execroot_dirs, matched_execroot_dirs

def _aidl_gen_impl(ctx):
    if not ctx.attr.bases:
        fail("At least one of `base` or `bases` must be specified.")
    if ctx.attr.stability and not ctx.attr.version:
        fail("`version` must be defined when `stability` is defined.")

    backend = ctx.attr.backend
    resolved_bases = [_resolve_base_dir(ctx.label.package, b) for b in ctx.attr.bases]
    resolved_include_bases = [_resolve_base_dir(ctx.label.package, b) for b in ctx.attr.include_bases]
    gen_subdir = ctx.label.name

    aidl_sources = ctx.files.parcelables + ctx.files.interfaces

    # Track execroot-relative base dirs corresponding to actual input Files
    # (which handles both source files and generated files under bazel-out).
    execroot_bases, matched_execroot_bases = _resolve_execroot_dirs(
        resolved_bases,
        aidl_sources,
    )

    # Track execroot-relative import-only search dirs (`include_bases`).
    # Unlike `bases`, these do not require `.hash` files when `version` is set
    # and do not produce generated outputs.
    execroot_include_bases, _ = _resolve_execroot_dirs(
        resolved_include_bases,
        ctx.files.include_files + aidl_sources,
    )

    if ctx.attr.version:
        present_hash_paths = {h.path: True for h in ctx.files.hash_files}
        for execroot_base in matched_execroot_bases:
            expected_hash = (execroot_base + "/.hash") if execroot_base else ".hash"
            if expected_hash not in present_hash_paths:
                fail(
                    "Missing `.hash` file input `%s` for versioned AIDL target; pass it in `hash_files`." % expected_hash,
                )

    headers = []
    sources = []
    rust_files = []

    if backend in ("cpp", "ndk"):
        include_root = gen_subdir + ("/include/aidl" if backend == "ndk" else "/include")
        src_root = gen_subdir + "/src"

        for f in aidl_sources:
            sub_dir, raw_name = _find_relative_aidl_path(f, resolved_bases)
            sub_prefix = (sub_dir + "/") if sub_dir else ""
            has_i_prefix = len(raw_name) >= 2 and raw_name[0] == "I" and raw_name[1].isalpha() and raw_name[1].isupper()
            base_name = raw_name[1:] if has_i_prefix else raw_name
            headers.extend([
                ctx.actions.declare_file("%s/%s%s.h" % (include_root, sub_prefix, raw_name)),
                ctx.actions.declare_file("%s/%sBn%s.h" % (include_root, sub_prefix, base_name)),
                ctx.actions.declare_file("%s/%sBp%s.h" % (include_root, sub_prefix, base_name)),
            ])
            sources.append(
                ctx.actions.declare_file("%s/%s%s.cpp" % (src_root, sub_prefix, raw_name)),
            )
    elif backend == "rust":
        for f in aidl_sources:
            sub_dir, obj_name = _find_relative_aidl_path(f, resolved_bases)
            sub_prefix = (sub_dir + "/") if sub_dir else ""
            rust_files.append(
                ctx.actions.declare_file("%s/%s%s.rs" % (gen_subdir, sub_prefix, obj_name)),
            )

    aidl_package_file = ctx.actions.declare_file(gen_subdir + "/aidl_package")
    aidl_bases_file = ctx.actions.declare_file(gen_subdir + "/aidl_bases")
    aidl_rust_glue_args_file = ctx.actions.declare_file(gen_subdir + "/aidl_rust_glue_args")
    deps_d_file = ctx.actions.declare_file(gen_subdir + "/deps.d")
    meta_files = [aidl_package_file, aidl_bases_file, aidl_rust_glue_args_file, deps_d_file]

    aidl_sources_file = ctx.actions.declare_file(gen_subdir + "/aidl_sources")
    sources_args = ctx.actions.args()
    sources_args.add_all(aidl_sources)
    ctx.actions.write(
        output = aidl_sources_file,
        content = sources_args,
    )

    dependency_dir = aidl_package_file.dirname
    args = ctx.actions.args()
    args.add("--aidl-path", ctx.executable.aidl_gen)
    args.add("--dependency-dir", dependency_dir)
    args.add("--inputs-path", aidl_sources_file)
    if ctx.attr.version:
        args.add("--version", ctx.attr.version)
    for base_dir in execroot_bases:
        args.add("--base", base_dir)
    if ctx.file.persistable_bundle_aidl:
        pb_base = ctx.file.persistable_bundle_aidl.path.removesuffix("/android/os/PersistableBundle.aidl")
        args.add("--include-base", pb_base)
    for include_base_dir in execroot_include_bases:
        args.add("--include-base", include_base_dir)
    for dep in ctx.attr.deps:
        args.add("--deps", dep[AidlGenInfo].aidl_package_file.dirname)

    raw_args = []
    if backend in ("cpp", "ndk"):
        raw_args.extend([
            "--lang=" + backend,
            "-o",
            dependency_dir + "/src",
            "-h",
            dependency_dir + "/include",
        ])
    elif backend == "rust":
        raw_args.extend([
            "--lang=rust",
            "-o",
            dependency_dir,
        ])
    raw_args.append("--min_sdk_version=31")
    if ctx.attr.stability:
        raw_args.append("--stability=" + ctx.attr.stability)
    if ctx.attr.structured:
        raw_args.append("--structured")

    for raw_arg in raw_args:
        args.add("--args", raw_arg)

    direct_inputs = (
        aidl_sources +
        [aidl_sources_file] +
        ctx.files.hash_files +
        ctx.files.include_files +
        ([ctx.file.persistable_bundle_aidl] if ctx.file.persistable_bundle_aidl else [])
    )
    transitive_deps_files = [dep[AidlGenInfo].transitive_aidl_files for dep in ctx.attr.deps]

    outputs = headers + sources + rust_files + meta_files
    ctx.actions.run(
        executable = ctx.executable.aidl_wrapper,
        tools = [ctx.executable.aidl_gen],
        arguments = [args],
        inputs = depset(direct = direct_inputs, transitive = transitive_deps_files),
        outputs = outputs,
        mnemonic = "AidlGen",
        progress_message = "Generating AIDL (%s) bindings for %%{label}" % backend,
    )

    exported_files = headers + sources + rust_files
    transitive_aidl_files = depset(
        direct = aidl_sources + ctx.files.hash_files + ctx.files.include_files + [
            aidl_package_file,
            aidl_bases_file,
            aidl_rust_glue_args_file,
        ],
        transitive = transitive_deps_files,
    )

    return [
        DefaultInfo(files = depset(exported_files)),
        AidlGenInfo(
            headers = depset(headers),
            sources = depset(sources),
            rust_files = depset(rust_files),
            aidl_package_file = aidl_package_file,
            aidl_bases_file = aidl_bases_file,
            aidl_rust_glue_args_file = aidl_rust_glue_args_file,
            transitive_aidl_files = transitive_aidl_files,
        ),
    ]

_aidl_gen = rule(
    doc = "Runs `aidl_wrapper` and `aidl_gen` to generate AIDL bindings for a single backend.",
    implementation = _aidl_gen_impl,
    attrs = {
        "backend": attr.string(
            doc = "Target backend (`\"cpp\"`, `\"ndk\"`, or `\"rust\"`).",
            mandatory = True,
            values = _VALID_BACKENDS,
        ),
        "bases": attr.string_list(
            doc = "AIDL base directory paths.",
            mandatory = True,
        ),
        "include_bases": attr.string_list(
            doc = "Additional AIDL import search paths (-I) that do not contain this library's own sources.",
        ),
        "include_files": attr.label_list(
            doc = "Optional `.aidl` files located under `include_bases` required in the Bazel action sandbox.",
            allow_files = [".aidl"],
        ),
        "parcelables": attr.label_list(
            doc = "Parcelable `.aidl` source files.",
            allow_files = [".aidl"],
        ),
        "interfaces": attr.label_list(
            doc = "Interface `.aidl` source files.",
            allow_files = [".aidl"],
        ),
        "deps": attr.label_list(
            doc = "Generated AIDL dependency targets (`*_aidl`).",
            providers = [AidlGenInfo],
        ),
        "stability": attr.string(
            doc = "Stability requirement (e.g. `\"vintf\"`).",
        ),
        "structured": attr.bool(
            doc = "Whether to enable structured AIDL (`--structured`).",
            default = True,
        ),
        "version": attr.string(
            doc = "Stable interface version.",
        ),
        "hash_files": attr.label_list(
            doc = "Optional `.hash` files required in the Bazel action sandbox when `version` is set.",
            allow_files = True,
        ),
        "aidl_gen": attr.label(
            doc = "Executable label for the `aidl_gen` compiler binary.",
            mandatory = True,
            executable = True,
            cfg = "exec",
        ),
        "aidl_wrapper": attr.label(
            doc = "Executable label for `aidl_wrapper`.",
            default = _DEFAULT_AIDL_WRAPPER,
            executable = True,
            cfg = "exec",
        ),
        "persistable_bundle_aidl": attr.label(
            doc = "`PersistableBundle.aidl` file whose base directory is passed to `aidl_wrapper`.",
            default = _DEFAULT_PERSISTABLE_BUNDLE_AIDL,
            allow_single_file = [".aidl"],
        ),
    },
)

def _aidl_headers_wrapper_impl(ctx):
    return [DefaultInfo(files = ctx.attr.aidl_gen_target[AidlGenInfo].headers)]

_aidl_headers_wrapper = rule(
    doc = "Exposes generated C++ header files from `_aidl_gen`.",
    implementation = _aidl_headers_wrapper_impl,
    attrs = {
        "aidl_gen_target": attr.label(
            mandatory = True,
            providers = [AidlGenInfo],
        ),
    },
)

def _aidl_sources_wrapper_impl(ctx):
    return [DefaultInfo(files = ctx.attr.aidl_gen_target[AidlGenInfo].sources)]

_aidl_sources_wrapper = rule(
    doc = "Exposes generated C++ source files from `_aidl_gen`.",
    implementation = _aidl_sources_wrapper_impl,
    attrs = {
        "aidl_gen_target": attr.label(
            mandatory = True,
            providers = [AidlGenInfo],
        ),
    },
)

def _aidl_rust_glue_impl(ctx):
    gen_info = ctx.attr.aidl_gen_target[AidlGenInfo]
    rust_files = gen_info.rust_files.to_list()
    if not rust_files:
        fail("`aidl_rust()` requires at least one `.aidl` file in `parcelables` or `interfaces`.")

    root_rust_file = ctx.outputs.out
    args = ctx.actions.args()
    args.add(root_rust_file)
    args.add(gen_info.aidl_package_file.dirname)
    args.add_all(rust_files)
    args.add("@" + gen_info.aidl_rust_glue_args_file.path)

    ctx.actions.run(
        executable = ctx.executable.aidl_rust_glue,
        arguments = [args],
        inputs = depset(
            direct = [gen_info.aidl_rust_glue_args_file],
            transitive = [gen_info.rust_files],
        ),
        outputs = [root_rust_file],
        mnemonic = "AidlRustGlue",
        progress_message = "Generating AIDL Rust crate root for %{label}",
    )

    return [DefaultInfo(files = depset([root_rust_file]))]

_aidl_rust_glue = rule(
    doc = "Runs `aidl_rust_glue` to generate the top-level Rust crate root file.",
    implementation = _aidl_rust_glue_impl,
    attrs = {
        "aidl_gen_target": attr.label(
            mandatory = True,
            providers = [AidlGenInfo],
        ),
        "out": attr.output(
            mandatory = True,
        ),
        "aidl_rust_glue": attr.label(
            default = _DEFAULT_AIDL_RUST_GLUE,
            executable = True,
            cfg = "exec",
        ),
    },
)

def _aidl_library_rule_impl(ctx):
    if not ctx.attr.bases:
        fail("At least one of `base` or `bases` must be specified.")
    if ctx.attr.stability and not ctx.attr.version:
        fail("`version` must be defined when `stability` is defined.")
    aidl_files = ctx.files.parcelables + ctx.files.interfaces
    return [
        DefaultInfo(files = depset(aidl_files)),
        AidlLibraryInfo(
            name = ctx.label.name,
            bases = ctx.attr.bases,
            include_bases = ctx.attr.include_bases,
            parcelables = depset(ctx.files.parcelables),
            interfaces = depset(ctx.files.interfaces),
            transitive_aidl_files = depset(
                direct = aidl_files + ctx.files.include_files,
                transitive = [dep[AidlLibraryInfo].transitive_aidl_files for dep in ctx.attr.deps],
            ),
            stability = ctx.attr.stability if ctx.attr.stability else None,
            structured = ctx.attr.structured,
            version = ctx.attr.version if ctx.attr.version else None,
        ),
    ]

_aidl_library_rule = rule(
    doc = "Provides `AidlLibraryInfo` for an `aidl()` target.",
    implementation = _aidl_library_rule_impl,
    attrs = {
        "bases": attr.string_list(mandatory = True),
        "include_bases": attr.string_list(),
        "include_files": attr.label_list(allow_files = [".aidl"]),
        "parcelables": attr.label_list(allow_files = [".aidl"]),
        "interfaces": attr.label_list(allow_files = [".aidl"]),
        "deps": attr.label_list(providers = [AidlLibraryInfo]),
        "stability": attr.string(),
        "structured": attr.bool(default = True),
        "version": attr.string(),
    },
)

def _infer_rust_crate_name(package_name, base, bases, parcelables, interfaces, rust_crate_name):
    """Infers the Rust crate name from the AIDL package relative to `base`/`bases`."""
    if rust_crate_name:
        return rust_crate_name
    if not parcelables and not interfaces:
        return "invalid_empty_aidl_crate"

    resolved_bases = [_resolve_base_dir(package_name, b) for b in _combine_bases(base, bases)]
    inferred_package = ""

    for f in parcelables + interfaces:
        # Reconstruct workspace-relative path of the `.aidl` file `Label`.
        short_path = (f.package + "/" + f.name) if f.package else f.name
        for resolved_base in resolved_bases:
            if resolved_base == "":
                rel = short_path
            elif short_path.startswith(resolved_base + "/"):
                rel = short_path[len(resolved_base) + 1:]
            else:
                continue
            sub_dir = rel.rsplit("/", 1)[0] if "/" in rel else "."
            if inferred_package == "" or inferred_package.replace(sub_dir, "", 1) != "":
                inferred_package = sub_dir
            break

    if inferred_package == "." or inferred_package == "":
        fail(
            "Failed to infer AIDL package name. The `.aidl` files should be located under a path like " +
            "${base}/my/package/name/SomeFile.aidl, or `rust_crate_name` should be specified.",
        )
    return inferred_package.replace("/", "_")

def _common_aidl_cc_impl(
        *,
        name,
        visibility,
        backend,
        base,
        bases,
        include_bases,
        include_files,
        parcelables,
        interfaces,
        deps,
        stability,
        structured,
        version,
        is_bootstrap,
        hash_files,
        aidl_gen,
        aidl_wrapper,
        persistable_bundle_aidl,
        runtime_deps,
        tags,
        testonly):
    all_bases = _combine_bases(base, bases)
    aidl_gen_name = name + "_aidl"
    aidl_dep_labels = [dep.same_package_label(dep.name + "_aidl") for dep in deps]

    gen_kwargs = {
        "name": aidl_gen_name,
        "backend": backend,
        "bases": all_bases,
        "include_bases": include_bases,
        "include_files": include_files,
        "parcelables": parcelables,
        "interfaces": interfaces,
        "deps": aidl_dep_labels,
        "stability": stability,
        "structured": structured,
        "version": version,
        "hash_files": hash_files,
        "aidl_gen": aidl_gen if aidl_gen != None else Label(_DEFAULT_AIDL_GEN),
        "tags": tags,
        "testonly": testonly,
        "visibility": visibility,
    }
    if aidl_wrapper != None:
        gen_kwargs["aidl_wrapper"] = aidl_wrapper
    if persistable_bundle_aidl != None:
        gen_kwargs["persistable_bundle_aidl"] = persistable_bundle_aidl

    _aidl_gen(**gen_kwargs)

    helper_visibility = visibility if is_bootstrap else ["//visibility:private"]
    headers_name = name + "_aidl_headers"
    _aidl_headers_wrapper(
        name = headers_name,
        aidl_gen_target = ":" + aidl_gen_name,
        tags = tags,
        testonly = testonly,
        visibility = helper_visibility,
    )

    sources_name = name + "_aidl_sources"
    _aidl_sources_wrapper(
        name = sources_name,
        aidl_gen_target = ":" + aidl_gen_name,
        tags = tags,
        testonly = testonly,
        visibility = helper_visibility,
    )

    if is_bootstrap:
        native.filegroup(
            name = name,
            srcs = [":" + aidl_gen_name],
            tags = tags,
            testonly = testonly,
            visibility = visibility,
        )
        fx_cc_library(
            name = name + "_include",
            hdrs = [":" + headers_name],
            strip_include_prefix = aidl_gen_name + "/include",
            tags = tags,
            testonly = testonly,
            visibility = visibility,
        )
        return

    effective_runtime_deps = runtime_deps if runtime_deps else _DEFAULT_CPP_RUNTIME_DEPS
    defines = ["BINDER_STABILITY_SUPPORT"] if backend == "ndk" else []

    fx_cc_library(
        name = name,
        srcs = [":" + sources_name],
        hdrs = [":" + headers_name],
        # In GN, aidl_cpp() and aidl_ndk() inherit //src/lib/android:android_config
        # via //src/lib/android/binder's public_configs (including
        # -Wno-inconsistent-missing-override for generated Bn*.h methods).
        build_flags = ["//src/lib/android:android_config"],
        copts = ["-Wno-deprecated-anon-enum-enum-conversion"],
        defines = defines,
        # Expose generated headers via `includes` (emitted as `-isystem`) so
        # downstream C++ consumers including generated Bn*.h do not fail
        # `-Werror,-Winconsistent-missing-override` without disabling the
        # warning across their own sources.
        includes = [aidl_gen_name + "/include"],
        deps = effective_runtime_deps + deps,
        alwayslink = True,
        tags = tags,
        testonly = testonly,
        visibility = visibility,
    )

def _aidl_cpp_impl(
        name,
        visibility,
        base,
        bases,
        include_bases,
        include_files,
        parcelables,
        interfaces,
        deps,
        stability,
        structured,
        version,
        is_bootstrap,
        hash_files,
        aidl_gen,
        aidl_wrapper,
        persistable_bundle_aidl,
        runtime_deps,
        tags,
        testonly):
    _common_aidl_cc_impl(
        name = name,
        visibility = visibility,
        backend = "cpp",
        base = base,
        bases = bases,
        include_bases = include_bases,
        include_files = include_files,
        parcelables = parcelables,
        interfaces = interfaces,
        deps = deps,
        stability = stability,
        structured = structured,
        version = version,
        is_bootstrap = is_bootstrap,
        hash_files = hash_files,
        aidl_gen = aidl_gen,
        aidl_wrapper = aidl_wrapper,
        persistable_bundle_aidl = persistable_bundle_aidl,
        runtime_deps = runtime_deps,
        tags = tags,
        testonly = testonly,
    )

def _aidl_ndk_impl(
        name,
        visibility,
        base,
        bases,
        include_bases,
        include_files,
        parcelables,
        interfaces,
        deps,
        stability,
        structured,
        version,
        hash_files,
        aidl_gen,
        aidl_wrapper,
        persistable_bundle_aidl,
        runtime_deps,
        tags,
        testonly):
    _common_aidl_cc_impl(
        name = name,
        visibility = visibility,
        backend = "ndk",
        base = base,
        bases = bases,
        include_bases = include_bases,
        include_files = include_files,
        parcelables = parcelables,
        interfaces = interfaces,
        deps = deps,
        stability = stability,
        structured = structured,
        version = version,
        is_bootstrap = False,
        hash_files = hash_files,
        aidl_gen = aidl_gen,
        aidl_wrapper = aidl_wrapper,
        persistable_bundle_aidl = persistable_bundle_aidl,
        runtime_deps = runtime_deps,
        tags = tags,
        testonly = testonly,
    )

def _aidl_rust_impl(
        name,
        visibility,
        base,
        bases,
        include_bases,
        include_files,
        parcelables,
        interfaces,
        deps,
        extra_rust_deps,
        stability,
        structured,
        version,
        rust_crate_name,
        hash_files,
        aidl_gen,
        aidl_wrapper,
        aidl_rust_glue,
        persistable_bundle_aidl,
        runtime_deps,
        tags,
        testonly):
    all_bases = _combine_bases(base, bases)
    crate_name = _infer_rust_crate_name(
        native.package_name(),
        base,
        bases,
        parcelables,
        interfaces,
        rust_crate_name,
    )

    aidl_gen_name = name + "_aidl"
    aidl_dep_labels = [dep.same_package_label(dep.name + "_aidl") for dep in deps]

    gen_kwargs = {
        "name": aidl_gen_name,
        "backend": "rust",
        "bases": all_bases,
        "include_bases": include_bases,
        "include_files": include_files,
        "parcelables": parcelables,
        "interfaces": interfaces,
        "deps": aidl_dep_labels,
        "stability": stability,
        "structured": structured,
        "version": version,
        "hash_files": hash_files,
        "aidl_gen": aidl_gen if aidl_gen != None else Label(_DEFAULT_AIDL_GEN),
        "tags": tags,
        "testonly": testonly,
        "visibility": visibility,
    }
    if aidl_wrapper != None:
        gen_kwargs["aidl_wrapper"] = aidl_wrapper
    if persistable_bundle_aidl != None:
        gen_kwargs["persistable_bundle_aidl"] = persistable_bundle_aidl

    _aidl_gen(**gen_kwargs)

    glue_name = name + "_aidl_rust_glue"
    glue_out = name + "_aidl_rust_glue.rs"
    glue_kwargs = {
        "name": glue_name,
        "aidl_gen_target": ":" + aidl_gen_name,
        "out": glue_out,
        "tags": tags,
        "testonly": testonly,
        "visibility": visibility,
    }
    if aidl_rust_glue != None:
        glue_kwargs["aidl_rust_glue"] = aidl_rust_glue

    _aidl_rust_glue(**glue_kwargs)

    effective_runtime_deps = runtime_deps if runtime_deps else _DEFAULT_RUST_RUNTIME_DEPS

    rustc_library(
        name = name,
        crate_name = crate_name,
        srcs = [":" + glue_out],
        crate_root = ":" + glue_out,
        edition = "2024",
        deps = effective_runtime_deps + deps + extra_rust_deps,
        proc_macro_deps = _DEFAULT_RUST_PROC_MACRO_DEPS,
        build_flags = ["//src/lib/android:android_aidl_rust_config"],
        disable_clippy = True,
        tags = tags,
        testonly = testonly,
        visibility = visibility,
    )

def _aidl_impl(
        name,
        visibility,
        base,
        bases,
        include_bases,
        include_files,
        parcelables,
        interfaces,
        deps,
        extra_rust_deps,
        backends,
        stability,
        structured,
        version,
        rust_crate_name,
        hash_files,
        aidl_gen,
        aidl_wrapper,
        aidl_rust_glue,
        persistable_bundle_aidl,
        cc_runtime_deps,
        rust_runtime_deps,
        tags,
        testonly):
    all_bases = _combine_bases(base, bases)
    selected_backends = backends if backends else _VALID_BACKENDS
    for backend in selected_backends:
        if backend not in _VALID_BACKENDS:
            fail("Unsupported AIDL backend %r; expected one of %s." % (backend, _VALID_BACKENDS))

    _aidl_library_rule(
        name = name,
        bases = all_bases,
        include_bases = include_bases,
        include_files = include_files,
        parcelables = parcelables,
        interfaces = interfaces,
        deps = deps,
        stability = stability,
        structured = structured,
        version = version,
        tags = tags,
        testonly = testonly,
        visibility = visibility,
    )

    common_kwargs = {
        "base": base,
        "bases": bases,
        "include_bases": include_bases,
        "include_files": include_files,
        "parcelables": parcelables,
        "interfaces": interfaces,
        "stability": stability,
        "structured": structured,
        "version": version,
        "hash_files": hash_files,
        "aidl_gen": aidl_gen,
        "aidl_wrapper": aidl_wrapper,
        "persistable_bundle_aidl": persistable_bundle_aidl,
        "tags": tags,
        "testonly": testonly,
        "visibility": visibility,
    }

    for backend in selected_backends:
        backend_target_name = name + "_" + backend
        backend_deps = [dep.same_package_label(dep.name + "_" + backend) for dep in deps]
        if backend == "cpp":
            _aidl_cpp(
                name = backend_target_name,
                deps = backend_deps,
                runtime_deps = cc_runtime_deps,
                **common_kwargs
            )
        elif backend == "ndk":
            _aidl_ndk(
                name = backend_target_name,
                deps = backend_deps,
                runtime_deps = cc_runtime_deps,
                **common_kwargs
            )
        elif backend == "rust":
            _aidl_rust(
                name = backend_target_name,
                deps = backend_deps,
                extra_rust_deps = extra_rust_deps,
                rust_crate_name = rust_crate_name,
                aidl_rust_glue = aidl_rust_glue,
                runtime_deps = rust_runtime_deps,
                **common_kwargs
            )

_COMMON_AIDL_MACRO_ATTRS = {
    "base": attr.string(
        doc = "Base path for the AIDL library (`base` or `bases` is required).",
        default = "",
        configurable = False,
    ),
    "bases": attr.string_list(
        doc = "Base paths for the AIDL library (`base` or `bases` is required).",
        default = [],
        configurable = False,
    ),
    "include_bases": attr.string_list(
        doc = "Additional AIDL import search paths (-I) that do not contain this library's own sources. No `.hash` file is required when `version` is set, and no outputs are generated from them. Propagated to dependent AIDL targets.",
        default = [],
        configurable = False,
    ),
    "include_files": attr.label_list(
        doc = "Optional `.aidl` files located under `include_bases` required in the Bazel action sandbox.",
        default = [],
        allow_files = [".aidl"],
        configurable = False,
    ),
    "parcelables": attr.label_list(
        doc = "List of `.aidl` parcelable source files defined by the library.",
        default = [],
        allow_files = [".aidl"],
        configurable = False,
    ),
    "interfaces": attr.label_list(
        doc = "List of `.aidl` interface source files defined by the library.",
        default = [],
        allow_files = [".aidl"],
        configurable = False,
    ),
    "deps": attr.label_list(
        doc = "AIDL library dependencies.",
        default = [],
        configurable = False,
    ),
    "stability": attr.string(
        doc = "Stability requirement of this interface (e.g. `\"vintf\"`).",
        default = "",
        configurable = False,
    ),
    "structured": attr.bool(
        doc = "Whether to use structured AIDL.",
        default = True,
        configurable = False,
    ),
    "version": attr.string(
        doc = "Stable AIDL version string; required when `stability` is set.",
        default = "",
        configurable = False,
    ),
    "hash_files": attr.label_list(
        doc = "Optional `.hash` files required in the Bazel sandbox when `version` is set and `base` is outside the package.",
        default = [],
        allow_files = True,
        configurable = False,
    ),
    "aidl_gen": attr.label(
        doc = "Optional override for the `aidl_gen` compiler executable.",
        executable = True,
        cfg = "exec",
        configurable = False,
    ),
    "aidl_wrapper": attr.label(
        doc = "Optional override for the `aidl_wrapper` executable.",
        executable = True,
        cfg = "exec",
        configurable = False,
    ),
    "persistable_bundle_aidl": attr.label(
        doc = "Optional override for `PersistableBundle.aidl`.",
        allow_single_file = [".aidl"],
        configurable = False,
    ),
    "tags": attr.string_list(
        doc = "Standard meaning.",
        default = [],
        configurable = False,
    ),
    "testonly": attr.bool(
        doc = "Standard meaning.",
        default = False,
        configurable = False,
    ),
}

_aidl_cpp = macro(
    doc = """Internal symbolic macro implementing `aidl_cpp()`.""",
    implementation = _aidl_cpp_impl,
    attrs = _COMMON_AIDL_MACRO_ATTRS | {
        "is_bootstrap": attr.bool(
            doc = "If True, generates AIDL sources without compiling a C++ library.",
            default = False,
            configurable = False,
        ),
        "runtime_deps": attr.label_list(
            doc = "Optional override for C++ runtime dependencies (defaults to `//src/lib/android/{binder,core,libbase}`).",
            default = [],
            configurable = False,
        ),
    },
)

def aidl_cpp(
        *,
        name,
        base = "",
        bases = [],
        version = "",
        hash_files = None,
        **kwargs):
    """Generates AIDL C++ bindings using the `cpp` backend.

    Equivalent to GN `aidl_cpp()` in //src/lib/android/aidl/aidl.gni, which
    bazel2gn converts it to. Infers package-local `.hash` files in `hash_files`
    when `version` is set and `hash_files` is omitted.
    """
    _aidl_cpp(
        name = name,
        base = base,
        bases = bases,
        version = version,
        hash_files = _default_hash_files(base, bases, version, hash_files),
        **kwargs
    )

_aidl_ndk = macro(
    doc = """Internal symbolic macro implementing `aidl_ndk()`.""",
    implementation = _aidl_ndk_impl,
    attrs = _COMMON_AIDL_MACRO_ATTRS | {
        "runtime_deps": attr.label_list(
            doc = "Optional override for C++ runtime dependencies (defaults to `//src/lib/android/{binder,core,libbase}`).",
            default = [],
            configurable = False,
        ),
    },
)

def aidl_ndk(
        *,
        name,
        base = "",
        bases = [],
        version = "",
        hash_files = None,
        **kwargs):
    """Generates AIDL C++ bindings using the `ndk` backend.

    Equivalent to GN `aidl_ndk()` in //src/lib/android/aidl/aidl.gni, which
    bazel2gn converts it to. Infers package-local `.hash` files in `hash_files`
    when `version` is set and `hash_files` is omitted.
    """
    _aidl_ndk(
        name = name,
        base = base,
        bases = bases,
        version = version,
        hash_files = _default_hash_files(base, bases, version, hash_files),
        **kwargs
    )

_aidl_rust = macro(
    doc = """Internal symbolic macro implementing `aidl_rust()`.""",
    implementation = _aidl_rust_impl,
    attrs = _COMMON_AIDL_MACRO_ATTRS | {
        "extra_rust_deps": attr.label_list(
            doc = "Non-AIDL Rust crate dependencies added to the generated `rustc_library` (e.g., crates implementing custom `rust_type` parcelables). Not propagated to dependent AIDL targets.",
            default = [],
            configurable = False,
        ),
        "rust_crate_name": attr.string(
            doc = "Name of the generated Rust crate. If omitted, inferred from the directory path relative to `base`.",
            default = "",
            configurable = False,
        ),
        "aidl_rust_glue": attr.label(
            doc = "Optional override for the `aidl_rust_glue` executable.",
            executable = True,
            cfg = "exec",
            configurable = False,
        ),
        "runtime_deps": attr.label_list(
            doc = "Optional override for Rust runtime dependencies.",
            default = [],
            configurable = False,
        ),
    },
)

def aidl_rust(
        *,
        name,
        base = "",
        bases = [],
        version = "",
        hash_files = None,
        **kwargs):
    """Generates AIDL Rust bindings.

    Equivalent to GN `aidl_rust()` in //src/lib/android/aidl/aidl.gni, which
    bazel2gn converts it to. Infers package-local `.hash` files in `hash_files`
    when `version` is set and `hash_files` is omitted.
    """
    _aidl_rust(
        name = name,
        base = base,
        bases = bases,
        version = version,
        hash_files = _default_hash_files(base, bases, version, hash_files),
        **kwargs
    )

_aidl = macro(
    doc = """Internal symbolic macro implementing `aidl()`.""",
    implementation = _aidl_impl,
    attrs = _COMMON_AIDL_MACRO_ATTRS | {
        "backends": attr.string_list(
            doc = "List of backends to generate bindings for. Defaults to `[\"cpp\", \"rust\", \"ndk\"]`.",
            default = [],
            configurable = False,
        ),
        "extra_rust_deps": attr.label_list(
            doc = "Non-AIDL Rust crate dependencies added to the generated `rustc_library` (e.g., crates implementing custom `rust_type` parcelables). Not propagated to dependent AIDL targets. Only relevant for the `\"rust\"` backend.",
            default = [],
            configurable = False,
        ),
        "rust_crate_name": attr.string(
            doc = "Name of the generated Rust crate. Only used by the `\"rust\"` backend.",
            default = "",
            configurable = False,
        ),
        "aidl_rust_glue": attr.label(
            doc = "Optional override for the `aidl_rust_glue` executable.",
            executable = True,
            cfg = "exec",
            configurable = False,
        ),
        "cc_runtime_deps": attr.label_list(
            doc = "Optional override for C++/NDK runtime dependencies.",
            default = [],
            configurable = False,
        ),
        "rust_runtime_deps": attr.label_list(
            doc = "Optional override for Rust runtime dependencies.",
            default = [],
            configurable = False,
        ),
    },
)

def aidl(
        *,
        name,
        base = "",
        bases = [],
        version = "",
        hash_files = None,
        **kwargs):
    """Generates AIDL bindings for one or more backends (`cpp`, `rust`, `ndk`).

    Equivalent to GN `aidl()` in //src/lib/android/aidl/aidl.gni, which
    bazel2gn converts it to. Creates `<name>` (`AidlLibraryInfo`) plus
    `<name>_<backend>` for each selected backend. Infers package-local `.hash`
    files in `hash_files` when `version` is set and `hash_files` is omitted.
    """
    _aidl(
        name = name,
        base = base,
        bases = bases,
        version = version,
        hash_files = _default_hash_files(base, bases, version, hash_files),
        **kwargs
    )
