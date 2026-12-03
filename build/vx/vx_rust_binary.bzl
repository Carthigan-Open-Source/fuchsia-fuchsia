# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel macro for defining VX `#![no_std]` Rust component binaries."""

load("//build/bazel/rules/rust:rustc_binary.bzl", "rustc_binary")
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")

visibility([
    "//build/vx/...",
    "//examples/components/routing/vx/...",
    "//sdk/vx/...",
])

def _vx_component_entry_src_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".rs")
    user_crate = ctx.attr.user_crate_name
    content = "\n".join([
        "#![no_std]",
        "#![no_main]",
        "",
        "// Force `vx_mem` (`memset`/`memcpy`/`memmove`/`memcmp`) to be linked even",
        "// though the entry shim does not call its symbols directly.",
        "extern crate vx_mem;",
        "",
        "#[panic_handler]",
        "fn _vx_panic(_: &::core::panic::PanicInfo) -> ! {",
        "    // SAFETY: Terminating the current process on panic is always valid.",
        "    unsafe { ::vx_sys::zx_process_exit(1) }",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        "#[inline(never)]",
        "pub extern \"C\" fn _start(bootstrap: ::vx_types::ZxHandle, vdso_base: usize) -> ! {",
        "    if vdso_base == 0",
        "        // SAFETY: `vdso_base` is the kernel-provided vDSO ELF mapping base.",
        "        || unsafe { ::vx_vdso_trampolines::vx_vdso_init(vdso_base, 0x10_0000) } == 0",
        "    {",
        "        loop {}",
        "    }",
        "    ::" + user_crate + "::__vx_component_main(bootstrap)",
        "}",
        "",
    ])
    ctx.actions.write(output = out, content = content)
    return [DefaultInfo(files = depset([out]))]

_vx_component_entry_src = rule(
    doc = "Generates the `_start` and `#[panic_handler]` entry shim source for a VX component binary.",
    implementation = _vx_component_entry_src_impl,
    attrs = {
        "user_crate_name": attr.string(
            doc = "Rust crate name of the user library exposing `__vx_component_main`.",
            mandatory = True,
        ),
    },
)

# Compilation and unit-test attributes that belong on the user's `rustc_library`
# (not the generated `_start` shim) when `component_entry = True`.
_USER_LIBRARY_ONLY_ATTRS = (
    "aliases",
    "compile_data",
    "crate_features",
    "crate_root",
    "disable_clippy",
    "lint_config",
    "rustc_env",
    "rustc_env_files",
    "rustc_flags",
    "test_deps",
    "with_host_unit_tests",
    "with_unit_tests",
)

def _vx_rust_binary_impl(
        name,
        visibility,
        srcs,
        crate_name,
        deps,
        proc_macro_deps,
        component_entry,
        edition,
        tags,
        target_compatible_with,
        **kwargs):
    bin_crate_name = crate_name if crate_name else name.replace("-", "_")

    # TODO(https://fxbug.dev/407441714): Replace the `rustc_binary` wrapper with
    # a standalone `#![no_std]` / no-`PT_INTERP` link mode once bare-metal
    # `aarch64-unknown-none` toolchain support lands (currently `rustc_binary`
    # still injects `fdio_for_rust_stdlib` and `maybe_scudo_default_options`).
    if component_entry:
        lib_name = name + "_lib"
        lib_crate_name = bin_crate_name + "_lib"
        entry_src_name = name + "_entry_src"

        bin_kwargs = dict(kwargs)
        lib_kwargs = {}
        for attr_name in _USER_LIBRARY_ONLY_ATTRS:
            if attr_name in bin_kwargs:
                val = bin_kwargs.pop(attr_name)
                if val != None:
                    lib_kwargs[attr_name] = val

        testonly = bin_kwargs.get("testonly")
        if testonly != None:
            lib_kwargs["testonly"] = testonly

        # Forward `build_flags` and `disable_build_flags` to both the user
        # library and the generated `_start` shim binary so compilation/codegen
        # flags and disable-and-replace pairs apply consistently across both
        # crates while executable/link-time opt-outs still take effect on the
        # final `rustc_binary` link. User lint settings (`lint_config`,
        # `disable_clippy`, `rustc_flags`) stay library-only via
        # `_USER_LIBRARY_ONLY_ATTRS`.
        for attr_name in ("build_flags", "disable_build_flags"):
            attr_val = bin_kwargs.get(attr_name)
            if attr_val:
                lib_kwargs[attr_name] = attr_val

        rustc_library(
            name = lib_name,
            srcs = srcs,
            crate_name = lib_crate_name,
            deps = deps,
            proc_macro_deps = proc_macro_deps,
            edition = edition,
            tags = tags,
            target_compatible_with = target_compatible_with,
            visibility = ["//visibility:private"],
            **lib_kwargs
        )

        _vx_component_entry_src(
            name = entry_src_name,
            user_crate_name = lib_crate_name,
            tags = tags,
            testonly = testonly,
            visibility = ["//visibility:private"],
        )

        rustc_binary(
            name = name,
            srcs = [":" + entry_src_name],
            crate_name = bin_crate_name,
            deps = [
                ":" + lib_name,
                "//sdk/vx/vx_mem",
                "//sdk/vx/vx_sys",
                "//sdk/vx/vx_types",
                "//sdk/vx/vx_vdso:vx_vdso_trampolines",
            ],
            edition = edition,
            tags = tags,
            target_compatible_with = target_compatible_with,
            visibility = visibility,
            **bin_kwargs
        )
    else:
        rustc_binary(
            name = name,
            srcs = srcs,
            crate_name = bin_crate_name,
            deps = deps,
            proc_macro_deps = proc_macro_deps,
            edition = edition,
            tags = tags,
            target_compatible_with = target_compatible_with,
            visibility = visibility,
            **kwargs
        )

vx_rust_binary = macro(
    doc = """Defines a VX `#![no_std]` Rust binary.

    When `component_entry = True`, compiles `srcs` as a library crate (allowing
    crate-level `#![forbid(unsafe_code)]`) and links a generated `_start` and
    `#[panic_handler]` entry shim that invokes `<crate>::__vx_component_main`.
    """,
    implementation = _vx_rust_binary_impl,
    inherit_attrs = rustc_binary,
    attrs = {
        "component_entry": attr.bool(
            default = False,
            configurable = False,
            doc = "Generate a `_start` + `#[panic_handler]` shim calling `__vx_component_main`.",
        ),
        "crate_name": attr.string(
            default = "",
            configurable = False,
            doc = "Optional Rust crate name for the binary (defaults to `name` with `-` replaced by `_`).",
        ),
        "edition": attr.string(
            default = "2024",
            configurable = False,
            doc = "Rust edition used to compile the binary (defaults to `2024`).",
        ),
        "tags": attr.string_list(
            default = [],
            configurable = False,
            doc = "Bazel tags applied to the binary and any generated helper targets.",
        ),
        "target_compatible_with": attr.label_list(
            default = ["@platforms//cpu:arm64"],
            doc = "Platform constraints for the VX binary (defaults to AArch64 while x64/riscv64 support is pending).",
        ),
    },
)
