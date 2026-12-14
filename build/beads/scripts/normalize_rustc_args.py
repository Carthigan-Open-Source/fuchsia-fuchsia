# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Library to normalize rustc command arguments."""

import os
import pathlib
import shlex
import types
from collections.abc import Sequence, Set

from build.beads.scripts import flags_differences, path_normalizer

# List of args to ignore when comparing GN and Bazel commands.
_ARGS_TO_IGNORE = (
    # Dependency directories and externs are provided by response files in GN,
    # so omit them.
    # This should be OK since missing these args would cause compilation to fail.
    "--extern",
    "-Ldependency",
    "-Zshell-argfiles",
    "@shell:",
    # Ignore --emit flags for now. In GN they are used to emit dep-info and
    # rmeta files, which Bazel doesn't need for now.
    "--emit=",
    "-Zdep-info-omit-d-target",
    # GN isolates per-target rustc link temporaries in a build-dir subdirectory.
    "-Ztemps-dir=",
    # This is the default value, which Bazel sets explicitly, and GN omits.
    "--error-format=human",
    # GN and Bazel writes outputs to different locations, so ignore output flags.
    "--out-dir=",
    "-o=",
    # Bazel sets sysroot to the Rust toolchain in bazel-out, while GN omits this.
    "--sysroot=",
    # Ignore GN rustc_remote_wrapper / RBE wrapper pseudo-flags, which are stripped
    # by the wrapper script before invoking rustc and have no Bazel equivalent.
    "--remote-only",
    "--remote-flag=",
    "--remote-inputs=",
    "--remote-worker-pool=",
    "--remote-disable",
    # Incremental compilation cache directories only exist when GN rust_incremental
    # is enabled; Bazel builds do not pass -Cincremental=.
    "-Cincremental=",
    # API flags for rustc are handled differently in GN and Bazel.
    # GN relies on a generated rust_api_level_cfg_flags.txt, while Bazel sets them directly.
    "--cfg=fuchsia_api_level_at_least=",
    "--cfg=fuchsia_api_level_less_than=",
    "@rust_api_level_cfg_flags.txt",
    # Toolchain hash and symbol mangling metadata differ per toolchain and invocation.
    "--cfg=__rust_toolchain=",
    "-Cmetadata=",
    # GN uses lld on Fuchsia and clang++ on host, while Bazel uses clang from cc_toolchain
    # to preserve CcInfo interoperability.
    "-Clinker=",
    "-Cextra-filename=",
    # Nightly flags passed by GN rustc_staticlib when dynamic_libstd = true.
    # In Bazel, rust_static_library always bundles .rlib dependencies into the .a
    # archive, so these flags are unnecessary.
    "-Zstaticlib-allow-rdylib-deps",
    "-Zstaticlib-prefer-dynamic",
)

# Unmodified native library-link kinds emitted by Bazel CcInfo propagation or
# GN `rustc_link_attribute` (`{{rustdeps}}` places native deps in response
# files in GN, while `@rules_rust` emits `-ldylib=` / `-lstatic=` on the CLI).
# Modifier-bearing specs (`+whole-archive`, `-bundle`, `+as-needed`, etc.) and
# `-llink-arg=` are intentionally excluded so target-level link semantics stay
# visible.
_IGNORED_NATIVE_LIB_KINDS = frozenset({"dylib", "static", "framework"})

# Argument prefixes that need to be converted for consistency between GN and Bazel.
_ARGS_PREFIX_CONVERSION_MAP = types.MappingProxyType(
    {
        "--codegen": "-C",
        "--allow": "-A",
        "--deny": "-D",
        "--forbid": "-F",
        "--warn": "-W",
    }
)

_ARGS_PREFIXES_TO_CONVERT = tuple(_ARGS_PREFIX_CONVERSION_MAP.keys())

_SANDBOX_REMAP_PATH_PREFIX_VALUES = frozenset(
    (
        "${pwd}=.",
        "${exec_root}=.",
        "${output_base}=.",
        ".=.",
    )
)

# LINT.IfChange(relative_paths)
# Canonical Rust path-remapping values injected only on in-tree Bazel rustc
# actions via `//build/config:relative_paths` so checked-in crates match GN's
# build-dir-relative "../../<path>" DWARF, coverage, and panic-location
# conventions without rewriting DW_AT_comp_dir or sandbox paths. Stripping
# this exact canonical set under BazelPathNormalizer avoids false-positive
# flag diffs during Bazel-vs-GN command comparison while still surfacing
# non-canonical overrides.
_CANONICAL_BAZEL_RUSTC_REMAP_VALUES = frozenset(
    (
        "=../..",
        "../=../",
        "bazel-out/=bazel-out/",
        "external/=external/",
        "fuchsia_build_generated/=fuchsia_build_generated/",
    )
)
# LINT.ThenChange(//build/config/BUILD.bazel:relative_paths)

_BOOL_CODEGEN_OPTS = frozenset(
    {
        "embed-bitcode",
        "embed-metadata",
        "force-frame-pointers",
        "force-unwind-tables",
        "debug-assertions",
        "overflow-checks",
        "prefer-dynamic",
        "linker-plugin-lto",
        "link-dead-code",
        "jump-tables",
        "no-prepopulate-passes",
        "no-vectorize-loops",
        "no-vectorize-slp",
        "instrument-coverage",
        "default-linker-libraries",
        "no-redzone",
        "rpath",
        "save-temps",
        "soft-float",
        "incremental-ignore-spans",
    }
)

_MULTI_VALUE_CODEGEN_KEYS = frozenset(
    {
        "link-arg",
        "link-args",
        "linker-features",
        "llvm-args",
        "passes",
        "remark",
        "target-feature",
        "unsafe-allow-abi-mismatch",
        "link-self-contained",
    }
)

_NON_REPEATABLE_LONG_OPTS = flags_differences.NON_REPEATABLE_RUST_LONG_OPTS

_LINT_PREFIXES = ("-A", "-W", "-D", "-F", "--force-warn=")

# Lint group names act as barriers when deduplicating individual lint overrides
# because e.g. `-Dunused -Aunused_imports` is not equivalent to `-Aunused_imports -Dunused`.
_LINT_GROUP_BARRIERS = flags_differences.RUST_LINT_GROUP_BARRIERS

# Single-dash ld.lld flag aliases canonicalized to double-dash equivalents.
_LLD_SINGLE_DASH_ALIASES = types.MappingProxyType(
    {
        "-as-needed": "--as-needed",
        "-no-as-needed": "--no-as-needed",
        "-gc-sections": "--gc-sections",
        "-no-gc-sections": "--no-gc-sections",
        "-fatal-warnings": "--fatal-warnings",
        "-no-fatal-warnings": "--no-fatal-warnings",
        "-export-dynamic": "--export-dynamic",
        "-rdynamic": "--export-dynamic",
        "--shared": "-shared",
        "-Bshareable": "-shared",
        "--Bshareable": "-shared",
        "--no-pie": "-no-pie",
        "--pie": "-pie",
        "--pic-executable": "-pie",
    }
)

_Z_EXCLUSIVE_TOGGLE_GROUPS = types.MappingProxyType(
    {
        "-zrelro": "z:relro",
        "-znorelro": "z:relro",
        "-znow": "z:now",
        "-zlazy": "z:now",
        "-zdefs": "z:defs",
        "-zundefs": "z:defs",
        "-zexecstack": "z:execstack",
        "-znoexecstack": "z:execstack",
    }
)

