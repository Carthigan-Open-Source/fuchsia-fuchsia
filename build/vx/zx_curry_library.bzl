# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel macros for generating VX Zircon ABI crates and Lean 4 ABI output via zither's `zxgen_curry` backend."""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/vx:vx_rust_library.bzl", "vx_rust_library")

visibility([
    "//build/vx/...",
    "//sdk/vx/...",
])

# Ordered list of Zircon syscalls currently modeled in //sdk/vx (dispatch-table order).
VX_SYSCALLS = [
    "zx_process_exit",
    "zx_handle_close",
    "zx_handle_duplicate",
    "zx_channel_create",
    "zx_channel_read",
    "zx_channel_write",
    "zx_channel_read_etc",
    "zx_channel_write_etc",
    "zx_eventpair_create",
    "zx_object_wait_one",
    "zx_object_wait_async",
    "zx_port_create",
    "zx_port_wait",
    "zx_vmo_create",
    "zx_vmar_map",
    "zx_vmar_unmap",
    "zx_channel_call",
    "zx_process_create",
    "zx_thread_create",
    "zx_process_start",
    "zx_vmar_allocate",
    "zx_vmar_destroy",
    "zx_vmo_read",
    "zx_vmo_write",
    "zx_vmo_create_child",
    "zx_vmo_get_size",
    "zx_system_get_page_size",
    "zx_object_get_property",
    "zx_object_set_property",
    "zx_handle_replace",
    "zx_vmo_replace_as_executable",
    "zx_resource_create",
    "zx_iob_writev",
    "zx_stream_create",
    "zx_stream_readv",
    "zx_stream_readv_at",
    "zx_stream_writev",
    "zx_stream_writev_at",
    "zx_stream_seek",
    "zx_event_create",
    "zx_object_signal",
    "zx_object_signal_peer",
    "zx_clock_get_monotonic",
    "zx_system_get_event",
    "zx_profile_create",
    "zx_object_set_profile",
    "zx_port_cancel",
    "zx_clock_get_boot",
    "zx_port_cancel_key",
    "zx_vmar_protect",
    "zx_cprng_draw",
]

def _zxgen_curry_gen_impl(ctx):
    out_dir = ctx.label.name + "_out"
    out_types = ctx.actions.declare_file(out_dir + "/vx_types_gen.rs")
    out_sys = ctx.actions.declare_file(out_dir + "/vx_sys_gen.rs")
    out_vdso = ctx.actions.declare_file(out_dir + "/vx_vdso_gen.rs")
    out_lean = ctx.actions.declare_file(out_dir + "/zx.lean")
    out_manifest = ctx.actions.declare_file(out_dir + "/outputs.json")

    args = ctx.actions.args()
    args.add("-ir", ctx.file.zx_ir)
    args.add("-backend", "zxgen_curry")
    if ctx.attr.syscalls:
        args.add("-syscalls", ",".join(ctx.attr.syscalls))
    args.add("-output-dir", out_types.dirname)
    args.add("-output-manifest", out_manifest)
    args.add("-source-dir", ".")

    ctx.actions.run(
        mnemonic = "ZitherZxgenCurry",
        progress_message = "Running zither (zxgen_curry) for " + ctx.label.name,
        executable = ctx.executable._tool,
        arguments = [args],
        inputs = [ctx.file.zx_ir],
        outputs = [out_types, out_sys, out_vdso, out_lean, out_manifest],
    )

    return [
        DefaultInfo(files = depset([out_types, out_sys, out_vdso, out_lean])),
        OutputGroupInfo(
            types = depset([out_types]),
            sys = depset([out_sys]),
            vdso = depset([out_vdso]),
            lean = depset([out_lean]),
        ),
    ]

_zxgen_curry_gen = rule(
    doc = "Internal rule invoking `//zircon/tools/zither` with `-backend zxgen_curry`.",
    implementation = _zxgen_curry_gen_impl,
    attrs = {
        "zx_ir": attr.label(
            doc = "`zx.fidl.json` IR target for library `zx`.",
            allow_single_file = [".json"],
            mandatory = True,
        ),
        "syscalls": attr.string_list(
            doc = "Ordered list of C syscall names to emit in dispatch-table order.",
            default = [],
        ),
        "_tool": attr.label(
            executable = True,
            cfg = "exec",
            default = Label("//zircon/tools/zither"),
        ),
    },
)

def _zx_curry_lean_impl(name, visibility):
    gen_name = name + "_gen"

    _zxgen_curry_gen(
        name = gen_name,
        zx_ir = Label("//zircon/vdso:zx"),
        syscalls = VX_SYSCALLS,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        visibility = ["//visibility:private"],
    )

    native.filegroup(
        name = name,
        srcs = [":" + gen_name],
        output_group = "lean",
        target_compatible_with = HOST_OS_CONSTRAINTS,
        visibility = visibility,
    )

zx_curry_lean = macro(
    doc = """Generates `zx.lean` from `//zircon/vdso:zx` and `VX_SYSCALLS` via zither's `zxgen_curry` backend.

    Used by `//sdk/vx/tcb/zircon/types:zx_golden_test` to keep the checked-in
    `//sdk/vx/tcb/zircon/types:Zx.lean` TCB file synchronized with `//zircon/vdso:zx`.
    """,
    implementation = _zx_curry_lean_impl,
    attrs = {},
)

