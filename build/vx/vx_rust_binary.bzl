# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel macro for defining VX `#![no_std]` Rust component binaries."""

load(
    "@fuchsia_rules_common//:transition_utils.bzl",
    "resolve_exclude_toolchain_tags",
)
load("@rules_rust//rust:defs.bzl", "rust_binary")
load(
    "//build/bazel/rules/rust:common.bzl",
    "with_fuchsia_rust_link_exec_properties",
    "with_fuchsia_rust_tags",
    "with_fuchsia_rustc_flags",
)
load("//build/bazel/rules/rust:rustc_binary.bzl", "rustc_binary")
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")
load(
    "//build/bazel/rules/rust:transition.bzl",
    "add_manual_tag",
    "wrap_rust_target_with_transition",
)

visibility([
    "//build/vx/...",
    "//examples/components/routing/vx/...",
    "//sdk/vx/...",
    "//src/vx/...",
])

# Link flags producing a standalone `PT_INTERP`-free static-PIE Fuchsia ELF
# executable without `libc`, `fdio_for_rust_stdlib`, or Scudo. Fuchsia's normal
# `elf` runner (`process_builder`) loads static PIE ELFs directly, maps the
# system vDSO, sends the primary `processargs` message on the bootstrap channel,
# and enters `_start(bootstrap, vdso_base)`.
_VX_STANDALONE_FUCHSIA_RUSTC_FLAGS = [
    "-Crelocation-model=pie",
    "-Clink-arg=-nostdlib",
    "-Clink-arg=-nostartfiles",
    "-Clink-arg=-Wl,--pie",
    "-Clink-arg=-Wl,--no-dynamic-linker",
    "-Clink-arg=-Wl,-z,now",
    "-Clink-arg=-Wl,-z,relro",
    "-Clink-arg=-Wl,-z,separate-loadable-segments",
    "-Clink-arg=-Wl,-z,stack-size=65536",
    "-Clink-arg=-Wl,-e,_start",
    "-Clink-arg=-Wl,--no-undefined",
]