# Linker flags filtered when comparing rustc link commands across GN and Bazel.
_EXACT_LINKER_FLAGS_TO_DROP = frozenset(
    {
        # Driver diagnostic and unused-argument guards injected by Clang's
        # linker driver or Bazel's cc_toolchain (GN links Rust via lld directly
        # on Fuchsia and omits driver guards).
        "--color-diagnostics",
        "--no-color-diagnostics",
        "--start-no-unused-arguments",
        "--end-no-unused-arguments",
        "-no-canonical-prefixes",
        # C++ standard library / archive-grouping mode flags from cc_toolchain
        # or GN's libc++ wrapper configs (`//build/config/fuchsia:{dynamic,static}_cpp_standard_library`).
        # In Bazel, cc_toolchain handles stdlib and archive wrapping internally;
        # dropping `--push-state`/`--pop-state` from the unordered link-arg set
        # avoids empty brackets left after `-Bdynamic`/`-Bstatic`/`-lc++` are
        # filtered out, while `_extract_ordered_as_needed_flags` separately
        # preserves non-empty brackets wrapping active `--[no-]as-needed` toggles.
        "-static-libstdc++",
        "-static-libgcc",
        "--whole-archive",
        "--no-whole-archive",
        "-force_load",
        "--push-state",
        "--pop-state",
    }
)

# Crate types that link a shared object and legitimately receive `-shared`
# from Bazel's clang++ driver (whereas GN's rustc passes `-shared` internally).
_SHARED_OBJECT_CRATE_TYPES = frozenset({"cdylib", "dylib", "proc-macro"})

# Post-`-Wl,` linker flag prefixes filtered when comparing GN and Bazel link commands.
# Note: C++ driver `-f`/`-g`/`-W`/`-m` flags are filtered *before* splitting `-Wl,`
# so single-dash lld flags forwarded inside `-Wl,` (like `-Wl,-gc-sections`,
# `-Wl,-fatal-warnings`, `-Wl,-mllvm,...`) are never dropped.
_PREFIX_LINKER_FLAGS_TO_DROP = (
    # Driver binary-search, library-search, and library-link flags: Bazel emits
    # explicit `-Clink-arg=-l<lib>` and C++ toolchain `-L`/`-B`/sysroot/runtime
    # flags, whereas GN supplies native deps inside response files (`{{rustdeps}}`)
    # or invokes `lld` without Clang driver runtime args (`-Bsymbolic*` and
    # `-Bno-symbolic` are explicitly preserved as semantic linker flags).
    "-B",
    "-L",
    "-l",
    "--sysroot=",
    "--target=",
    "--driver-mode=",
    "-stdlib=",
    "-unwindlib=",
    "-rtlib=",
    # Build-output and cache path plumbing injected by Bazel's cc_toolchain or
    # GN's linker templates (`rustc_artifact.gni`) with build-system-specific
    # paths or host-linker syntax (`-oso_prefix`, `-install_name`, `--Map`,
    # `--dependency-file`, `--thinlto-*`, `-rpath`, `-rpath-link`, `-soname`,
    # `/WHOLEARCHIVE:`).
    "--Map=",
    "-Map=",
    "--dependency-file=",
    "-dependency-file=",
    "--thinlto-cache-dir=",
    "--thinlto-jobs=",
    "-rpath=",
    "--rpath=",
    "-rpath-link=",
    "--rpath-link=",
    "-soname=",
    "--soname=",
    "-install_name",
    "-oso_prefix",
    "-force_load=",
    "/WHOLEARCHIVE:",
)

# Environment variables ignored when comparing rustc invocations:
_IGNORED_RUSTC_ENV_VARS = frozenset(
    {
        # Execution-shell / host-runner variables varying per environment without
        # affecting compiled output.
        "PATH",
        "PWD",
        "TMPDIR",
        # Bazel / @rules_rust / host-SDK build-plumbing variables absent in GN
        # (or carrying build-system-specific paths).
        "ZERO_AR_DATE",
        "OUT_DIR",
        "SYSROOT",
        "REPOSITORY_NAME",
        "RULES_RUST_THIRD_PARTY_DIR",
        "CLIPPY_CONF_DIR",
        "DEVELOPER_DIR",
        "PATHEXT",
        "SDKROOT",
        "LIB",
        "SYSTEMROOT",
        # Coverage tool / post-processing environment variables injected by Bazel's
        # coverage collection wrapper rather than rustc codegen flags.
        "RUST_LLVM_COV",
        "RUST_LLVM_PROFDATA",
        "GENERATE_LLVM_LCOV",
        "CC_CODE_COVERAGE_SCRIPT",
    }
)

# Cargo metadata (`CARGO_*`, from Cargo-compat wrappers) and nightly opt-in
# (`RUSTC_BOOTSTRAP*`, handled differently between GN and @rules_rust wrappers)
# do not affect parity comparison of build flags.
_IGNORED_RUSTC_ENV_PREFIXES = ("CARGO_", "RUSTC_BOOTSTRAP")

# Narrow allowlist of benign Clang C++ driver flags injected by Bazel's
# cc_toolchain into clang++ link invocations (whereas GN links Fuchsia Rust
# directly with ld.lld and omits C++ driver options). Sanitizer, coverage, and
# PGO driver flags (`-fsanitize=*`, `-fno-sanitize*`, `-fsanitize-coverage=*`,
# `-fprofile-*`, `-fcoverage-mapping`) and unknown `-f*` flags are excluded
# here so variant/runtime/PGO divergences surface (or are gated on active modes
# in `_normalize_rustc_link_args`). Note that `-flto*` and `-ffat-lto-objects`
# must stay allowed because Fuchsia's default `balanced` mode uses
# `size_thinlto_clang`, injecting `thinlto-clang` ldflags into Bazel Rust links
# (to link ThinLTO C++ dependencies) even when Rust compiles without `-Clto`.
_BENIGN_CLANG_DRIVER_LINK_EXACT_FLAGS = frozenset(
    {
        "-fcolor-diagnostics",
        "-fno-color-diagnostics",
        "-fexperimental-call-graph-section",
        "-fstack-size-section",
        "-fstack-clash-protection",
        "-fomit-frame-pointer",
        "-fno-omit-frame-pointer",
        "-momit-leaf-frame-pointer",
        "-mno-omit-leaf-frame-pointer",
        "-mbranches-within-32B-boundaries",
        "-moutline-atomics",
        "-mno-outline-atomics",
        "-mfix-cortex-a53-835769",
        "-fdata-sections",
        "-ffunction-sections",
        "-fvisibility-inlines-hidden",
        "-fno-exceptions",
        "-fexceptions",
        "-fno-rtti",
        "-frtti",
        "-fPIE",
        "-fPIC",
        "-fno-pie",
        "-fno-pic",
        "-faddrsig",
        "-fno-addrsig",
        "-fwhole-program-vtables",
        "-fno-whole-program-vtables",
        "-fsplit-lto-unit",
        "-fno-split-lto-unit",
        "-flto",
        "-fno-lto",
        "-ffat-lto-objects",
        "-fno-fat-lto-objects",
        "-ftime-trace",
        "-moutline",
        "-mno-outline",
        "-g",
        "-g0",
        "-g1",
        "-g2",
        "-g3",
        "-grecord-gcc-switches",
        "-gpubnames",
        "-Wall",
        "-Wextra",
        "-Werror",
        "-Os",
        "-Oz",
        "-Og",
    }
)

# Bare `-O{0,1,2,3}` flags from Bazel's `cc_toolchain` are C++ driver flags when
# linking through Clang/GCC (real linker flags arrive via `-Wl,-O*`), whereas
# direct `ld.lld` invocations receive bare `-O{0,1,2,3}` directly via `-Clink-arg=`.
_CLANG_DRIVER_OPT_LEVEL_FLAGS = frozenset({"-O0", "-O1", "-O2", "-O3"})