def _zx_curry_types_library_impl(name, visibility, zx_ir, crate_name, tags):
    gen_name = name + "_gen"
    src_name = name + "_src"

    _zxgen_curry_gen(
        name = gen_name,
        zx_ir = zx_ir,
        tags = tags,
        visibility = ["//visibility:private"],
    )

    native.filegroup(
        name = src_name,
        srcs = [":" + gen_name],
        output_group = "types",
        tags = tags,
        visibility = ["//visibility:private"],
    )

    vx_rust_library(
        name = name,
        srcs = [":" + src_name],
        crate_name = crate_name,
        disable_clippy = True,
        proc_macro_deps = ["//sdk/vx/curry"],
        tags = tags,
        visibility = visibility,
        deps = ["//sdk/vx/curry:curry_abi"],
    )

zx_curry_types_library = macro(
    doc = "Generates `#![no_std]` `vx_types_gen` crate via zither's `zxgen_curry` backend.",
    implementation = _zx_curry_types_library_impl,
    attrs = {
        "zx_ir": attr.label(
            doc = "`zx.fidl.json` IR target for `//zircon/vdso:zx`.",
            default = Label("//zircon/vdso:zx"),
            configurable = False,
        ),
        "crate_name": attr.string(
            doc = "Rust crate name for the generated `vx_types_gen.rs` library.",
            default = "vx_types_gen",
            configurable = False,
        ),
        "tags": attr.string_list(
            doc = "Bazel tags applied to all generated targets.",
            default = [],
            configurable = False,
        ),
    },
)

def _zx_curry_sys_library_impl(name, visibility, zx_ir, syscalls, crate_name, types_dep, tags):
    gen_name = name + "_gen"
    src_name = name + "_src"

    _zxgen_curry_gen(
        name = gen_name,
        zx_ir = zx_ir,
        syscalls = syscalls,
        tags = tags,
        visibility = ["//visibility:private"],
    )

    native.filegroup(
        name = src_name,
        srcs = [":" + gen_name],
        output_group = "sys",
        tags = tags,
        visibility = ["//visibility:private"],
    )

    vx_rust_library(
        name = name,
        srcs = [":" + src_name],
        crate_name = crate_name,
        disable_clippy = True,
        tags = tags,
        visibility = visibility,
        deps = [types_dep],
    )

zx_curry_sys_library = macro(
    doc = "Generates `#![no_std]` `vx_sys` FFI crate via zither's `zxgen_curry` backend.",
    implementation = _zx_curry_sys_library_impl,
    attrs = {
        "zx_ir": attr.label(
            doc = "`zx.fidl.json` IR target for `//zircon/vdso:zx`.",
            default = Label("//zircon/vdso:zx"),
            configurable = False,
        ),
        "syscalls": attr.string_list(
            doc = "Ordered list of C syscall names to declare.",
            mandatory = True,
            configurable = False,
        ),
        "crate_name": attr.string(
            doc = "Rust crate name for the generated `vx_sys_gen.rs` library.",
            default = "vx_sys",
            configurable = False,
        ),
        "types_dep": attr.label(
            doc = "`vx_types` library target re-exported by `vx_sys`.",
            default = Label("//sdk/vx/vx_types"),
            configurable = False,
        ),
        "tags": attr.string_list(
            doc = "Bazel tags applied to all generated targets.",
            default = [],
            configurable = False,
        ),
    },
)

def _zx_curry_vdso_library_impl(
        name,
        visibility,
        zx_ir,
        syscalls,
        crate_name,
        types_dep,
        vdso_lookup_dep,
        tags):
    gen_name = name + "_gen"
    src_name = name + "_src"

    _zxgen_curry_gen(
        name = gen_name,
        zx_ir = zx_ir,
        syscalls = syscalls,
        tags = tags,
        visibility = ["//visibility:private"],
    )

    native.filegroup(
        name = src_name,
        srcs = [":" + gen_name],
        output_group = "vdso",
        tags = tags,
        visibility = ["//visibility:private"],
    )

    vx_rust_library(
        name = name,
        srcs = [":" + src_name],
        crate_name = crate_name,
        disable_clippy = True,
        proc_macro_deps = ["//sdk/vx/curry"],
        tags = tags,
        target_compatible_with = ["@platforms//cpu:arm64"],
        visibility = visibility,
        deps = [
            types_dep,
            vdso_lookup_dep,
        ],
    )

zx_curry_vdso_library = macro(
    doc = "Generates `#![no_std]` AArch64 `vx_vdso_trampolines` crate via zither's `zxgen_curry` backend.",
    implementation = _zx_curry_vdso_library_impl,
    attrs = {
        "zx_ir": attr.label(
            doc = "`zx.fidl.json` IR target for `//zircon/vdso:zx`.",
            default = Label("//zircon/vdso:zx"),
            configurable = False,
        ),
        "syscalls": attr.string_list(
            doc = "Ordered list of C syscall names to include in the dispatch table.",
            mandatory = True,
            configurable = False,
        ),
        "crate_name": attr.string(
            doc = "Rust crate name for the generated `vx_vdso_gen.rs` library.",
            default = "vx_vdso_trampolines",
            configurable = False,
        ),
        "types_dep": attr.label(
            doc = "`vx_types` library target consumed by generated vDSO trampolines.",
            default = Label("//sdk/vx/vx_types"),
            configurable = False,
        ),
        "vdso_lookup_dep": attr.label(
            doc = "`vx_vdso` library target providing `vx_vdso_lookup_symbol`.",
            default = Label("//sdk/vx/vx_vdso"),
            configurable = False,
        ),
        "tags": attr.string_list(
            doc = "Bazel tags applied to all generated targets.",
            default = [],
            configurable = False,
        ),
    },
)
