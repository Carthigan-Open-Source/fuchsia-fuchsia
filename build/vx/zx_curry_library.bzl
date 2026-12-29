# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel macros for generating VX Zircon ABI crates and Lean 4 ABI output via zither's `zxgen_curry` backend."""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/vx:lean_library.bzl", "lean_library")
load("//build/vx:vx_rust_library.bzl", "vx_rust_library")

visibility([
    "//build/vx/...",
    "//sdk/vx/...",
])

# Ordered list of public, stable Zircon vDSO syscalls modeled in //sdk/vx
# (dispatch-table order, 137 entries). `@internal` kernel-trap entry points are
# excluded because they are not exported by the vDSO ELF.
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
    "zx_clock_get_boot",
    "zx_port_cancel_key",
    "zx_vmar_protect",
    "zx_cprng_draw",
    "zx_port_queue",
    "zx_thread_start",
    "zx_thread_exit",
    "zx_object_get_info",
    "zx_object_get_child",
    "zx_object_wait_many",
    "zx_job_create",
    "zx_job_set_policy",
    "zx_job_set_critical",
    "zx_task_kill",
    "zx_task_suspend",
    "zx_task_create_exception_channel",
    "zx_exception_get_thread",
    "zx_exception_get_process",
    "zx_process_read_memory",
    "zx_process_write_memory",
    "zx_socket_create",
    "zx_socket_read",
    "zx_socket_write",
    "zx_socket_set_disposition",
    "zx_fifo_create",
    "zx_fifo_read",
    "zx_fifo_write",
    "zx_iob_create",
    "zx_counter_create",
    "zx_counter_add",
    "zx_counter_read",
    "zx_counter_write",
    "zx_channel_call_etc",
    "zx_handle_close_many",
    "zx_handle_check_valid",
    "zx_timer_create",
    "zx_timer_set",
    "zx_timer_cancel",
    "zx_clock_create",
    "zx_clock_read",
    "zx_clock_update",
    "zx_clock_get_details",
    "zx_nanosleep",
    "zx_deadline_after",
    "zx_ticks_get",
    "zx_ticks_get_boot",
    "zx_ticks_per_second",
    "zx_debuglog_create",
    "zx_debuglog_write",
    "zx_debuglog_read",
    "zx_vmo_set_size",
    "zx_vmo_get_stream_size",
    "zx_vmo_set_stream_size",
    "zx_vmo_op_range",
    "zx_vmo_transfer_data",
    "zx_vmar_op_range",
    "zx_vmar_map_clock",
    "zx_vmar_map_iob",
    "zx_system_powerctl",
    "zx_system_get_num_cpus",
    "zx_system_get_physmem",
    "zx_system_get_features",
    "zx_system_get_dcache_line_size",
    "zx_system_get_version_string",
    "zx_system_watch_memory_stall",
    "zx_cache_flush",
    "zx_thread_legacy_yield",
    "zx_thread_read_state",
    "zx_debug_read",
    "zx_debug_write",
    "zx_futex_wait",
    "zx_futex_wake",
    "zx_futex_requeue",
    "zx_futex_wake_single_owner",
    "zx_futex_requeue_single_owner",
    "zx_futex_get_owner",
    "zx_thread_start_regs",
    "zx_interrupt_create",
    "zx_interrupt_bind",
    "zx_interrupt_wait",
    "zx_interrupt_ack",
    "zx_interrupt_trigger",
    "zx_interrupt_destroy",
    "zx_vmo_create_physical",
    "zx_vmo_set_cache_policy",
    "zx_vmo_create_contiguous",
    "zx_iommu_create",
    "zx_bti_create",
    "zx_bti_pin",
    "zx_bti_release_quarantine",
    "zx_pmt_unpin",
]

def _zxgen_curry_gen_impl(ctx):
    out_dir = ctx.label.name + "_out"
    out_types = ctx.actions.declare_file(out_dir + "/vx_types_gen.rs")
    out_sys = ctx.actions.declare_file(out_dir + "/vx_sys_gen.rs")
    out_vdso = ctx.actions.declare_file(out_dir + "/vx_vdso_gen.rs")
    out_lean = ctx.actions.declare_file(out_dir + "/zx.lean")
    out_lean_syscalls = ctx.actions.declare_file(out_dir + "/zx_syscalls.lean")
    out_manifest = ctx.actions.declare_file(out_dir + "/outputs.json")

    args = ctx.actions.args()
    args.add("-ir", ctx.file.zx_ir)
    args.add("-backend", "zxgen_curry")
    if ctx.attr.syscalls:
        args.add("-syscalls", ",".join(ctx.attr.syscalls))
    if ctx.attr.lean_namespace:
        args.add("-lean-namespace", ctx.attr.lean_namespace)
    if ctx.attr.lean_syscalls_namespace:
        args.add("-lean-syscalls-namespace", ctx.attr.lean_syscalls_namespace)
    if ctx.attr.allow_internal_syscalls:
        args.add("-allow-internal-syscalls")
    args.add("-output-dir", out_types.dirname)
    args.add("-output-manifest", out_manifest)
    args.add("-source-dir", ".")

    ctx.actions.run(
        mnemonic = "ZitherZxgenCurry",
        progress_message = "Running zither (zxgen_curry) for " + ctx.label.name,
        executable = ctx.executable._tool,
        arguments = [args],
        inputs = [ctx.file.zx_ir],
        outputs = [out_types, out_sys, out_vdso, out_lean, out_lean_syscalls, out_manifest],
    )

    return [
        DefaultInfo(files = depset([out_types, out_sys, out_vdso, out_lean, out_lean_syscalls])),
        OutputGroupInfo(
            types = depset([out_types]),
            sys = depset([out_sys]),
            vdso = depset([out_vdso]),
            lean = depset([out_lean]),
            lean_syscalls = depset([out_lean_syscalls]),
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
        "lean_namespace": attr.string(
            doc = "Optional Lean 4 namespace override for `zx.lean`.",
            default = "",
        ),
        "lean_syscalls_namespace": attr.string(
            doc = "Optional Lean 4 namespace override for `zx_syscalls.lean`.",
            default = "",
        ),
        "allow_internal_syscalls": attr.bool(
            doc = "Permit `@internal` kernel-trap syscalls in `syscalls` (intended for Lean TCB schemas only).",
            default = False,
        ),
        "_tool": attr.label(
            executable = True,
            cfg = "exec",
            default = Label("//zircon/tools/zither"),
        ),
    },
)