def _vx_component_entry_src_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".rs")
    user_crate = ctx.attr.user_crate_name

    content = "\n".join([
        "#![no_std]",
        "#![no_main]",
        "",
        "// Force `vx_mem` (`memset`/`memcpy`/`memmove`/`memcmp`) to be linked even",
        "// though the entry shim does not call its symbols directly.",
        "extern crate vx_mem as _;",
        "",
        "// Small bootstrap-only AArch64 ShadowCallStack buffer in `.bss` (1 KiB,",
        "// 128 frames) used strictly for the bounded `_start` -> `bootstrap_for_entry`",
        "// call chain before `PA_VMAR_ROOT` is read. Before entering user code,",
        "// `_vx_enter_with_scs` switches `x18` to a 16 KiB guarded ShadowCallStack",
        "// flanked by kernel-enforced unmapped guard pages.",
        "#[unsafe(no_mangle)]",
        "#[used]",
        "static mut _VX_BOOTSTRAP_SHADOW_CALL_STACK: [u64; 128] = [0; 128];",
        "",
        "#[panic_handler]",
        "fn _vx_panic(_: &::core::panic::PanicInfo<'_>) -> ! {",
        "    ::visor_standalone::__vx_exit(1)",
        "}",
        "",
        "#[cfg(target_arch = \"aarch64\")]",
        "#[unsafe(naked)]",
        "unsafe extern \"C\" fn _vx_enter_with_scs(_scs_base: usize, _entry: extern \"C\" fn() -> !) -> ! {",
        "    ::core::arch::naked_asm!(",
        "        \"mov x18, x0\",",
        "        \"br  x1\",",
        "    )",
        "}",
        "",
        "extern \"C\" fn _vx_component_trampoline() -> ! {",
        "    ::" + user_crate + "::__vx_component_main()",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        "#[inline(never)]",
        "extern \"C\" fn _vx_start_rust(",
        "    bootstrap: ::vx_types::ZxHandle,",
        "    vdso_base: usize,",
        "    load_bias: usize,",
        "    dynamic_ptr: *const usize,",
        ") -> ! {",
        "    // SAFETY: `load_bias` (`&__ehdr_start`) and `dynamic_ptr` (`&_DYNAMIC`) are",
        "    // computed PC-relatively by `_start` before any `.data.rel.ro` pointer is read.",
        "    unsafe { ::visor_standalone::apply_self_relocs_or_trap(load_bias, dynamic_ptr) };",
        "    if vdso_base == 0",
        "        // SAFETY: `vdso_base` is the kernel-provided vDSO ELF mapping base.",
        "        || unsafe { ::vx_vdso_trampolines::vx_vdso_init(vdso_base, 0x10_0000) } == 0",
        "    {",
        "        #[cfg(target_arch = \"aarch64\")]",
        "        // SAFETY: Trapping immediately on invalid vDSO before any syscall.",
        "        unsafe { ::core::arch::asm!(\"brk #1\", options(noreturn)) }",
        "        #[cfg(not(target_arch = \"aarch64\"))]",
        "        loop {}",
        "    }",
        "    let mut seed_bytes = [0u8; 8];",
        "    ::vx_zx::cprng_draw(&mut seed_bytes);",
        "    let seed = u64::from_le_bytes(seed_bytes);",
        "    let mut cfg = ::visor_standalone::StandaloneConfig::DEFAULT;",
        "    if seed != 0 {",
        "        cfg.hash_seed = seed;",
        "    }",
        "    // SAFETY: `bootstrap` is the kernel-provided processargs bootstrap channel.",
        "    let boot = unsafe { ::vx_zx::Channel::from_raw(bootstrap) };",
        "    let mut scs_base: usize = 0;",
        "    // SAFETY: `load_bias` points to the mapped ELF64 header and self-relocation",
        "    // has already completed.",
        "    if let Err(err) = unsafe {",
        "        ::visor_standalone::StandaloneRuntime::bootstrap_for_entry(",
        "            boot,",
        "            load_bias,",
        "            cfg,",
        "            &mut scs_base,",
        "        )",
        "    } {",
        "        ::visor_standalone::__vx_exit(err as i32)",
        "    }",
        "    #[cfg(target_arch = \"aarch64\")]",
        "    // SAFETY: `scs_base` is the base of the freshly mapped guarded ShadowCallStack",
        "    // and `_vx_component_trampoline` never returns.",
        "    unsafe {",
        "        _vx_enter_with_scs(scs_base, _vx_component_trampoline)",
        "    }",
        "    #[cfg(not(target_arch = \"aarch64\"))]",
        "    {",
        "        let _ = scs_base;",
        "        ::" + user_crate + "::__vx_component_main()",
        "    }",
        "}",
        "",
        "/// Standalone `PT_INTERP`-free AArch64 ELF entry point.",
        "///",
        "/// Must be `#[unsafe(naked)]` so no ShadowCallStack prologue runs before",
        "/// `x18` is pointed at `_VX_BOOTSTRAP_SHADOW_CALL_STACK`, and computes",
        "/// `load_bias` (`&__ehdr_start`) and `&_DYNAMIC` purely PC-relatively (zero",
        "/// GOT loads prior to `apply_self_relocs_or_trap`).",
        "///",
        "/// # Safety",
        "///",
        "/// Entered once by Zircon `zx_process_start` with a valid initial stack",
        "/// (`-z stack-size=65536`), bootstrap channel handle in `x0`, and mapped",
        "/// vDSO base address in `x1`.",
        "#[cfg(target_arch = \"aarch64\")]",
        "#[unsafe(no_mangle)]",
        "#[unsafe(naked)]",
        "pub unsafe extern \"C\" fn _start(bootstrap: ::vx_types::ZxHandle, vdso_base: usize) -> ! {",
        "    ::core::arch::naked_asm!(",
        "        \"adrp x18, _VX_BOOTSTRAP_SHADOW_CALL_STACK\",",
        "        \"add  x18, x18, :lo12:_VX_BOOTSTRAP_SHADOW_CALL_STACK\",",
        "        \"adrp x2, __ehdr_start\",",
        "        \"add  x2, x2, :lo12:__ehdr_start\",",
        "        \"adrp x3, _DYNAMIC\",",
        "        \"add  x3, x3, :lo12:_DYNAMIC\",",
        "        \"b    _vx_start_rust\",",
        "    )",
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

# Macro-only `rustc_binary` wrapper attributes not accepted by `@rules_rust` `rust_binary`.
_RUSTC_BINARY_WRAPPER_ONLY_ATTRS = (
    "build_flags",
    "disable_build_flags",
    "disable_clippy",
    "disable_instrumentation",
    "exclude_toolchain_tags",
    "lint_config",
    "test_deps",
    "transitive_features",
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

    if component_entry:
        lib_name = name + "_lib"
        lib_crate_name = bin_crate_name + "_lib"
        entry_src_name = name + "_entry_src"

        bin_kwargs = dict(kwargs)
        disable_instrumentation = bin_kwargs.pop("disable_instrumentation", None)
        if disable_instrumentation == False:
            fail(
                "{}: `disable_instrumentation = False` is unsupported for `component_entry = True` `-nostdlib` standalone binaries (no sanitizer/coverage runtime).".format(name),
            )
        caller_exclude_tags = bin_kwargs.pop("exclude_toolchain_tags", None)
        transitive_features = bin_kwargs.pop("transitive_features", None) or []

        # Standalone `-nostdlib` binaries link without sanitizer or coverage
        # runtimes; transition the binary and all transitive deps (including
        # `:<name>_lib`) out of instrumented toolchain variants.
        resolved_exclude_tags = resolve_exclude_toolchain_tags(
            exclude_toolchain_tags = caller_exclude_tags,
            disable_instrumentation = True,
        )

        lib_kwargs = {}
        for attr_name in _USER_LIBRARY_ONLY_ATTRS:
            if attr_name in bin_kwargs:
                val = bin_kwargs.pop(attr_name)
                if val != None:
                    lib_kwargs[attr_name] = val

        testonly = bin_kwargs.get("testonly")
        if testonly != None:
            lib_kwargs["testonly"] = testonly

        existing_flags = lib_kwargs.get("rustc_flags")
        lib_kwargs["rustc_flags"] = (existing_flags if existing_flags != None else []) + ["--cfg=curry_fls_entry"]

        if bin_kwargs.get("build_flags") or bin_kwargs.get("disable_build_flags"):
            fail(
                "{}: `build_flags` / `disable_build_flags` are unsupported with `component_entry = True`.".format(name),
            )

        rustc_library(
            name = lib_name,
            srcs = srcs,
            crate_name = lib_crate_name,
            deps = deps,
            proc_macro_deps = proc_macro_deps,
            edition = edition,
            tags = add_manual_tag(tags),
            target_compatible_with = target_compatible_with,
            visibility = ["//visibility:private"],
            **lib_kwargs
        )

        _vx_component_entry_src(
            name = entry_src_name,
            user_crate_name = lib_crate_name,
            tags = add_manual_tag(tags),
            testonly = testonly,
            visibility = ["//visibility:private"],
        )

        entry_deps = [
            ":" + lib_name,
            "//sdk/vx/vx_mem",
            "//sdk/vx/vx_types",
            "//sdk/vx/vx_vdso:vx_vdso_trampolines",
            "//sdk/vx/vx_zx",
            "//src/vx/visor/standalone",
        ]

        # Link directly via `@rules_rust` `rust_binary` without Fuchsia's default
        # `fdio_for_rust_stdlib` / `scudo` / `libc` link deps so the output is a
        # true `PT_INTERP`-free static PIE ELF executable.
        raw_bin_kwargs = dict(bin_kwargs)
        for attr_name in _RUSTC_BINARY_WRAPPER_ONLY_ATTRS:
            raw_bin_kwargs.pop(attr_name, None)

        outer_binary_name = raw_bin_kwargs.pop("binary_name", None)
        inner_name = name + ".actual"
        lint_config = (
            "//build/config/rust/lints:clippy_warn_default" if testonly else "//build/config/rust/lints:clippy_warn_production"
        )
        rust_binary(
            name = inner_name,
            srcs = [":" + entry_src_name],
            crate_name = bin_crate_name,
            deps = entry_deps,
            edition = edition,
            exec_properties = with_fuchsia_rust_link_exec_properties(raw_bin_kwargs.pop("exec_properties", None)),
            lint_config = lint_config,
            rustc_flags = with_fuchsia_rustc_flags(
                select({
                    "@platforms//os:fuchsia": _VX_STANDALONE_FUCHSIA_RUSTC_FLAGS,
                    "//conditions:default": [],
                }),
            ),
            tags = add_manual_tag(with_fuchsia_rust_tags(tags, False)),
            target_compatible_with = target_compatible_with,
            visibility = ["//visibility:private"],
            **raw_bin_kwargs
        )

        transition_kwargs = {
            "args": raw_bin_kwargs.get("args"),
            "target_compatible_with": target_compatible_with,
            "testonly": testonly,
        }
        wrap_rust_target_with_transition(
            kind = "binary",
            name = name,
            actual = ":" + inner_name,
            output_name = outer_binary_name,
            feature_names = transitive_features,
            exclude_toolchain_tags = resolved_exclude_tags,
            kwargs = transition_kwargs,
            tags = tags,
            visibility = visibility,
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
    crate-level `#![forbid(unsafe_code)]`)
    and links an uninstrumented `PT_INTERP`-free static-PIE Fuchsia ELF
    executable with a generated `_start` and `#[panic_handler]` entry shim.
    `_start` applies static-PIE self-relocations, initializes the vDSO
    trampolines, seeds `StandaloneConfig.hash_seed` from `zx_cprng_draw`,
    re-protects `PT_GNU_RELRO` as read-only, allocates a guarded 16 KiB
    ShadowCallStack, bootstraps `//src/vx/visor/standalone:StandaloneRuntime`,
    switches `x18` onto the guarded ShadowCallStack, and calls
    `<crate>::__vx_component_main()`.
    """,
    implementation = _vx_rust_binary_impl,
    inherit_attrs = rustc_binary,
    attrs = {
        "component_entry": attr.bool(
            default = False,
            configurable = False,
            doc = "Generate a `_start` + `#[panic_handler]` shim bootstrapping `visor_standalone::StandaloneRuntime` and calling `__vx_component_main`.",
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
            default = [
                "@platforms//cpu:arm64",
                "@platforms//os:fuchsia",
            ],
            doc = "Platform constraints for the VX binary (defaults to Fuchsia AArch64 while x64/riscv64 support is pending).",
        ),
    },
)