_DIRECT_LINKER_BASENAMES = frozenset(
    {
        "ld",
        "ld.bfd",
        "ld.gold",
        "ld.lld",
        "ld64.lld",
        "lld",
        "lld-link",
        "rust-lld",
        "wasm-ld",
    }
)

_BENIGN_CLANG_DRIVER_LINK_PREFIXES = (
    "-fcrash-diagnostics=",
    "-fcrash-diagnostics-dir=",
    "-fembed-bitcode=",
    "-ffuchsia-api-level=",
    "-fgnuc-version=",
    "-ffp-contract=",
    "-ffile-compilation-dir=",
    "-fdebug-compilation-dir=",
    "-fmacro-prefix-map=",
    "-fdebug-prefix-map=",
    "-fcoverage-prefix-map=",
    "-fvisibility=",
    "-fuse-ld=",
    "-ftemplate-backtrace-limit=",
    "-flto=",
    "-fprofile-list=",
    "-gdwarf-",
    "-Wno-",
    "-mabi=",
    "-mcpu=",
    "-march=",
    "-mtune=",
    "-mharden-sls=",
    "-msmall-data-limit=",
    "-mbranch-protection=",
    "--target=",
)

# Maps Bazel clang++ linker-driver runtime flags and GN explicit
# `libclang_rt.*` archive/DSO paths to canonical `<CLANG_RT:*>` tokens so
# sanitizer/profile runtime linkage is verified across GN and Bazel instead of
# silently stripped.
_CLANG_RT_FLAG_MAP = types.MappingProxyType(
    {
        "-fsanitize=address": "<CLANG_RT:asan>",
        "-fsanitize=hwaddress": "<CLANG_RT:hwasan>",
        "-fsanitize=undefined": "<CLANG_RT:ubsan>",
        "-fsanitize=thread": "<CLANG_RT:tsan>",
        "-fprofile-generate": "<CLANG_RT:profile>",
    }
)

_CLANG_RT_BASENAME_PREFIX_MAP = (
    ("libclang_rt.asan", "<CLANG_RT:asan>"),
    ("libclang_rt.hwasan", "<CLANG_RT:hwasan>"),
    ("libclang_rt.ubsan_standalone", "<CLANG_RT:ubsan>"),
    ("libclang_rt.tsan", "<CLANG_RT:tsan>"),
    ("libclang_rt.profile", "<CLANG_RT:profile>"),
)


def _normalize_path(
    path: str, normalizer: path_normalizer.PathNormalizer
) -> str:
    try:
        return normalizer.normalize_path(path)
    except ValueError:
        return path


def _strip_local_only(arg: str) -> str:
    stripped = arg
    while stripped.startswith("--local-only="):
        stripped = stripped[len("--local-only=") :]
    if stripped == "--local-only":
        return ""
    return stripped


def _lint_prefix_and_name(flag: str) -> tuple[str, str]:
    if flag.startswith("--force-warn="):
        return "--force-warn=", flag[len("--force-warn=") :]
    return flag[:2], flag[2:]


def _normalize_codegen_flag(arg: str) -> str:
    """Normalize codegen/lint flag aliases, `--local-only=` wrappers, and booleans."""
    unwrapped = _strip_local_only(arg)
    if not unwrapped:
        return ""

    if unwrapped == "-O":
        return "-Copt-level=2"
    if unwrapped == "-g":
        return "-Cdebuginfo=2"

    if unwrapped.startswith(_ARGS_PREFIXES_TO_CONVERT):
        opt, sep, val = unwrapped.partition("=")
        if sep and opt in _ARGS_PREFIX_CONVERSION_MAP:
            opt_new = _ARGS_PREFIX_CONVERSION_MAP[opt]
            converted = f"{opt_new}{val}"
        else:
            converted = unwrapped
    else:
        converted = unwrapped

    # Canonicalize rustc lint names (`-` -> `_`) while preserving lint level prefix.
    if converted.startswith(_LINT_PREFIXES) and len(converted) > 2:
        prefix, name = _lint_prefix_and_name(converted)
        if name:
            return f"{prefix}{name.replace('-', '_')}"

    # Normalize boolean -C flag synonyms (`yes/y/on/true` -> bare `-C<key>`,
    # `no/n/off/false` -> `-C<key>=no`) and debuginfo level aliases so opposite
    # values collide cleanly during last-wins resolution.
    if converted.startswith("-C"):
        key, sep, val = converted[2:].partition("=")
        if sep and key == "debuginfo":
            debuginfo_aliases = {
                "none": "0",
                "limited": "1",
                "full": "2",
            }
            if val in debuginfo_aliases:
                return f"-Cdebuginfo={debuginfo_aliases[val]}"
        if sep and key in _BOOL_CODEGEN_OPTS:
            if val in ("yes", "y", "on", "true"):
                return f"-C{key}"
            if val in ("no", "n", "off", "false"):
                return f"-C{key}=no"
    return converted


def _normalize_lib_search_arg(
    arg: str, normalizer: path_normalizer.PathNormalizer
) -> str:
    """Keep source-tree `-L` search dirs and drop build/external plumbing."""
    if arg.startswith("-L="):
        spec = arg[len("-L=") :]
    elif arg.startswith("-L"):
        spec = arg[len("-L") :]
    else:
        return ""

    kind = "native"
    path = spec
    for prefix in ("dependency", "native", "all", "crate", "framework"):
        if spec == prefix:
            return ""
        if spec.startswith(f"{prefix}="):
            kind = prefix
            path = spec[len(prefix) + 1 :]
            break

    if not path or kind == "dependency":
        return ""

    norm_dir = _normalize_path(path, normalizer)
    if norm_dir == "{SOURCE_ROOT}" or norm_dir.startswith("{SOURCE_ROOT}/"):
        out_kind = kind if kind in ("crate", "framework") else "native"
        return f"-L{out_kind}={norm_dir}"
    return ""


def _extract_l_link_arg(arg: str) -> str | None:
    """Extract the raw linker flag from `-llink-arg[:+verbatim]=<flag>`."""
    if not arg.startswith("-l") or "=" not in arg:
        return None
    kind_spec, _, value = arg[2:].partition("=")
    if not value:
        return None
    if kind_spec in ("link-arg", "link-arg:+verbatim"):
        return value
    return None


def _is_ignorable_native_lib_arg(arg: str) -> bool:
    """Return True for unmodified `-l[dylib|static|framework]=<name>` flags.

    Preserves `-llink-arg=...` and any `-l<kind>:<modifiers>=...` flags (such
    as `+whole-archive`, `-bundle`, or `+as-needed`), which carry explicit
    target-level linker semantics not emitted by standard CcInfo propagation.
    """
    if not arg.startswith("-l"):
        return False
    spec = arg[2:]
    if not spec:
        return True
    if "=" in spec:
        kind_spec, _, name_spec = spec.partition("=")
        if kind_spec not in _IGNORED_NATIVE_LIB_KINDS:
            return False
    else:
        name_spec = spec
    if not name_spec or "=" in name_spec:
        return False
    name, sep, rename = name_spec.partition(":")
    if (
        not name
        or name.startswith("-")
        or any(ch.isspace() for ch in name_spec)
        or (sep and (not rename or ":" in rename or rename.startswith("-")))
    ):
        return False
    return True


def _is_bare_clang_driver_flag(flag: str, *, is_direct_linker: bool) -> bool:
    """Return True if a non-`-Wl,` linker flag is a known benign Clang C++ driver leak."""
    if flag in _CLANG_DRIVER_OPT_LEVEL_FLAGS:
        return not is_direct_linker
    if flag in _BENIGN_CLANG_DRIVER_LINK_EXACT_FLAGS:
        return True
    return flag.startswith(_BENIGN_CLANG_DRIVER_LINK_PREFIXES)