def _zx_curry_lean_impl(
        name,
        visibility,
        namespace,
        syscalls_namespace,
        syscalls,
        allow_internal_syscalls,
        zx_ir):
    if not syscalls:
        fail("zx_curry_lean: `syscalls` allowlist must be non-empty.")

    gen_name = name + "_gen"

    _zxgen_curry_gen(
        name = gen_name,
        zx_ir = zx_ir,
        syscalls = syscalls,
        lean_namespace = namespace,
        lean_syscalls_namespace = syscalls_namespace,
        allow_internal_syscalls = allow_internal_syscalls,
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

    native.filegroup(
        name = name + "_syscalls",
        srcs = [":" + gen_name],
        output_group = "lean_syscalls",
        target_compatible_with = HOST_OS_CONSTRAINTS,
        visibility = visibility,
    )

zx_curry_lean = macro(
    doc = """Generates `zx.lean` and `zx_syscalls.lean` via zither's `zxgen_curry` backend.

    Exposes `:<name>` (`zx.lean`) and `:<name>_syscalls` (`zx_syscalls.lean`).
    Used by `//sdk/vx/tcb/zircon/types:zx_golden_test` to keep the checked-in
    `//sdk/vx/tcb/zircon/types:Zx.lean` TCB file synchronized with `//zircon/vdso:zx`.
    """,
    implementation = _zx_curry_lean_impl,
    attrs = {
        "namespace": attr.string(
            doc = "Optional Lean 4 namespace override for `zx.lean`.",
            default = "",
            configurable = False,
        ),
        "syscalls_namespace": attr.string(
            doc = "Optional Lean 4 namespace override for `zx_syscalls.lean`.",
            default = "",
            configurable = False,
        ),
        "syscalls": attr.string_list(
            doc = "Ordered list of C syscall names to emit in dispatch-table order.",
            default = VX_SYSCALLS,
            configurable = False,
        ),
        "allow_internal_syscalls": attr.bool(
            doc = "Permit `@internal` kernel-trap syscalls in `syscalls` (for Lean TCB ABI descriptors).",
            default = False,
            configurable = False,
        ),
        "zx_ir": attr.label(
            doc = "`zx.fidl.json` IR target for library `zx`.",
            default = Label("//zircon/vdso:zx"),
            configurable = False,
        ),
    },
)

def _zx_curry_schema_src_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.out_rel)
    ctx.actions.symlink(output = out, target_file = ctx.file.src)
    return [DefaultInfo(files = depset([out]))]

_zx_curry_schema_src = rule(
    doc = "Stages generated `zx.lean` at `<name>/Schema.lean` so `lean_library` derives module `<pkg>.<name>.Schema`.",
    implementation = _zx_curry_schema_src_impl,
    attrs = {
        "src": attr.label(allow_single_file = [".lean"], mandatory = True),
        "out_rel": attr.string(mandatory = True),
    },
)

def _zx_curry_schema_impl(name, visibility, namespace, syscalls, zx_ir, testonly):
    if not syscalls:
        fail("zx_curry_schema: `syscalls` allowlist must be non-empty.")

    gen_name = name + "_gen"
    lean_fg = name + "_lean"
    src_name = name + "_src"

    _zxgen_curry_gen(
        name = gen_name,
        zx_ir = zx_ir,
        syscalls = syscalls,
        lean_namespace = namespace,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    native.filegroup(
        name = lean_fg,
        srcs = [":" + gen_name],
        output_group = "lean",
        target_compatible_with = HOST_OS_CONSTRAINTS,
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    _zx_curry_schema_src(
        name = src_name,
        src = ":" + lean_fg,
        out_rel = name + "/Schema.lean",
        target_compatible_with = HOST_OS_CONSTRAINTS,
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    lean_library(
        name = name,
        src = ":" + src_name,
        deps = [],
        target_compatible_with = HOST_OS_CONSTRAINTS,
        testonly = testonly,
        visibility = visibility,
    )

zx_curry_schema = macro(
    doc = """Generates and compiles `<pkg>.<name>.Schema` as a definitions-only Lean 4 `module`.

    Intended for trusted TCB packages such as `//sdk/vx/tcb/zircon/abi`; the
    resulting `lean_library` (`:<name>`) inherits its trust role from the
    enclosing package path.
    """,
    implementation = _zx_curry_schema_impl,
    attrs = {
        "namespace": attr.string(
            doc = "Lean 4 namespace emitted in `Schema.lean`.",
            mandatory = True,
            configurable = False,
        ),
        "syscalls": attr.string_list(
            doc = "Ordered list of C syscall names to emit in dispatch-table order.",
            default = VX_SYSCALLS,
            configurable = False,
        ),
        "zx_ir": attr.label(
            doc = "`zx.fidl.json` IR target for library `zx`.",
            default = Label("//zircon/vdso:zx"),
            configurable = False,
        ),
        "testonly": attr.bool(
            doc = "Marks generated targets as testonly.",
            default = False,
            configurable = False,
        ),
    },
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