def _canonicalize_clang_rt_path(path_tok: str) -> str | None:
    """Map GN positional `libclang_rt.<variant>.{so,a}` paths to `<CLANG_RT:*>`."""
    basename = os.path.basename(path_tok)
    if not basename.startswith("libclang_rt."):
        return None
    for prefix, canonical in _CLANG_RT_BASENAME_PREFIX_MAP:
        if basename.startswith(prefix) and (
            len(basename) == len(prefix)
            or basename[len(prefix)] in (".", "_", "-")
        ):
            return canonical
    return None


def _linker_exclusive_group_key(tok: str) -> str | None:
    """Return the mutually exclusive group key for last-wins linker flags."""
    if tok.startswith(("-dynamic-linker=", "--dynamic-linker=")):
        return "dynamic-linker"
    if tok.startswith("--entry="):
        return "entry"
    if tok.startswith("--image-base="):
        return "image-base"
    if tok.startswith("--retain-symbols-file="):
        return "retain-symbols-file"
    if tok in ("-pie", "-no-pie"):
        return "pie"
    if tok.startswith("--compress-debug-sections="):
        return "compress-debug-sections"
    if tok in (
        "-Bsymbolic",
        "-Bsymbolic-functions",
        "-Bsymbolic-non-weak",
        "-Bsymbolic-non-weak-functions",
        "-Bno-symbolic",
    ):
        return "bsymbolic"
    if tok in ("-O0", "-O1", "-O2", "-O3"):
        return "lld-opt-level"
    if tok in ("--gc-sections", "--no-gc-sections"):
        return "gc-sections"
    if tok.startswith("--icf="):
        return "icf"
    if tok in ("--fatal-warnings", "--no-fatal-warnings"):
        return "fatal-warnings"
    if tok in ("--build-id", "--no-build-id") or tok.startswith("--build-id="):
        return "build-id"
    if tok in ("--export-dynamic", "--no-export-dynamic"):
        return "export-dynamic"
    if tok in ("--eh-frame-hdr", "--no-eh-frame-hdr"):
        return "eh-frame-hdr"
    if tok in ("--rosegment", "--no-rosegment"):
        return "rosegment"
    if tok in _Z_EXCLUSIVE_TOGGLE_GROUPS:
        return _Z_EXCLUSIVE_TOGGLE_GROUPS[tok]
    for z_prefix in (
        "-zstack-size=",
        "-zmax-page-size=",
        "-zcommon-page-size=",
    ):
        if tok.startswith(z_prefix):
            return z_prefix
    return None


def _record_clang_rt(
    clang_rt: str,
    *,
    has_asan_or_hwasan_rt: bool,
    seen_clang_rts: set[str],
    out: list[str],
) -> None:
    """Append canonical `<CLANG_RT:*>` once, absorbing UBSan under ASan/HWASan."""
    if clang_rt == "<CLANG_RT:ubsan>" and has_asan_or_hwasan_rt:
        # ASan/HWASan runtimes already bundle UBSan.
        return
    if clang_rt not in seen_clang_rts:
        seen_clang_rts.add(clang_rt)
        out.append(f"-Clink-arg={clang_rt}")


def _is_linker_library_input(tok: str) -> bool:
    """Return True if a canonical linker token represents a library or object input."""
    if tok.startswith("-l") and len(tok) > 2:
        return True
    if tok.startswith(("-force_load=", "/WHOLEARCHIVE:")):
        return True
    return not tok.startswith("-") and not tok.endswith(".ld")


class _AsNeededFrame:
    """Tracks `--[no-]as-needed` state and pending toggles within one `--push-state` scope."""

    def __init__(self, initial_state: str | None) -> None:
        self.items: list[str | None] = []
        self.committed_state: str | None = initial_state
        self.pending_slot: int | None = None
        self.inherited_active: bool = True

    @property
    def effective_state(self) -> str | None:
        if self.pending_slot is not None:
            return self.items[self.pending_slot]
        return self.committed_state


def _extract_ordered_as_needed_flags(
    canonical: Sequence[str],
) -> tuple[str, ...]:
    """Extract ordered active `--[no-]as-needed` transitions and non-empty scopes.

    Adjacent `--[no-]as-needed` toggles with no intervening library input
    collapse to the last toggle in the run, while toggles separated by library
    inputs stay distinct and ordered. `--push-state`/`--pop-state` brackets are
    kept only when they wrap an active inner `--[no-]as-needed` transition.
    """
    stack: list[_AsNeededFrame] = [_AsNeededFrame(None)]

    def _close_child_frame(child: _AsNeededFrame, *, emit_pop: bool) -> None:
        if child.pending_slot is not None:
            child.items[child.pending_slot] = None
            child.pending_slot = None
        child_tokens = [t for t in child.items if t is not None]
        if child_tokens:
            parent = stack[-1]
            parent.items.append("--push-state")
            parent.items.extend(child_tokens)
            if emit_pop:
                parent.items.append("--pop-state")

    for tok in canonical:
        if tok in ("--as-needed", "--no-as-needed"):
            cur = stack[-1]
            if cur.pending_slot is not None:
                cur.items[cur.pending_slot] = None
            cur.pending_slot = len(cur.items)
            cur.items.append(tok)
        elif tok == "--push-state":
            stack.append(_AsNeededFrame(stack[-1].effective_state))
        elif tok == "--pop-state":
            if len(stack) > 1:
                _close_child_frame(stack.pop(), emit_pop=True)
        elif _is_linker_library_input(tok):
            for frame in reversed(stack):
                if frame.pending_slot is not None:
                    pending_tok = frame.items[frame.pending_slot]
                    if pending_tok == frame.committed_state:
                        frame.items[frame.pending_slot] = None
                    else:
                        frame.committed_state = pending_tok
                        frame.inherited_active = False
                    frame.pending_slot = None
                if not frame.inherited_active:
                    break

    while len(stack) > 1:
        _close_child_frame(stack.pop(), emit_pop=False)

    root = stack[0]
    if root.pending_slot is not None:
        pending_tok = root.items[root.pending_slot]
        if pending_tok == root.committed_state:
            root.items[root.pending_slot] = None
        root.pending_slot = None

    return tuple(f"-Clink-arg={t}" for t in root.items if t is not None)


def _normalize_rustc_link_args(
    link_tokens: Sequence[str],
    normalizer: path_normalizer.PathNormalizer,
    is_fuchsia_target: bool,
    crate_types: Set[str],
    has_rust_coverage: bool,
    is_test_binary: bool,
    is_direct_linker: bool,
) -> tuple[tuple[str, ...], tuple[str, ...]]:
    # 1. Unwrap -Clink-arg and -Clink-args
    raw_flags: list[str] = []
    for tok in link_tokens:
        if tok.startswith("-Clink-arg="):
            raw_flags.append(tok[len("-Clink-arg=") :])
        elif tok.startswith("-Clink-args="):
            raw_flags.extend(shlex.split(tok[len("-Clink-args=") :]))
        else:
            raw_flags.append(tok)

    # 2. Unwrap `-Xlinker <arg>` and split `-Wl,` after dropping bare Clang
    # C++ driver flags so single-dash lld flags forwarded inside `-Wl,` or
    # `-Xlinker` (like `-Wl,-gc-sections`, `-Xlinker -e`) are never confused
    # with Clang driver `-f`/`-g`/`-W`/`-m` flags.
    unfolded: list[str] = []
    k = 0
    while k < len(raw_flags):
        flag = raw_flags[k]
        if flag == "-Xlinker" and k + 1 < len(raw_flags):
            unfolded.append(raw_flags[k + 1])
            k += 2
            continue
        if flag.startswith("-Wl,"):
            unfolded.extend(p for p in flag[4:].split(",") if p)
        else:
            if flag == "-gz":
                flag = "--compress-debug-sections=zlib"
            elif flag.startswith("-gz="):
                flag = "--compress-debug-sections=" + flag[len("-gz=") :]
            elif _is_bare_clang_driver_flag(
                flag, is_direct_linker=is_direct_linker
            ):
                k += 1
                continue
            unfolded.append(flag)
        k += 1

    # 3. Join two-token linker flags
    joined: list[str] = []
    i = 0
    while i < len(unfolded):
        tok = unfolded[i]
        next_tok = unfolded[i + 1] if i + 1 < len(unfolded) else None
        if tok in ("-mllvm", "--mllvm") and next_tok is not None:
            joined.append(f"--mllvm={next_tok}")
            i += 2
        elif tok in ("-plugin-opt", "--plugin-opt") and next_tok is not None:
            joined.append(f"--plugin-opt={next_tok}")
            i += 2
        elif tok == "-z" and next_tok is not None:
            joined.append(f"-z{next_tok}")
            i += 2
        elif tok in ("-e", "--entry", "-entry") and next_tok is not None:
            joined.append(f"--entry={next_tok}")
            i += 2
        elif (
            tok in ("-u", "--undefined", "-undefined") and next_tok is not None
        ):
            joined.append(f"--undefined={next_tok}")
            i += 2
        elif tok in ("--defsym", "-defsym") and next_tok is not None:
            joined.append(f"--defsym={next_tok}")
            i += 2
        elif tok in ("--wrap", "-wrap") and next_tok is not None:
            joined.append(f"--wrap={next_tok}")
            i += 2
        elif tok in ("--image-base", "-image-base") and next_tok is not None:
            joined.append(f"--image-base={next_tok}")
            i += 2
        elif (
            tok in ("--retain-symbols-file", "-retain-symbols-file")
            and next_tok is not None
        ):
            joined.append(f"--retain-symbols-file={next_tok}")
            i += 2
        elif tok in ("-Ttext", "-Tdata", "-Tbss") and next_tok is not None:
            joined.append(f"{tok}={next_tok}")
            i += 2
        elif tok in ("-soname", "--soname", "-h") and next_tok is not None:
            joined.append(f"-soname={next_tok}")
            i += 2
        elif tok in ("-Map", "--Map") and next_tok is not None:
            joined.append(f"--Map={next_tok}")
            i += 2
        elif tok in ("-T", "--script") and next_tok is not None:
            joined.append(f"-T{next_tok}")
            i += 2
        elif tok == "--version-script" and next_tok is not None:
            joined.append(f"--version-script={next_tok}")
            i += 2
        elif tok in ("-rpath", "--rpath") and next_tok is not None:
            joined.append(f"-rpath={next_tok}")
            i += 2
        elif tok in ("-rpath-link", "--rpath-link") and next_tok is not None:
            joined.append(f"-rpath-link={next_tok}")
            i += 2
        elif (
            tok in ("-dependency-file", "--dependency-file")
            and next_tok is not None
        ):
            joined.append(f"--dependency-file={next_tok}")
            i += 2
        elif (
            tok in ("-dynamic-linker", "--dynamic-linker")
            and next_tok is not None
        ):
            joined.append(f"-dynamic-linker={next_tok}")
            i += 2
        elif tok == "-oso_prefix" and next_tok is not None:
            joined.append(f"-oso_prefix={next_tok}")
            i += 2
        elif (
            tok in ("-install_name", "-dylib_install_name")
            and next_tok is not None
        ):
            joined.append(f"-install_name={next_tok}")
            i += 2
        elif tok == "-framework" and next_tok is not None:
            joined.append(f"-framework={next_tok}")
            i += 2
        elif tok == "-force_load" and next_tok is not None:
            joined.append(f"-force_load={next_tok}")
            i += 2
        elif (
            tok in ("-icf", "--icf")
            and next_tok is not None
            and not next_tok.startswith("-")
        ):
            joined.append(f"--icf={next_tok}")
            i += 2
        elif (
            tok == "--compress-debug-sections"
            and next_tok is not None
            and not next_tok.startswith("-")
        ):
            joined.append(f"--compress-debug-sections={next_tok}")
            i += 2
        else:
            joined.append(tok)
            i += 1

    # Canonicalize single-token aliases before last-wins scans.
    canonical: list[str] = []
    for tok in joined:
        if tok in _LLD_SINGLE_DASH_ALIASES:
            tok = _LLD_SINGLE_DASH_ALIASES[tok]
        elif tok == "-no-export-dynamic":
            tok = "--no-export-dynamic"
        elif tok == "-gz":
            tok = "--compress-debug-sections=zlib"
        elif tok.startswith("-gz="):
            tok = "--compress-debug-sections=" + tok[len("-gz=") :]
        elif tok.startswith("-icf="):
            tok = "--icf=" + tok[len("-icf=") :]
        elif tok.startswith("--B"):
            tok = "-" + tok[2:]
        elif tok.startswith("-h="):
            tok = "-soname=" + tok[len("-h=") :]
        elif tok.startswith("-mllvm="):
            tok = "--mllvm=" + tok[len("-mllvm=") :]
        elif tok.startswith("-plugin-opt="):
            tok = "--plugin-opt=" + tok[len("-plugin-opt=") :]
        elif tok.startswith("--dynamic-linker="):
            tok = "-dynamic-linker=" + tok[len("--dynamic-linker=") :]
        elif tok.startswith(("-entry=", "-e=")):
            tok = "--entry=" + tok.partition("=")[2]
        elif tok.startswith(("-undefined=", "-u=")):
            tok = "--undefined=" + tok.partition("=")[2]
        elif tok.startswith("-defsym="):
            tok = "--defsym=" + tok[len("-defsym=") :]
        elif tok.startswith("-wrap="):
            tok = "--wrap=" + tok[len("-wrap=") :]
        elif tok.startswith("-image-base="):
            tok = "--image-base=" + tok[len("-image-base=") :]
        elif tok.startswith("-retain-symbols-file="):
            tok = "--retain-symbols-file=" + tok[len("-retain-symbols-file=") :]
        canonical.append(tok)

    # Deduplicate single-valued and toggleable linker flags with last-wins semantics.
    last_group_indices: dict[str, int] = {}
    for idx, tok in enumerate(canonical):
        group_key = _linker_exclusive_group_key(tok)
        if group_key is not None:
            last_group_indices[group_key] = idx

    ordered_as_needed_flags = _extract_ordered_as_needed_flags(canonical)

    # 4. Canonicalize single-token forms & filter structural/driver flags
    has_asan_or_hwasan_rt = False
    has_ubsan_rt = False
    for tok in canonical:
        if tok.startswith("-fsanitize="):
            san_items = set(tok[len("-fsanitize=") :].split(","))
            if "address" in san_items or "hwaddress" in san_items:
                has_asan_or_hwasan_rt = True
            if "undefined" in san_items:
                has_ubsan_rt = True
        elif not tok.startswith("-"):
            rt = _canonicalize_clang_rt_path(tok)
            if rt in ("<CLANG_RT:asan>", "<CLANG_RT:hwasan>"):
                has_asan_or_hwasan_rt = True
            elif rt == "<CLANG_RT:ubsan>":
                has_ubsan_rt = True

    seen_clang_rts: set[str] = set()
    normalized_link_args: list[str] = []
    for idx, tok in enumerate(canonical):
        group_key = _linker_exclusive_group_key(tok)
        if group_key is not None and last_group_indices.get(group_key) != idx:
            continue
        if (
            tok == "-fno-sanitize=vptr"
            and not is_fuchsia_target
            and has_ubsan_rt
        ):
            # Bazel's ubsan_feature injects -fno-sanitize=vptr alongside
            # -fsanitize=undefined into ALL_CC_LINK_ACTION_NAMES on non-Fuchsia
            # hosts (including asan-ubsan/hwasan-ubsan, never GN rustflags).
            continue
        if tok == "-fsanitize-coverage=trace-pc-guard" and (
            has_asan_or_hwasan_rt or has_ubsan_rt
        ):
            # Clang treats -fsanitize-coverage=trace-pc-guard as a no-op when
            # paired with ASan/HWASan/UBSan; standalone sancov links
            # libclang_rt.ubsan_standalone and must remain visible.
            continue
        if (
            tok in ("-fprofile-instr-generate", "-fcoverage-mapping")
            and has_rust_coverage
        ):
            # Only absorb Clang instrumentation driver link flags when Rust
            # itself has `-Cinstrument-coverage` enabled.
            continue
        if tok.startswith("-fsanitize="):
            remaining_items: list[str] = []
            for item in tok[len("-fsanitize=") :].split(","):
                if not item:
                    continue
                if item == "leak" and has_asan_or_hwasan_rt:
                    # ASan and HWASan runtimes bundle LSan; only absorb leak
                    # when paired with ASan/HWASan so standalone leak still fails.
                    continue
                clang_rt = _CLANG_RT_FLAG_MAP.get(f"-fsanitize={item}")
                if clang_rt is not None:
                    _record_clang_rt(
                        clang_rt,
                        has_asan_or_hwasan_rt=has_asan_or_hwasan_rt,
                        seen_clang_rts=seen_clang_rts,
                        out=normalized_link_args,
                    )
                else:
                    remaining_items.append(item)
            if remaining_items:
                normalized_link_args.append(
                    f"-Clink-arg=-fsanitize={','.join(remaining_items)}"
                )
            continue
        clang_rt = _CLANG_RT_FLAG_MAP.get(tok.partition("=")[0])
        if clang_rt is not None:
            _record_clang_rt(
                clang_rt,
                has_asan_or_hwasan_rt=has_asan_or_hwasan_rt,
                seen_clang_rts=seen_clang_rts,
                out=normalized_link_args,
            )
            continue
        if tok in ("-pie", "-no-pie"):
            if is_fuchsia_target and tok == "-pie":
                # GN links Fuchsia Rust binaries directly with lld (PIE implicit);
                # Bazel links via clang++ which adds -pie.
                continue
        # Canonicalize -T / --script / --version-script / --retain-symbols-file paths (once),
        # ignoring section address flags (`-Ttext`, `-Tdata`, `-Tbss`).
        if tok.startswith("--script="):
            tok = "-T" + _normalize_path(tok[len("--script=") :], normalizer)
        elif (
            tok.startswith("-T")
            and len(tok) > 2
            and not tok.startswith(("-Ttext", "-Tdata", "-Tbss"))
        ):
            script_path = tok[3:] if tok.startswith("-T=") else tok[2:]
            tok = "-T" + _normalize_path(script_path, normalizer)
        elif tok.startswith("--version-script="):
            tok = "--version-script=" + _normalize_path(
                tok[len("--version-script=") :], normalizer
            )
        elif tok.startswith("--retain-symbols-file="):
            tok = "--retain-symbols-file=" + _normalize_path(
                tok[len("--retain-symbols-file=") :], normalizer
            )

        # Drop exact driver/plumbing tokens (and `-shared` only for shared-object
        # crate types so a stray `-shared` on a binary link is surfaced).
        # `--as-needed` / `--no-as-needed` are emitted in order separately.
        if tok in _EXACT_LINKER_FLAGS_TO_DROP or tok in (
            "--as-needed",
            "--no-as-needed",
        ):
            continue
        if (
            tok == "-shared"
            and not is_test_binary
            and bool(crate_types & _SHARED_OBJECT_CRATE_TYPES)
        ):
            continue
        # Drop driver/plumbing prefixes (preserving symbolic resolution flags)
        if tok.startswith(_PREFIX_LINKER_FLAGS_TO_DROP) and not tok.startswith(
            ("-Bsymbolic", "-Bno-symbolic")
        ):
            continue
        # Preserve positional .ld linker scripts and canonicalize libclang_rt
        # sanitizer/profile runtimes; drop other positional artifact inputs.
        if not tok.startswith("-"):
            clang_rt_from_path = _canonicalize_clang_rt_path(tok)
            if clang_rt_from_path is not None:
                _record_clang_rt(
                    clang_rt_from_path,
                    has_asan_or_hwasan_rt=has_asan_or_hwasan_rt,
                    seen_clang_rts=seen_clang_rts,
                    out=normalized_link_args,
                )
                continue
            if tok.endswith(".ld"):
                tok = "-T" + _normalize_path(tok, normalizer)
            else:
                continue

        normalized_link_args.append(f"-Clink-arg={tok}")

    return tuple(normalized_link_args), ordered_as_needed_flags


def _dynamic_canonical_bazel_remap_values(
    normalizer: path_normalizer.PathNormalizer,
) -> Set[str]:
    if not isinstance(normalizer, path_normalizer.BazelPathNormalizer):
        return frozenset()
    build_dir = getattr(
        normalizer.bazel_paths, "ninja_build_dir", None
    ) or getattr(normalizer.bazel_paths, "build_dir", None)
    if not build_dir:
        return frozenset()
    rel = os.path.relpath(
        normalizer.fuchsia_dir, pathlib.Path(build_dir).resolve()
    )
    return frozenset((f"={rel}",))


def _split_env_var(arg: str) -> tuple[str, str] | None:
    if arg.startswith(("-", "@")) or "=" not in arg:
        return None
    varname, _, value = arg.partition("=")
    if (
        varname
        and all(c.isalnum() or c == "_" for c in varname)
        and not varname[0].isdigit()
    ):
        return varname, value
    return None


def is_ignored_rustc_env_var(varname: str) -> bool:
    """Returns True if the environment variable should be filtered out."""
    return varname in _IGNORED_RUSTC_ENV_VARS or varname.startswith(
        _IGNORED_RUSTC_ENV_PREFIXES
    )


def normalize_rustc_arg(
    arg: str,
    normalizer: path_normalizer.PathNormalizer,
    pgo_profile_path: str | None = None,
) -> str:
    """Normalize a single rustc argument."""
    normalized = _normalize_codegen_flag(arg)
    if (
        not normalized
        or normalized == "-Cstrip=none"
        or normalized.startswith(_ARGS_TO_IGNORE)
    ):
        return ""

    l_link_val = _extract_l_link_arg(normalized)
    if l_link_val is not None:
        return f"-Clink-arg={l_link_val}"
    if _is_ignorable_native_lib_arg(normalized):
        return ""

    if normalized.startswith(("-L", "-Lnative", "-Ldependency")):
        return _normalize_lib_search_arg(normalized, normalizer)

    # Preserve environment variables (e.g. RUST_BACKTRACE=1) without path normalization,
    # and filter out internal build/wrapper environment variables.
    env_pair = _split_env_var(normalized)
    if env_pair is not None:
        varname, _ = env_pair
        return "" if is_ignored_rustc_env_var(varname) else normalized

    if normalized.startswith("--remap-path-prefix="):
        val = normalized[len("--remap-path-prefix=") :]
        canonical_bazel_remaps = (
            _CANONICAL_BAZEL_RUSTC_REMAP_VALUES
            | _dynamic_canonical_bazel_remap_values(normalizer)
        )
        if val in _SANDBOX_REMAP_PATH_PREFIX_VALUES or (
            isinstance(normalizer, path_normalizer.BazelPathNormalizer)
            and val in canonical_bazel_remaps
        ):
            return ""
        from_path, equal, to_path = val.rpartition("=")
        if equal:
            norm_from = _normalize_path(from_path, normalizer)
            norm_to = _normalize_path(to_path, normalizer)
            return f"--remap-path-prefix={norm_from}={norm_to}"
        return f"--remap-path-prefix={_normalize_path(val, normalizer)}"

    if normalized.startswith("-Cprofile-use="):
        val = normalized[len("-Cprofile-use=") :]
        if val:
            return f"-Cprofile-use={path_normalizer.normalize_pgo_profile_path(val, normalizer, normalize_fn=_normalize_path, pgo_profile_path=pgo_profile_path)}"

    if not normalized.startswith("-"):
        if os.path.basename(normalized) == "rustc":
            return "rustc"
        if (
            normalized.startswith("bazel-out")
            and "fuchsia_prebuilt_rust" in normalized
        ):
            return ""
        return _normalize_path(normalized, normalizer)

    return normalized


def normalize_rustc_cmd(
    cmd: str,
    normalizer: path_normalizer.PathNormalizer,
    pgo_profile_path: str | None = None,
) -> list[str]:
    """Normalize a full rustc command.

    Preserves semantic ordering for `--remap-path-prefix=` and lint groups
    delimited by warning/lint-group barriers, resolves single-value flags,
    booleans, `-Ctarget-feature=`, `-Clinker-features=`, and env vars with
    last-wins semantics, and sorts order-independent flags canonically.

    Args:
        cmd: The command to normalize.
        normalizer: A PathNormalizer instance.

    Returns:
        The normalized command arguments.
    """
    # Strip `--local-only` wrappers *before* merging two-token flags so
    # `--local-only=-C opt-level=3` merges into `-Copt-level=3`.
    stripped_tokens: list[str] = []
    for tok in shlex.split(cmd):
        unwrapped = _strip_local_only(tok)
        if unwrapped:
            stripped_tokens.append(unwrapped)

    merged_tokens: list[str] = []
    skip_next = False

    flags_with_values = {
        "-A": "-A",
        "-C": "-C",
        "-D": "-D",
        "-F": "-F",
        "-W": "-W",
        "-Z": "-Z",
        "-l": "-l",
        "-o": "-o=",
        "--allow": "-A",
        "--codegen": "-C",
        "--deny": "-D",
        "--forbid": "-F",
        "--force-warn": "--force-warn=",
        "--warn": "-W",
        "--target": "--target=",
        "-L": "-L=",
        "-Lall": "-Lall=",
        "-Lcrate": "-Lcrate=",
        "-Lframework": "-Lframework=",
        "-Lnative": "-Lnative=",
        "-Ldependency": "-Ldependency=",
        "--extern": "--extern=",
        "--cfg": "--cfg=",
        "--check-cfg": "--check-cfg=",
        "--crate-type": "--crate-type=",
        "--crate-name": "--crate-name=",
        "--edition": "--edition=",
        "--color": "--color=",
        "--cap-lints": "--cap-lints=",
        "--error-format": "--error-format=",
        "--out-dir": "--out-dir=",
        "--emit": "--emit=",
        "--sysroot": "--sysroot=",
        "--remap-path-prefix": "--remap-path-prefix=",
        "--remap-path-scope": "--remap-path-scope=",
    }

    for i, token in enumerate(stripped_tokens):
        if skip_next:
            skip_next = False
            continue

        if token in flags_with_values and i + 1 < len(stripped_tokens):
            merged_tokens.append(
                f"{flags_with_values[token]}{stripped_tokens[i + 1]}"
            )
            skip_next = True
        elif (
            token.startswith("-o")
            and len(token) > 2
            and not token.startswith("-o=")
        ):
            merged_tokens.append(f"-o={token[2:]}")
        else:
            merged_tokens.append(token)

    converted_tokens = tuple(_normalize_codegen_flag(t) for t in merged_tokens)

    # Deduplicate single-valued -C<key> flags with last-wins semantics and
    # detect whether rustc invokes ld.lld directly or through a C compiler
    # driver (before `_ARGS_TO_IGNORE` strips `-Clinker=`).
    last_c_indices: dict[str, int] = {}
    linker_path: str | None = None
    for idx, token in enumerate(converted_tokens):
        if token.startswith("-Clinker="):
            linker_path = token[len("-Clinker=") :]
        if token.startswith("-C") and not token.startswith(_ARGS_TO_IGNORE):
            key = token[2:].split("=", 1)[0]
            if key not in _MULTI_VALUE_CODEGEN_KEYS:
                last_c_indices[key] = idx

    filtered_tokens: list[str] = []
    for idx, token in enumerate(converted_tokens):
        if token.startswith("-C") and not token.startswith(_ARGS_TO_IGNORE):
            key = token[2:].split("=", 1)[0]
            if key not in _MULTI_VALUE_CODEGEN_KEYS:
                if last_c_indices.get(key) != idx:
                    continue
        filtered_tokens.append(token)

    # Collect target & crate types (splitting comma-separated `--crate-type=`).
    crate_types: set[str] = set()
    cap_lints_flag: str | None = None
    non_repeatable_long_flags: list[str] = []
    target_features: dict[str, str] = {}
    linker_features: dict[str, str] = {}
    non_link_tokens: list[str] = []
    link_tokens: list[str] = []
    explicit_l_link_tokens: list[str] = []

    for t in filtered_tokens:
        if t.startswith(("-Clink-arg=", "-Clink-args=")):
            link_tokens.append(t)
            continue
        l_link_val = _extract_l_link_arg(t)
        if l_link_val is not None:
            wrapped_link_tok = f"-Clink-arg={l_link_val}"
            link_tokens.append(wrapped_link_tok)
            explicit_l_link_tokens.append(wrapped_link_tok)
            continue
        if t.startswith("-Ctarget-feature="):
            raw_feats = t[len("-Ctarget-feature=") :]
            for feat in raw_feats.split(","):
                feat = feat.strip()
                if not feat:
                    continue
                key = feat[1:] if feat.startswith(("+", "-")) else feat
                target_features[key] = feat
            continue
        if t.startswith("-Clinker-features="):
            raw_feats = t[len("-Clinker-features=") :]
            for feat in raw_feats.split(","):
                feat = feat.strip()
                if not feat:
                    continue
                key = feat[1:] if feat.startswith(("+", "-")) else feat
                linker_features[key] = feat
            continue
        if t.startswith("-Cunsafe-allow-abi-mismatch="):
            raw_mismatches = t[len("-Cunsafe-allow-abi-mismatch=") :]
            for mismatch in raw_mismatches.split(","):
                mismatch = mismatch.strip()
                if mismatch:
                    non_link_tokens.append(
                        f"-Cunsafe-allow-abi-mismatch={mismatch}"
                    )
            continue
        if t.startswith("--crate-type="):
            for ct in t[len("--crate-type=") :].split(","):
                if ct:
                    crate_types.add(ct)
            continue
        non_link_tokens.append(t)

    # Categorize remaining tokens while preserving semantic order where required.
    unordered_long_flags: set[str] = {
        f"--crate-type={ct}" for ct in crate_types
    }
    raw_remap_flags: list[str] = []
    # Each element in lint_segments is (optional_barrier_flag, {canon_lint_key: normalized_flag}).
    lint_segments: list[tuple[str | None, dict[str, str]]] = [(None, {})]
    sticky_lint_keys: set[str] = set()
    warnings_flag: str | None = None
    c_flags: set[str] = {
        *(f"-Ctarget-feature={val}" for val in target_features.values()),
        *(f"-Clinker-features={val}" for val in linker_features.values()),
    }
    source_lib_dirs: set[str] = set()
    z_flags: set[str] = set()
    env_vars: dict[str, str] = {}
    positional_args: set[str] = set()

    for t in non_link_tokens:
        norm = normalize_rustc_arg(
            t, normalizer=normalizer, pgo_profile_path=pgo_profile_path
        )
        if not norm:
            continue

        # Environment variables: last-wins per key.
        env_pair = _split_env_var(norm)
        if env_pair is not None:
            k, v = env_pair
            env_vars[k] = v
            continue

        # `--cap-lints` honors the first occurrence on the rustc command line.
        if norm.startswith("--cap-lints="):
            if cap_lints_flag is None:
                cap_lints_flag = norm
            continue

        # Non-repeatable `--*` options (--target=, --edition=, --crate-name=, --color=):
        # preserve every occurrence rather than collapsing duplicates.
        if norm.startswith("--") and "=" in norm:
            opt_name = norm.partition("=")[0]
            if opt_name in _NON_REPEATABLE_LONG_OPTS:
                non_repeatable_long_flags.append(norm)
                continue

        # --remap-path-prefix=: collect in order, deduplicated right-to-left below.
        if norm.startswith("--remap-path-prefix="):
            raw_remap_flags.append(norm)
            continue

        # Lint flags: preserve group barriers, respect sticky -F/--force-warn=
        # precedence, and apply last-wins for non-sticky individual overrides.
        if norm.startswith(_LINT_PREFIXES):
            prefix, lint_name = _lint_prefix_and_name(norm)
            canon_key = lint_name.replace("-", "_")
            if canon_key in sticky_lint_keys:
                continue
            is_sticky = prefix in ("-F", "--force-warn=")
            if is_sticky:
                sticky_lint_keys.add(canon_key)
            if canon_key == "warnings":
                warnings_flag = norm
            elif canon_key in _LINT_GROUP_BARRIERS:
                prev_barrier, prev_indiv = lint_segments[-1]
                empty_indiv: dict[str, str] = {}
                if (
                    prev_barrier is not None
                    and not prev_indiv
                    and _lint_prefix_and_name(prev_barrier)[1].replace("-", "_")
                    == canon_key
                    and _lint_prefix_and_name(prev_barrier)[0]
                    not in ("-F", "--force-warn=")
                ):
                    lint_segments[-1] = (norm, empty_indiv)
                else:
                    lint_segments.append((norm, empty_indiv))
            else:
                for _, prev_indiv in lint_segments[:-1]:
                    prev_indiv.pop(canon_key, None)
                lint_segments[-1][1][canon_key] = norm
            continue

        if norm.startswith(("-Lnative=", "-Lcrate=", "-Lframework=")):
            source_lib_dirs.add(norm)
            continue
        if norm.startswith("-C"):
            c_flags.add(norm)
            continue
        if norm.startswith("-Z"):
            z_flags.add(norm)
            continue
        if norm.startswith("-"):
            unordered_long_flags.add(norm)
            continue

        positional_args.add(norm)

    is_fuchsia_target = any(
        "fuchsia" in f
        for f in non_repeatable_long_flags
        if f.startswith("--target=")
    )
    if is_fuchsia_target:
        # On Fuchsia, Bazel links Rust binaries via clang++ from cc_toolchain
        # and passes -Cdefault-linker-libraries so rustc does not pass
        # -nodefaultlibs (which would strip libc++/compiler-rt), while GN links
        # Rust with lld directly and omits this flag. Explicit
        # -Cdefault-linker-libraries=no (freestanding) and Linux host
        # -Cdefault-linker-libraries are still preserved.
        c_flags.discard("-Cdefault-linker-libraries")

    if cap_lints_flag is not None:
        unordered_long_flags.add(cap_lints_flag)

    has_rust_coverage = any(
        f == "-Cinstrument-coverage"
        or (
            f.startswith("-Cinstrument-coverage=")
            and f
            not in (
                "-Cinstrument-coverage=no",
                "-Cinstrument-coverage=0",
            )
        )
        for f in c_flags
    )

    is_direct_linker: bool
    if linker_path is not None:
        is_direct_linker = (
            os.path.basename(linker_path) in _DIRECT_LINKER_BASENAMES
        )
    else:
        is_direct_linker = (
            isinstance(normalizer, path_normalizer.GnPathNormalizer)
            and is_fuchsia_target
        )

    is_test_binary = "--test" in unordered_long_flags
    is_linkable = is_test_binary or not (
        crate_types and crate_types.issubset({"rlib", "lib", "staticlib"})
    )
    ordered_link_args: tuple[str, ...] = ()
    if is_linkable:
        unordered_link_args, ordered_link_args = _normalize_rustc_link_args(
            link_tokens,
            normalizer,
            is_fuchsia_target=is_fuchsia_target,
            crate_types=crate_types,
            has_rust_coverage=has_rust_coverage,
            is_test_binary=is_test_binary,
            is_direct_linker=is_direct_linker,
        )
        c_flags.update(unordered_link_args)
    elif explicit_l_link_tokens:
        unordered_link_args, ordered_link_args = _normalize_rustc_link_args(
            explicit_l_link_tokens,
            normalizer,
            is_fuchsia_target=is_fuchsia_target,
            crate_types=crate_types,
            has_rust_coverage=has_rust_coverage,
            is_test_binary=is_test_binary,
            is_direct_linker=is_direct_linker,
        )
        c_flags.update(unordered_link_args)

    compacted_segments: list[tuple[str | None, dict[str, str]]] = []
    for barrier, indiv_map in lint_segments:
        if (
            compacted_segments
            and barrier is not None
            and compacted_segments[-1][0] is not None
            and not compacted_segments[-1][1]
            and _lint_prefix_and_name(compacted_segments[-1][0])[1].replace(
                "-", "_"
            )
            == _lint_prefix_and_name(barrier)[1].replace("-", "_")
            and _lint_prefix_and_name(compacted_segments[-1][0])[0]
            not in ("-F", "--force-warn=")
        ):
            compacted_segments[-1] = (barrier, dict(indiv_map))
        else:
            compacted_segments.append((barrier, dict(indiv_map)))

    flattened_lints: list[str] = []
    for barrier, indiv_map in compacted_segments:
        if barrier is not None:
            flattened_lints.append(barrier)
        flattened_lints.extend(sorted(indiv_map.values()))
    if warnings_flag is not None:
        flattened_lints.append(warnings_flag)

    # rustc's FilePathMapping evaluates --remap-path-prefix=FROM=TO entries in
    # reverse CLI order (.rev(), splitting on the rightmost '='), so later
    # entries take precedence and shadow earlier entries with the same FROM.
    ordered_remap_rev: list[str] = []
    remap_from_seen: set[str] = set()
    for remap_flag in reversed(raw_remap_flags):
        remap_val = remap_flag[len("--remap-path-prefix=") :]
        from_prefix, sep, _ = remap_val.rpartition("=")
        dedup_key = from_prefix if sep else remap_val
        if dedup_key not in remap_from_seen:
            remap_from_seen.add(dedup_key)
            ordered_remap_rev.append(remap_flag)
    ordered_remap_flags = list(reversed(ordered_remap_rev))

    env_flags = [f"{k}={v}" for k, v in sorted(env_vars.items())]

    return (
        sorted((*unordered_long_flags, *non_repeatable_long_flags))
        + ordered_remap_flags
        + flattened_lints
        + sorted(c_flags)
        + list(ordered_link_args)
        + sorted(source_lib_dirs)
        + sorted(z_flags)
        + env_flags
        + sorted(positional_args)
    )
