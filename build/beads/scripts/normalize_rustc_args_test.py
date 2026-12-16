# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import pathlib
import tempfile
import unittest

from build.bazel.scripts import build_utils
from build.beads.scripts import (
    flags_differences,
    normalize_rustc_args,
    path_normalizer,
)


class MockPathNormalizer(path_normalizer.PathNormalizer):
    def normalize_path(self, path: str) -> str:
        return path


class TestNormalizeRustcArgs(unittest.TestCase):
    def test_normalize_rustc_cmd(self) -> None:
        mock_normalizer = MockPathNormalizer()

        BASIC_TEST_CASES = (
            # Basic args
            ("params.rs", ("params.rs",)),
            # Flag conversions
            ("--codegen=foo=bar", ("-Cfoo=bar",)),
            ("-Cfoo=bar=baz", ("-Cfoo=bar=baz",)),
            ("-C foo=bar=baz", ("-Cfoo=bar=baz",)),
            ("-Cfoo-bar -C foo=zoo", ("-Cfoo-bar", "-Cfoo=zoo")),
            (
                "rustc -obinary --target fuchsia-x64 -C foo=bar",
                ("--target=fuchsia-x64", "-Cfoo=bar", "rustc"),
            ),
            # --local-only stripping before two-token merge and -O canonicalization
            (
                "rustc --local-only=-C opt-level=1 --local-only -O -C foo=bar",
                ("-Cfoo=bar", "-Copt-level=2", "rustc"),
            ),
        )
        for arg, expected in BASIC_TEST_CASES:
            self.assertSequenceEqual(
                normalize_rustc_args.normalize_rustc_cmd(arg, mock_normalizer),
                expected,
                msg=f"For input '{arg}'",
            )

    def test_normalize_rustc_arg(self) -> None:
        mock_normalizer = MockPathNormalizer()

        BASIC_TEST_CASES = (
            # Basic args
            ("params.rs", "params.rs"),
            # Flag conversions
            ("--codegen=foo=bar", "-Cfoo=bar"),
            ("--allow=dead_code", "-Adead_code"),
            ("--allow=unused-results", "-Aunused_results"),
            ("--deny=warnings", "-Dwarnings"),
            ("--forbid=unsafe_code", "-Funsafe_code"),
            ("--warn=unused_imports", "-Wunused_imports"),
            ("--allow-features=test", "--allow-features=test"),
            ("-O", "-Copt-level=2"),
            # Ignored args
            ("--extern", ""),
            ("-L", ""),
            ("-Ldependency", ""),
            ("-l", ""),
            ("-lfdio", ""),
            ("-ldylib=fdio", ""),
            ("-lstatic=c_helper", ""),
            ("-lstatic=foo:foo_renamed", ""),
            ("-lframework=CoreFoundation", ""),
            ("--local-only=-ldylib=fdio", ""),
            ("@shell:foo", ""),
            ("--emit=dep-info", ""),
            ("-Zdep-info-omit-d-target", ""),
            ("-Ztemps-dir=exe.unstripped/foo.rustc_temps", ""),
            ("--error-format=human", ""),
            ("--remote-only", ""),
            ("--remote-inputs=foo.json", ""),
            ("--remote-disable", ""),
            ("--local-only=-Cincremental=obj/inc", ""),
            ("--remap-path-prefix=${pwd}=.", ""),
            ("--remap-path-prefix=${exec_root}=.", ""),
            ("--remap-path-prefix=${output_base}=.", ""),
            ("--remap-path-prefix=.=.", ""),
            ("--remap-path-prefix==../..", "--remap-path-prefix==../.."),
            ("--remap-path-prefix=../=../", "--remap-path-prefix=../=../"),
            ("-Cstrip=none", ""),
            ("--cfg=__rust_toolchain=stable", ""),
            ("-Cmetadata=123", ""),
            ("CARGO_PKG_NAME=foo", ""),
            ("-Zstaticlib-allow-rdylib-deps", ""),
            ("-Zstaticlib-prefer-dynamic", ""),
            # Un-ignored flags & boolean canonicalization
            ("-Cdebug-assertions=y", "-Cdebug-assertions"),
            ("-Cdebug-assertions=on", "-Cdebug-assertions"),
            ("-Cdebug-assertions=no", "-Cdebug-assertions=no"),
            ("-Cdebug-assertions=off", "-Cdebug-assertions=no"),
            ("-Cdebug-assertions=false", "-Cdebug-assertions=no"),
            ("-Cdebug-assertions=TRUE", "-Cdebug-assertions=TRUE"),
            ("-Cdebuginfo=2", "-Cdebuginfo=2"),
            ("-Cembed-bitcode=no", "-Cembed-bitcode=no"),
            ("-Cembed-bitcode=n", "-Cembed-bitcode=no"),
            ("-Cembed-bitcode=NO", "-Cembed-bitcode=NO"),
            ("-Cembed-bitcode=true", "-Cembed-bitcode"),
            ("-Ccodegen-units=16", "-Ccodegen-units=16"),
            ("-Cstrip=debuginfo", "-Cstrip=debuginfo"),
            ("-Copt-level=3", "-Copt-level=3"),
            ("--codegen=opt-level=3", "-Copt-level=3"),
            ("--local-only=--codegen=opt-level=3", "-Copt-level=3"),
            ("RUST_BACKTRACE=1", "RUST_BACKTRACE=1"),
            ("-Cforce-frame-pointers=yes", "-Cforce-frame-pointers"),
            ("-Cprefer-dynamic=true", "-Cprefer-dynamic"),
            ("-Cdefault-linker-libraries=y", "-Cdefault-linker-libraries"),
            ("-Clink-arg=-s", "-Clink-arg=-s"),
            ("-llink-arg=-s", "-Clink-arg=-s"),
            (
                "-llink-arg:+verbatim=--defsym=a=1",
                "-Clink-arg=--defsym=a=1",
            ),
            ("-lstatic:+whole-archive=reg", "-lstatic:+whole-archive=reg"),
            ("-lstatic:-bundle=helper", "-lstatic:-bundle=helper"),
            ("-ldylib:+as-needed=opt", "-ldylib:+as-needed=opt"),
            ("-llink-arg:-verbatim=foo.lib", "-llink-arg:-verbatim=foo.lib"),
            ("-lraw-dylib=kernel32", "-lraw-dylib=kernel32"),
            ("-llink-arg=", "-llink-arg="),
            (
                "-Cprofile-use=external/fuchsia_build_info+/pgo.profdata",
                "-Cprofile-use=<GENERATED>/pgo.profdata",
            ),
            (
                "-Cprofile-use=../../some/custom/profile.data",
                "-Cprofile-use=../../some/custom/profile.data",
            ),
            ("-ldylib=heapdump_instrumentation", ""),
            # Linker args normalization
            ("-Clinker=/path/to/clang", ""),
            ("-Clinker=lld", ""),
        )
        for arg, expected in BASIC_TEST_CASES:
            self.assertEqual(
                normalize_rustc_args.normalize_rustc_arg(arg, mock_normalizer),
                expected,
                msg=f"For input '{arg}'",
            )
        self.assertEqual(
            normalize_rustc_args.normalize_rustc_arg(
                "-Cprofile-use=../../some/custom/profile.data",
                mock_normalizer,
                pgo_profile_path="../../some/custom/profile.data",
            ),
            "-Cprofile-use=<GENERATED>/pgo.profdata",
        )

    def test_codegen_deduplication_and_multi_value(self) -> None:
        mock_normalizer = MockPathNormalizer()
        # Single-valued -C flag deduplication with last-wins semantics
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --local-only=--codegen=opt-level=0 -Copt-level=s",
                mock_normalizer,
            ),
            ("-Copt-level=s", "rustc"),
        )

        # -Cstrip=debuginfo followed by -Cstrip=none (which normalizes to empty)
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --codegen=strip=debuginfo -Cstrip=none",
                mock_normalizer,
            ),
            ("rustc",),
        )

        # Boolean synonym normalization + last-wins deduplication in both directions
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Cforce-frame-pointers=no -Cforce-frame-pointers=yes",
                mock_normalizer,
            ),
            ("-Cforce-frame-pointers", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Cdebug-assertions -Cdebug-assertions=false",
                mock_normalizer,
            ),
            ("-Cdebug-assertions=no", "rustc"),
        )

        # Comma-separated and separate -Ctarget-feature= use per-feature last-wins
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Ctarget-feature=+v,-crt-static -Ctarget-feature=+m,+crt-static",
                mock_normalizer,
            ),
            (
                "-Ctarget-feature=+crt-static",
                "-Ctarget-feature=+m",
                "-Ctarget-feature=+v",
                "rustc",
            ),
        )

        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Cllvm-args=--foo -Cllvm-args=--bar",
                mock_normalizer,
            ),
            ("-Cllvm-args=--bar", "-Cllvm-args=--foo", "rustc"),
        )

        # On Fuchsia targets, -Cdefault-linker-libraries (Bazel clang++ driver
        # flag) is filtered out, while explicit -Cdefault-linker-libraries=no
        # (freestanding) and host Linux -Cdefault-linker-libraries are kept.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-fuchsia -Cdefault-linker-libraries main.rs",
                mock_normalizer,
            ),
            ("--target=x86_64-unknown-fuchsia", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-fuchsia -Cdefault-linker-libraries -Cdefault-linker-libraries=no main.rs",
                mock_normalizer,
            ),
            (
                "--target=x86_64-unknown-fuchsia",
                "-Cdefault-linker-libraries=no",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-linux-gnu -Cdefault-linker-libraries main.rs",
                mock_normalizer,
            ),
            (
                "--target=x86_64-unknown-linux-gnu",
                "-Cdefault-linker-libraries",
                "main.rs",
                "rustc",
            ),
        )

    def test_lint_barriers_and_precedence(self) -> None:
        mock_normalizer = MockPathNormalizer()
        # Swapping -Aunused_imports across a static lint group barrier changes behavior.
        self.assertNotEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Dunused -Aunused_imports main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Aunused_imports -Dunused main.rs",
                mock_normalizer,
            ),
        )
        # `warnings` remaps final Warn-level lints globally, so -Dwarnings / -Fwarnings
        # do not act as positional barriers against individual lint overrides.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Dwarnings -Aunused_results main.rs",
                mock_normalizer,
            ),
            ("-Aunused_results", "-Dwarnings", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Aunused_results -Dwarnings main.rs",
                mock_normalizer,
            ),
            ("-Aunused_results", "-Dwarnings", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Fwarnings -Aunused_results main.rs",
                mock_normalizer,
            ),
            ("-Aunused_results", "-Fwarnings", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Aunused_results -Fwarnings main.rs",
                mock_normalizer,
            ),
            ("-Aunused_results", "-Fwarnings", "main.rs", "rustc"),
        )
        # Multiple `warnings` flags still resolve via last-wins (and sticky -F).
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Dwarnings -Awarnings main.rs",
                mock_normalizer,
            ),
            ("-Awarnings", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Awarnings -Dwarnings main.rs",
                mock_normalizer,
            ),
            ("-Dwarnings", "main.rs", "rustc"),
        )
        # Re-emitted non-sticky defaults later in the command shadow earlier
        # identical-key entries before a barrier while unique pre-barrier lints stay.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Dderef_nullptr -Aunknown-lints -Dunused -Aunknown_lints -Dderef_nullptr -Wunused_crate_dependencies main.rs",
                mock_normalizer,
            ),
            (
                "-Dunused",
                "-Aunknown_lints",
                "-Dderef_nullptr",
                "-Wunused_crate_dependencies",
                "main.rs",
                "rustc",
            ),
        )
        # Non-overridden pre-barrier individual lints stay before the barrier.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Wunused_results -Dunused -Dderef_nullptr main.rs",
                mock_normalizer,
            ),
            (
                "-Wunused_results",
                "-Dunused",
                "-Dderef_nullptr",
                "main.rs",
                "rustc",
            ),
        )
        # Within the same segment (no barrier), the last override wins.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Dwarnings -Wunused_results -Aunused-results main.rs",
                mock_normalizer,
            ),
            ("-Aunused_results", "-Dwarnings", "main.rs", "rustc"),
        )
        # Sticky -F (--forbid) and --force-warn= cannot be downgraded or replaced.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Funused_results -Aunused_results main.rs",
                mock_normalizer,
            ),
            ("-Funused_results", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Fwarnings -Awarnings main.rs",
                mock_normalizer,
            ),
            ("-Fwarnings", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --force-warn=unused_imports -Dunused_imports main.rs",
                mock_normalizer,
            ),
            ("--force-warn=unused_imports", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --force-warn=unused_imports -Funused_imports main.rs",
                mock_normalizer,
            ),
            ("--force-warn=unused_imports", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Funused_imports --force-warn=unused_imports main.rs",
                mock_normalizer,
            ),
            ("-Funused_imports", "main.rs", "rustc"),
        )
        # `warnings` is tracked outside lint barriers and emitted at a fixed
        # position, preserving sticky -F/--force-warn= across barriers.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Dwarnings -Wrust_2018_idioms main.rs",
                mock_normalizer,
            ),
            ("-Wrust_2018_idioms", "-Dwarnings", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Wrust_2018_idioms -Dwarnings main.rs",
                mock_normalizer,
            ),
            ("-Wrust_2018_idioms", "-Dwarnings", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Fwarnings -Wrust_2018_idioms -Awarnings main.rs",
                mock_normalizer,
            ),
            ("-Wrust_2018_idioms", "-Fwarnings", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Wrust_2018_idioms -Fwarnings -Dwarnings main.rs",
                mock_normalizer,
            ),
            ("-Wrust_2018_idioms", "-Fwarnings", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --force-warn=warnings -Wrust_2018_idioms -Dwarnings main.rs",
                mock_normalizer,
            ),
            ("-Wrust_2018_idioms", "--force-warn=warnings", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Wrust_2018_idioms --force-warn=warnings -Awarnings main.rs",
                mock_normalizer,
            ),
            ("-Wrust_2018_idioms", "--force-warn=warnings", "main.rs", "rustc"),
        )

    def test_two_token_flags_and_env_preservation(self) -> None:
        mock_normalizer = MockPathNormalizer()
        cmd = (
            "rustc -L /some/dir -Lnative /native/dir -Ldependency /dep/dir "
            "--extern foo=bar.rlib --crate-type rlib -l static=c_helper "
            "--allow dead_code -D warnings -Z unstable-options "
            "--remote-inputs=foo.json --remote-disable --local-only=-Cincremental=obj/inc main.rs"
        )
        expected = (
            "--crate-type=rlib",
            "-Adead_code",
            "-Dwarnings",
            "-Zunstable-options",
            "main.rs",
            "rustc",
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(cmd, mock_normalizer),
            expected,
        )

        # Multi-crate-type preserves both types and treats mixed rlib,cdylib as linkable
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=rlib,cdylib -Clink-arg=-Wl,-z,defs main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=cdylib",
                "--crate-type=rlib",
                "-Clink-arg=-zdefs",
                "main.rs",
                "rustc",
            ),
        )

        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            fuchsia_dir.mkdir(parents=True)
            build_dir.mkdir(parents=True)
            (fuchsia_dir / ".jiri_manifest").write_text("")
            build_utils.BazelPaths.write_topdir_config_for_test(
                fuchsia_dir, "gen/build/bazel\n"
            )

            gn_norm = path_normalizer.GnPathNormalizer(fuchsia_dir, build_dir)
            bazel_norm = path_normalizer.BazelPathNormalizer(
                build_utils.BazelPaths(fuchsia_dir, build_dir)
            )
            cmd_with_env = (
                "FOO=1 RUST_BACKTRACE=1 FOO=2 CARGO_PKG_VERSION=0.1.0 PATH=/usr/bin "
                "rustc -Lnative=../../third_party/rust -Lnative=obj/plumbing main.rs"
            )
            expected_with_env = (
                "-Lnative={SOURCE_ROOT}/third_party/rust",
                "FOO=2",
                "RUST_BACKTRACE=1",
                "main.rs",
                "rustc",
            )
            self.assertSequenceEqual(
                normalize_rustc_args.normalize_rustc_cmd(cmd_with_env, gn_norm),
                expected_with_env,
            )
            bazel_with_lib = "rustc -Lnative=third_party/rust -Lnative=bazel-out/k8-opt/bin src/main.rs"
            self.assertSequenceEqual(
                normalize_rustc_args.normalize_rustc_cmd(
                    bazel_with_lib, bazel_norm
                ),
                (
                    "-Lnative={SOURCE_ROOT}/third_party/rust",
                    "rustc",
                    "{SOURCE_ROOT}/src/main.rs",
                ),
            )

    def test_two_token_cfg_and_bsymbolic_preservation(self) -> None:
        mock_normalizer = MockPathNormalizer()
        cmd = (
            "rustc --crate-type=bin "
            "--cfg custom_flag "
            "--check-cfg 'cfg(custom_flag)' "
            '--cfg __rust_toolchain="stable" '
            "-Clink-arg=-Wl,-Bdynamic,-Bsymbolic,-Bsymbolic-functions,-Bno-symbolic "
            "main.rs"
        )
        expected = (
            "--cfg=custom_flag",
            "--check-cfg=cfg(custom_flag)",
            "--crate-type=bin",
            "-Clink-arg=-Bno-symbolic",
            "main.rs",
            "rustc",
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(cmd, mock_normalizer),
            expected,
        )
        self.assertNotEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,-Bsymbolic,-Bno-symbolic main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,-Bno-symbolic,-Bsymbolic main.rs",
                mock_normalizer,
            ),
        )

    def test_link_args_normalization(self) -> None:
        mock_normalizer = MockPathNormalizer()

        # rlib strips all link args
        cmd_rlib = "rustc --crate-type=rlib -Clink-arg=-Wl,--icf=all -Clink-arg=-Wl,--gc-sections main.rs"
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(cmd_rlib, mock_normalizer),
            ("--crate-type=rlib", "main.rs", "rustc"),
        )

        # staticlib strips all link args and ignores fdio_for_rust_stdlib link_dep and -l flags
        cmd_staticlib = "rustc --crate-type=staticlib -ldylib=fdio -lstatic=custom -Clink-arg=-Wl,--icf=all main.rs"
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                cmd_staticlib, mock_normalizer
            ),
            ("--crate-type=staticlib", "main.rs", "rustc"),
        )

        # bin preserves semantic linker flags (including single-dash lld aliases like -Wl,-gc-sections
        # and -Wl,-fatal-warnings), drops bare cc_toolchain -f/-g/-W/-m driver flags and ThinLTO/libc++ plumbing.
        cmd_bin = (
            "rustc --crate-type=bin "
            "-ldylib=fdio "
            "-ldylib=heapdump_instrumentation "
            "-lstatic=c_helper -Clink-arg=-lc_helper "
            '-Clink-args="--push-state -Bdynamic -lc++ --pop-state" '
            "-Clink-arg=--thinlto-jobs=8 "
            "-Clink-arg=-Wl,--icf=all,-gc-sections,-fatal-warnings "
            "-Clink-arg=-mllvm -Clink-arg=--stack-size-section "
            "-Clink-arg=-Wl,--compress-debug-sections=zstd -Clink-arg=-Wl,-gz=zlib "
            "-Clink-arg=-z -Clink-arg=stack-size=0x200000 "
            "-Clink-arg=-Wl,-dynamic-linker=ld.so.1 "
            "-Clink-arg=-Wl,-dynamic-linker=asan/ld.so.1 "
            "-Clink-arg=-fno-exceptions -Clink-arg=-fsanitize=address -Clink-arg=-g3 -Clink-arg=-stdlib=libc++ "
            "-Clink-arg=-lzircon -Clink-arg=foo.o -Clink-arg=libfdio.so "
            "-Clink-arg=-O0 -Clink-arg=-O1 -Clink-arg=-O3 -Clink-arg=-Wl,-O2 "
            "-Clink-arg=build/config/profile/llvm_profile_counter_bias.ld "
            "-Clink-arg=--sysroot=/sys "
            "-Clink-arg=--build-id=md5 main.rs"
        )
        expected_bin = (
            "--crate-type=bin",
            "-Clink-arg=--build-id=md5",
            "-Clink-arg=--compress-debug-sections=zlib",
            "-Clink-arg=--fatal-warnings",
            "-Clink-arg=--gc-sections",
            "-Clink-arg=--icf=all",
            "-Clink-arg=--mllvm=--stack-size-section",
            "-Clink-arg=-O2",
            "-Clink-arg=-Tbuild/config/profile/llvm_profile_counter_bias.ld",
            "-Clink-arg=-dynamic-linker=asan/ld.so.1",
            "-Clink-arg=-zstack-size=0x200000",
            "-Clink-arg=<CLANG_RT:asan>",
            "main.rs",
            "rustc",
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(cmd_bin, mock_normalizer),
            expected_bin,
        )

    def test_clang_rt_and_sanitizer_link_arg_parity(self) -> None:
        mock_normalizer = MockPathNormalizer()
        # GN explicit libclang_rt.asan.{so,a} matches Bazel -fsanitize=address
        # (including paired -fsanitize=leak / -fsanitize=undefined).
        gn_asan = (
            "rustc --crate-type=bin "
            "-Clink-arg=../../prebuilt/clang/lib/libclang_rt.asan.a "
            "-Clink-arg=../../prebuilt/clang/lib/libclang_rt.asan_cxx.a main.rs"
        )
        bazel_asan = (
            "rustc --crate-type=bin "
            "-Clink-arg=-fsanitize=address -Clink-arg=-fsanitize=leak main.rs"
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(gn_asan, mock_normalizer),
            normalize_rustc_args.normalize_rustc_cmd(
                bazel_asan, mock_normalizer
            ),
        )
        self.assertIn(
            "-Clink-arg=<CLANG_RT:asan>",
            normalize_rustc_args.normalize_rustc_cmd(
                bazel_asan, mock_normalizer
            ),
        )

        # Dropping -fsanitize=address in Bazel (or leaking standalone
        # -fsanitize=leak / -fno-sanitize=address) must NOT be silently hidden.
        self.assertNotEqual(
            normalize_rustc_args.normalize_rustc_cmd(gn_asan, mock_normalizer),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin main.rs", mock_normalizer
            ),
        )
        self.assertIn(
            "-Clink-arg=-fsanitize=leak",
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-fsanitize=leak main.rs",
                mock_normalizer,
            ),
        )
        self.assertIn(
            "-Clink-arg=-fno-sanitize=address",
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-fno-sanitize=address main.rs",
                mock_normalizer,
            ),
        )
        # GN libclang_rt.profile.a matches Bazel -fprofile-generate (and =<dir>).
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=prebuilt/libclang_rt.profile.a main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-fprofile-generate main.rs",
                mock_normalizer,
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=prebuilt/libclang_rt.profile.a main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-fprofile-generate=/tmp/pgo main.rs",
                mock_normalizer,
            ),
        )
        # Comma-separated -fsanitize=address,undefined matches libclang_rt.asan.a.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(gn_asan, mock_normalizer),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-fsanitize=address,undefined main.rs",
                mock_normalizer,
            ),
        )
        # Host ubsan and asan-ubsan absorb -fno-sanitize=vptr from cc_toolchain;
        # Fuchsia, plain host asan, or non-UBSan invocations keep it visible.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-linux-gnu --crate-type=bin "
                "-Clink-arg=-fsanitize=undefined -Clink-arg=-fno-sanitize=vptr main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-linux-gnu --crate-type=bin "
                "-Clink-arg=prebuilt/libclang_rt.ubsan_standalone.a main.rs",
                mock_normalizer,
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-linux-gnu --crate-type=bin "
                "-Clink-arg=-fsanitize=address -Clink-arg=-fsanitize=undefined "
                "-Clink-arg=-fno-sanitize=vptr main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-linux-gnu --crate-type=bin "
                "-Clink-arg=prebuilt/libclang_rt.asan.a main.rs",
                mock_normalizer,
            ),
        )
        self.assertIn(
            "-Clink-arg=-fno-sanitize=vptr",
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-fuchsia --crate-type=bin "
                "-Clink-arg=-fsanitize=undefined -Clink-arg=-fno-sanitize=vptr main.rs",
                mock_normalizer,
            ),
        )
        self.assertIn(
            "-Clink-arg=-fno-sanitize=vptr",
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-linux-gnu --crate-type=bin "
                "-Clink-arg=-fsanitize=address -Clink-arg=-fno-sanitize=vptr main.rs",
                mock_normalizer,
            ),
        )
        self.assertIn(
            "-Clink-arg=-fno-sanitize=vptr",
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-linux-gnu --crate-type=bin "
                "-Clink-arg=-fno-sanitize=vptr main.rs",
                mock_normalizer,
            ),
        )
        # Flag tokens whose value path basename starts with libclang_rt.asan*
        # must not mimic ASan runtime presence and suppress leak/ubsan/vptr.
        dynamic_list_with_leak = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --target=x86_64-unknown-linux-gnu --crate-type=bin "
            "-Clink-arg=--dynamic-list=prebuilt/libclang_rt.asan.a.syms "
            "-Clink-arg=-fsanitize=leak -Clink-arg=-fsanitize=undefined main.rs",
            mock_normalizer,
        )
        self.assertIn("-Clink-arg=-fsanitize=leak", dynamic_list_with_leak)
        self.assertIn("-Clink-arg=<CLANG_RT:ubsan>", dynamic_list_with_leak)

        # sancov link flag is absorbed only when paired with ASan/HWASan/UBSan;
        # standalone sancov links libclang_rt.ubsan_standalone and stays visible.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-fsanitize=address "
                "-Clink-arg=-fsanitize-coverage=trace-pc-guard main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "-Clink-arg=<CLANG_RT:asan>",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-fsanitize=undefined "
                "-Clink-arg=-fsanitize-coverage=trace-pc-guard main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "-Clink-arg=<CLANG_RT:ubsan>",
                "main.rs",
                "rustc",
            ),
        )
        self.assertIn(
            "-Clink-arg=-fsanitize-coverage=trace-pc-guard",
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-fsanitize-coverage=trace-pc-guard main.rs",
                mock_normalizer,
            ),
        )
        # Coverage instrumentation driver link flags are absorbed only when
        # -Cinstrument-coverage is active (including excluding =0 alias).
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Cinstrument-coverage=yes "
                "-Clink-arg=-fprofile-instr-generate -Clink-arg=-fcoverage-mapping main.rs",
                mock_normalizer,
            ),
            ("--crate-type=bin", "-Cinstrument-coverage", "main.rs", "rustc"),
        )
        no_cov = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --crate-type=bin "
            "-Clink-arg=-fprofile-instr-generate -Clink-arg=-fcoverage-mapping main.rs",
            mock_normalizer,
        )
        self.assertIn("-Clink-arg=-fprofile-instr-generate", no_cov)
        self.assertIn("-Clink-arg=-fcoverage-mapping", no_cov)
        for disable_flag in (
            "-Cinstrument-coverage=no",
            "-Cinstrument-coverage=0",
        ):
            disabled_cov = normalize_rustc_args.normalize_rustc_cmd(
                f"rustc --crate-type=bin -Cinstrument-coverage {disable_flag} "
                "-Clink-arg=-fprofile-instr-generate -Clink-arg=-fcoverage-mapping main.rs",
                mock_normalizer,
            )
            self.assertIn("-Clink-arg=-fprofile-instr-generate", disabled_cov)
            self.assertIn("-Clink-arg=-fcoverage-mapping", disabled_cov)

        # ThinLTO-clang link flags injected on non-LTO Rust targets (e.g.
        # size_thinlto_clang mode) remain absorbed, while -fprofile-use= stays visible.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Copt-level=s "
                "-Clink-arg=-flto=thin -Clink-arg=-ffat-lto-objects main.rs",
                mock_normalizer,
            ),
            ("--crate-type=bin", "-Copt-level=s", "main.rs", "rustc"),
        )
        pgo_link = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --crate-type=bin -Clink-arg=-fprofile-use=pgo.profdata main.rs",
            mock_normalizer,
        )
        self.assertIn("-Clink-arg=-fprofile-use=pgo.profdata", pgo_link)

        # Target-conditional -pie handling: dropped on Fuchsia, preserved (last-wins) on host
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-fuchsia --crate-type=bin -Clink-arg=-pie main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "--target=x86_64-unknown-fuchsia",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-linux-gnu --crate-type=bin -Clink-arg=-no-pie -Clink-arg=-pie main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "--target=x86_64-unknown-linux-gnu",
                "-Clink-arg=-pie",
                "main.rs",
                "rustc",
            ),
        )
        # -llink-arg= canonicalizes identically to -Clink-arg= and participates in last-wins ordering.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,--defsym=foo=1 main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -llink-arg=-Wl,--defsym=foo=1 main.rs",
                mock_normalizer,
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Bsymbolic -llink-arg=-Bno-symbolic main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "-Clink-arg=-Bno-symbolic",
                "main.rs",
                "rustc",
            ),
        )

    def test_linker_script_and_section_address_normalization(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            fuchsia_dir.mkdir(parents=True)
            build_dir.mkdir(parents=True)
            (fuchsia_dir / ".jiri_manifest").write_text("")
            topdir_cfg = fuchsia_dir / "build/bazel/config/bazel_top_dir"
            topdir_cfg.parent.mkdir(parents=True, exist_ok=True)
            topdir_cfg.write_text("gen/build/bazel\n")

            gn_norm = path_normalizer.GnPathNormalizer(fuchsia_dir, build_dir)
            bazel_norm = path_normalizer.BazelPathNormalizer(
                build_utils.BazelPaths(fuchsia_dir, build_dir)
            )

            gn_cmd = (
                "rustc --crate-type=cdylib "
                "-Clink-arg=-Wl,--version-script,../../src/exports.ld "
                "-Clink-arg=-T=../../src/link.ld "
                "-Clink-arg=-Wl,-Ttext=0x1000 "
                "../../src/lib.rs"
            )
            bazel_cmd = (
                "rustc --crate-type=cdylib "
                "-Clink-arg=-Wl,--version-script,src/exports.ld "
                "-Clink-arg=-Wl,-T,src/link.ld "
                "-Clink-arg=-Wl,-Ttext=0x1000 "
                "src/lib.rs"
            )
            expected = (
                "--crate-type=cdylib",
                "-Clink-arg=--version-script={SOURCE_ROOT}/src/exports.ld",
                "-Clink-arg=-Ttext=0x1000",
                "-Clink-arg=-T{SOURCE_ROOT}/src/link.ld",
                "rustc",
                "{SOURCE_ROOT}/src/lib.rs",
            )
            self.assertSequenceEqual(
                normalize_rustc_args.normalize_rustc_cmd(gn_cmd, gn_norm),
                expected,
            )
            self.assertSequenceEqual(
                normalize_rustc_args.normalize_rustc_cmd(bazel_cmd, bazel_norm),
                expected,
            )

    def test_prefix_remapping_with_normalizer(self) -> None:
        mock_normalizer = MockPathNormalizer()
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "nested" / "default"
            fuchsia_dir.mkdir(parents=True)
            build_dir.mkdir(parents=True)
            (fuchsia_dir / ".jiri_manifest").write_text("")
            build_utils.BazelPaths.write_topdir_config_for_test(
                fuchsia_dir, "gen/build/bazel"
            )

            default_build_dir = fuchsia_dir / "out" / "default"
            default_build_dir.mkdir(parents=True)
            gn_default_norm = path_normalizer.GnPathNormalizer(
                fuchsia_dir, default_build_dir
            )
            gn_norm = path_normalizer.GnPathNormalizer(fuchsia_dir, build_dir)
            bazel_norm = path_normalizer.BazelPathNormalizer(
                build_utils.BazelPaths(fuchsia_dir, build_dir)
            )

            self.assertEqual(
                normalize_rustc_args.normalize_rustc_arg(
                    "--remap-path-prefix=.=../../..", normalizer=gn_norm
                ),
                "--remap-path-prefix={BUILD_DIR}={SOURCE_ROOT}",
            )
            self.assertEqual(
                normalize_rustc_args.normalize_rustc_arg(
                    "--remap-path-prefix==../..", normalizer=gn_default_norm
                ),
                "--remap-path-prefix=={SOURCE_ROOT}",
            )
            self.assertEqual(
                normalize_rustc_args.normalize_rustc_arg(
                    "--remap-path-prefix==../../..", normalizer=gn_norm
                ),
                "--remap-path-prefix=={SOURCE_ROOT}",
            )
            self.assertEqual(
                normalize_rustc_args.normalize_rustc_arg(
                    "--remap-path-scope=macro,debuginfo,coverage,object",
                    normalizer=gn_norm,
                ),
                "--remap-path-scope=macro,debuginfo,coverage,object",
            )
            self.assertEqual(
                normalize_rustc_args.normalize_rustc_arg(
                    f"--remap-path-prefix={fuchsia_dir}=../../..",
                    normalizer=gn_norm,
                ),
                "--remap-path-prefix={SOURCE_ROOT}={SOURCE_ROOT}",
            )
            self.assertEqual(
                normalize_rustc_args.normalize_rustc_arg(
                    f"--remap-path-prefix={fuchsia_dir}/sub=../../..",
                    normalizer=gn_norm,
                ),
                "--remap-path-prefix={SOURCE_ROOT}/sub={SOURCE_ROOT}",
            )
            self.assertEqual(
                normalize_rustc_args.normalize_rustc_arg(
                    "--remap-path-scope=macro,debuginfo,coverage,object",
                    normalizer=gn_norm,
                ),
                "--remap-path-scope=macro,debuginfo,coverage,object",
            )
            self.assertEqual(
                normalize_rustc_args.normalize_rustc_arg(
                    "--remap-path-scope=macro,debuginfo,coverage,object",
                    normalizer=mock_normalizer,
                ),
                "--remap-path-scope=macro,debuginfo,coverage,object",
            )

            # BazelPathNormalizer strips canonical remap flags while keeping
            # -Zremap-cwd-prefix=. and non-canonical overrides.
            bazel_cmd = (
                "rustc -Zremap-cwd-prefix=. "
                "--remap-path-prefix =../.. "
                "--remap-path-prefix=.=. "
                "--remap-path-prefix=../=../ "
                "--remap-path-prefix=bazel-out/=bazel-out/ "
                "--remap-path-prefix=external/=external/ "
                "--remap-path-prefix=fuchsia_build_generated/=fuchsia_build_generated/ "
                "--remap-path-prefix=${output_base}=. "
                "--remap-path-prefix=${pwd}=. "
                "--remap-path-prefix=${exec_root}=. "
                "--remap-path-scope debuginfo "
                "--remap-path-prefix=foo=bar"
            )
            self.assertSequenceEqual(
                normalize_rustc_args.normalize_rustc_cmd(bazel_cmd, bazel_norm),
                (
                    "--remap-path-scope=debuginfo",
                    "--remap-path-prefix={SOURCE_ROOT}/foo={SOURCE_ROOT}/bar",
                    "-Zremap-cwd-prefix=.",
                    "rustc",
                ),
            )

            # Includes dynamic nested relpath (`=../../../..`) to verify non-2-level build dirs
            nested_build_dir = fuchsia_dir / "out" / "a" / "b" / "c"
            nested_build_dir.mkdir(parents=True)
            nested_bazel_norm = path_normalizer.BazelPathNormalizer(
                build_utils.BazelPaths(fuchsia_dir, nested_build_dir)
            )
            cmd_bazel = (
                "rustc -Zremap-cwd-prefix=. "
                "--remap-path-scope debuginfo "
                "--remap-path-prefix==../../../.. "
                "--remap-path-prefix=.=. "
                "--remap-path-prefix=../=../ "
                "--remap-path-prefix=bazel-out/=bazel-out/ "
                "--remap-path-prefix=external/=external/ "
                "--remap-path-prefix=fuchsia_build_generated/=fuchsia_build_generated/ "
                "--remap-path-prefix=/custom=/other "
                "--remap-path-prefix=/first=/second "
                "src/main.rs"
            )
            self.assertSequenceEqual(
                normalize_rustc_args.normalize_rustc_cmd(
                    cmd_bazel, normalizer=nested_bazel_norm
                ),
                (
                    "--remap-path-scope=debuginfo",
                    "--remap-path-prefix=/custom=/other",
                    "--remap-path-prefix=/first=/second",
                    "-Zremap-cwd-prefix=.",
                    "rustc",
                    "{SOURCE_ROOT}/src/main.rs",
                ),
            )
            # Standard 2-level build dir still drops legacy canonical entries cleanly
            self.assertEqual(
                normalize_rustc_args.normalize_rustc_arg(
                    "--remap-path-prefix==../..", normalizer=bazel_norm
                ),
                "",
            )

    def test_remap_cwd_prefix_force_warn_barrier_and_fuchsia_pie_override(
        self,
    ) -> None:
        mock_normalizer = MockPathNormalizer()

        # -Cremap-cwd-prefix takes a path, not a boolean.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Cremap-cwd-prefix=. main.rs",
                mock_normalizer,
            ),
            ("-Cremap-cwd-prefix=.", "main.rs", "rustc"),
        )

        # --force-warn=<group> acts as a lint-group barrier like -W<group>.
        self.assertNotEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Aunused_results --force-warn=unused main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --force-warn=unused -Aunused_results main.rs",
                mock_normalizer,
            ),
        )

        # Right-to-left --remap-path-prefix= deduplication preserves rustc's
        # reverse-scan precedence when later rules override or repeat FROM keys.
        remap_two_flags = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --remap-path-prefix=/d=/FIRST --remap-path-prefix=/d/sub=/SECOND main.rs",
            mock_normalizer,
        )
        remap_three_flags = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --remap-path-prefix=/d=/FIRST --remap-path-prefix=/d/sub=/SECOND "
            "--remap-path-prefix=/d=/FIRST main.rs",
            mock_normalizer,
        )
        self.assertSequenceEqual(
            remap_three_flags,
            (
                "--remap-path-prefix=/d/sub=/SECOND",
                "--remap-path-prefix=/d=/FIRST",
                "main.rs",
                "rustc",
            ),
        )
        remap_diff = flags_differences.FlagsDifferences.new_from_lists(
            remap_two_flags, remap_three_flags, is_rust=True
        )
        self.assertTrue(remap_diff.has_differences)
        self.assertEqual(len(remap_diff.order_differences), 1)
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --remap-path-prefix=/d=/FIRST --remap-path-prefix=/d/sub=/SECOND "
                "--remap-path-prefix=/d=/THIRD main.rs",
                mock_normalizer,
            ),
            (
                "--remap-path-prefix=/d/sub=/SECOND",
                "--remap-path-prefix=/d=/THIRD",
                "main.rs",
                "rustc",
            ),
        )

        # Fuchsia PIE deduplication resolves last-wins before filtering implicit -pie.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-fuchsia --crate-type=bin "
                "-Clink-arg=--no-pie -Clink-arg=-pie main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "--target=x86_64-unknown-fuchsia",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-fuchsia --crate-type=bin "
                "-Clink-arg=-pie -Clink-arg=--no-pie main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "--target=x86_64-unknown-fuchsia",
                "-Clink-arg=-no-pie",
                "main.rs",
                "rustc",
            ),
        )
        # `--pie` (lld primary spelling) canonicalizes to `-pie` on both
        # Fuchsia (implicit PIE dropped) and host targets (participates in last-wins).
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-fuchsia --crate-type=bin "
                "-Clink-arg=-Wl,--pie main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "--target=x86_64-unknown-fuchsia",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-fuchsia --crate-type=bin "
                "-Clink-arg=-Wl,--pie -Clink-arg=-Wl,--no-pie main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "--target=x86_64-unknown-fuchsia",
                "-Clink-arg=-no-pie",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-fuchsia --crate-type=bin "
                "-Clink-arg=--no-pie -Clink-arg=-Wl,--pie main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "--target=x86_64-unknown-fuchsia",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-linux-gnu --crate-type=bin "
                "-Clink-arg=-no-pie -Clink-arg=-Wl,--pie main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "--target=x86_64-unknown-linux-gnu",
                "-Clink-arg=-pie",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --target=x86_64-unknown-linux-gnu --crate-type=bin "
                "-Clink-arg=-Wl,--pie -Clink-arg=-no-pie main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "--target=x86_64-unknown-linux-gnu",
                "-Clink-arg=-no-pie",
                "main.rs",
                "rustc",
            ),
        )

    def test_cap_lints_first_wins_and_non_repeatable_long_opts(self) -> None:
        mock_normalizer = MockPathNormalizer()
        # --cap-lints follows rustc's first-wins semantics.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --cap-lints=allow --cap-lints deny main.rs",
                mock_normalizer,
            ),
            ("--cap-lints=allow", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --cap-lints=deny --cap-lints=allow main.rs",
                mock_normalizer,
            ),
            ("--cap-lints=deny", "main.rs", "rustc"),
        )
        # Non-repeatable long options preserve duplicates so invalid invocations surface.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --edition=2021 --edition 2024 --color=auto --color=never main.rs",
                mock_normalizer,
            ),
            (
                "--color=auto",
                "--color=never",
                "--edition=2021",
                "--edition=2024",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --edition=2021 --edition=2021 main.rs",
                mock_normalizer,
            ),
            ("--edition=2021", "--edition=2021", "main.rs", "rustc"),
        )

    def test_linker_framework_rpath_link_and_toggle_last_wins(self) -> None:
        mock_normalizer = MockPathNormalizer()
        self.assertNotEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-framework -Clink-arg=CoreFoundation main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-framework -Clink-arg=Security main.rs",
                mock_normalizer,
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin "
                "-Clink-arg=-framework -Clink-arg=CoreFoundation "
                "-Clink-arg=-Wl,-rpath-link,bazel-out/k8-opt/bin/foo "
                "-Clink-arg=--rpath-link=custom/dir "
                "-Clink-arg=--dependency-file -Clink-arg=out/dep.d "
                "-Clink-arg=-Wl,--gc-sections,--no-gc-sections "
                "-Clink-arg=-Wl,--fatal-warnings,--no-fatal-warnings "
                "-Clink-arg=-Wl,--icf=all,--icf=safe "
                "-Clink-arg=-Wl,-plugin-opt=O2 "
                "-Clink-arg=-Wl,--version-script=foo.so.ver "
                "-Clink-arg=foo.so.ld "
                "-Clink-arg=-Tfoo.so.ld "
                "-Clink-arg=libfoo.so.1 "
                "main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "-Clink-arg=--icf=safe",
                "-Clink-arg=--no-fatal-warnings",
                "-Clink-arg=--no-gc-sections",
                "-Clink-arg=--plugin-opt=O2",
                "-Clink-arg=--version-script=foo.so.ver",
                "-Clink-arg=-Tfoo.so.ld",
                "-Clink-arg=-framework=CoreFoundation",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,-plugin-opt,O2 main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,-plugin-opt=O2 main.rs",
                mock_normalizer,
            ),
        )

    def test_boolean_codegen_debug_lib_search_backtrace_and_test_flag(
        self,
    ) -> None:
        mock_normalizer = MockPathNormalizer()
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Cforce-unwind-tables=yes -Clink-dead-code=y -Crpath=false "
                "-g -Cdebuginfo=0 main.rs",
                mock_normalizer,
            ),
            (
                "-Cdebuginfo=0",
                "-Cforce-unwind-tables",
                "-Clink-dead-code",
                "-Crpath=no",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Cdebuginfo=0 -g main.rs",
                mock_normalizer,
            ),
            ("-Cdebuginfo=2", "main.rs", "rustc"),
        )
        # Env vars resolve with last-wins semantics across repeated keys.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "RUST_BACKTRACE=0 RUST_BACKTRACE=1 rustc main.rs",
                mock_normalizer,
            ),
            ("RUST_BACKTRACE=1", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "RUST_BACKTRACE=1 RUST_BACKTRACE=0 rustc main.rs",
                mock_normalizer,
            ),
            ("RUST_BACKTRACE=0", "main.rs", "rustc"),
        )
        # --test makes an rlib invocation linkable.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=rlib --test -Clink-arg=-Wl,--icf=all main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=rlib",
                "--test",
                "-Clink-arg=--icf=all",
                "main.rs",
                "rustc",
            ),
        )

        # -L [KIND=]PATH normalizes PATH only, not KIND=PATH as a path.
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            fuchsia_dir.mkdir(parents=True)
            build_dir.mkdir(parents=True)
            (fuchsia_dir / ".jiri_manifest").write_text("")
            build_utils.BazelPaths.write_topdir_config_for_test(
                fuchsia_dir, "gen/build/bazel\n"
            )
            bazel_norm = path_normalizer.BazelPathNormalizer(
                build_utils.BazelPaths(fuchsia_dir, build_dir)
            )
            self.assertSequenceEqual(
                normalize_rustc_args.normalize_rustc_cmd(
                    "rustc -L all=third_party/rust -L crate=src/crates "
                    "-Lframework=mac/fw -Lnative=bazel-out/k8-opt/bin src/main.rs",
                    bazel_norm,
                ),
                (
                    "-Lcrate={SOURCE_ROOT}/src/crates",
                    "-Lframework={SOURCE_ROOT}/mac/fw",
                    "-Lnative={SOURCE_ROOT}/third_party/rust",
                    "rustc",
                    "{SOURCE_ROOT}/src/main.rs",
                ),
            )

    def test_native_lib_kind_allowlist_and_llink_arg(self) -> None:
        mock_normalizer = MockPathNormalizer()

        # Unmodified native library flags (single-token and two-token) are ignored.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -l zircon -lfdio -ldylib=trace-engine "
                "-ldylib=vfs-2031768991 -lstatic=sync -lstatic=foo:foo_renamed "
                "-lframework=CoreFoundation main.rs",
                mock_normalizer,
            ),
            ("main.rs", "rustc"),
        )

        # Link modifiers, raw-dylib, and malformed `-l -Dwarnings` stay visible.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -lstatic:+whole-archive=reg -l static:-bundle=helper "
                "-ldylib:+as-needed=opt -llink-arg:-verbatim=foo.lib "
                "-lraw-dylib=kernel32 main.rs",
                mock_normalizer,
            ),
            (
                "-ldylib:+as-needed=opt",
                "-llink-arg:-verbatim=foo.lib",
                "-lraw-dylib=kernel32",
                "-lstatic:+whole-archive=reg",
                "-lstatic:-bundle=helper",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -l -Dwarnings main.rs",
                mock_normalizer,
            ),
            ("-l-Dwarnings", "main.rs", "rustc"),
        )
        self.assertEqual(
            flags_differences.categorize_rust_flag(
                "-lstatic:+whole-archive=reg"
            ),
            "Linker Options",
        )

        # -llink-arg= and -llink-arg:+verbatim= unwrap -Wl,, join two-token flags,
        # drop driver plumbing, canonicalize linker scripts, and resolve toggles.
        cmd_l_link = (
            "rustc --crate-type=bin "
            "-llink-arg=-Wl,--defsym=foo=0x10 "
            "-l link-arg=-z -llink-arg=defs "
            "-llink-arg=-lzircon "
            "-llink-arg=-L/out/lib "
            "-llink-arg:+verbatim=scripts/custom.ld "
            "-llink-arg=-Bsymbolic -llink-arg=-Bno-symbolic "
            "main.rs"
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                cmd_l_link, mock_normalizer
            ),
            (
                "--crate-type=bin",
                "-Clink-arg=--defsym=foo=0x10",
                "-Clink-arg=-Bno-symbolic",
                "-Clink-arg=-Tscripts/custom.ld",
                "-Clink-arg=-zdefs",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -llink-arg=-Bsymbolic -Clink-arg=-Bno-symbolic main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "-Clink-arg=-Bno-symbolic",
                "main.rs",
                "rustc",
            ),
        )

        # rustc records -llink-arg= in .rlib metadata (unlike -Clink-arg=), so
        # -llink-arg= remains preserved on rlibs while -Clink-arg= is dropped.
        rlib_l_link = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --crate-type=rlib -llink-arg=--defsym=foo=1 main.rs",
            mock_normalizer,
        )
        rlib_c_link = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --crate-type=rlib -Clink-arg=--defsym=foo=1 main.rs",
            mock_normalizer,
        )
        self.assertSequenceEqual(
            rlib_l_link,
            (
                "--crate-type=rlib",
                "-Clink-arg=--defsym=foo=1",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            rlib_c_link,
            ("--crate-type=rlib", "main.rs", "rustc"),
        )
        self.assertNotEqual(rlib_l_link, rlib_c_link)

    def test_two_token_semantic_linker_flags_xlinker_and_multi_value_codegen(
        self,
    ) -> None:
        mock_normalizer = MockPathNormalizer()

        # Two-token vs '=' forms match for semantic linker options, while
        # distinct operands stay distinct.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin "
                "-Clink-arg=-e -Clink-arg=_old -Clink-arg=-entry=_start "
                "-Clink-arg=-Wl,-u,sym1 -Clink-arg=-u -Clink-arg=sym2 "
                "-Clink-arg=-Wl,--defsym,foo=1 "
                "-Clink-arg=-Xlinker -Clink-arg=--wrap -Clink-arg=-Xlinker -Clink-arg=malloc "
                "-Clink-arg=--wrap -Clink-arg=free "
                "-Clink-arg=--image-base -Clink-arg=0x100000 "
                "-Clink-arg=-image-base=0x200000 "
                "-Clink-arg=-Ttext -Clink-arg=0x1000 "
                "main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin "
                "-Clink-arg=--entry=_start "
                "-Clink-arg=--undefined=sym1 -Clink-arg=--undefined=sym2 "
                "-Clink-arg=--defsym=foo=1 "
                "-Clink-arg=--wrap=malloc -Clink-arg=--wrap=free "
                "-Clink-arg=--image-base=0x200000 "
                "-Clink-arg=-Ttext=0x1000 "
                "main.rs",
                mock_normalizer,
            ),
        )
        self.assertNotEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,--defsym,foo=1 main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,--defsym,bar=2 main.rs",
                mock_normalizer,
            ),
        )
        self.assertNotEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-e -Clink-arg=_start main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-e -Clink-arg=_alt main.rs",
                mock_normalizer,
            ),
        )

        # Single-dash '-export-dynamic' / '-eh-frame-hdr' must not be misparsed as '-e<val>'.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-export-dynamic -Clink-arg=--eh-frame-hdr main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "-Clink-arg=--eh-frame-hdr",
                "-Clink-arg=--export-dynamic",
                "main.rs",
                "rustc",
            ),
        )

        # --retain-symbols-file path normalization & last-wins.
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            fuchsia_dir.mkdir(parents=True)
            build_dir.mkdir(parents=True)
            (fuchsia_dir / ".jiri_manifest").write_text("")
            build_utils.BazelPaths.write_topdir_config_for_test(
                fuchsia_dir, "gen/build/bazel"
            )
            gn_norm = path_normalizer.GnPathNormalizer(fuchsia_dir, build_dir)
            bazel_norm = path_normalizer.BazelPathNormalizer(
                build_utils.BazelPaths(fuchsia_dir, build_dir)
            )
            gn_syms = normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=cdylib "
                "-Clink-arg=--retain-symbols-file -Clink-arg=../../src/drop.syms "
                "-Clink-arg=-Wl,--retain-symbols-file,../../src/keep.syms "
                "../../src/lib.rs",
                gn_norm,
            )
            bazel_syms = normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=cdylib "
                "-Clink-arg=--retain-symbols-file=src/keep.syms "
                "src/lib.rs",
                bazel_norm,
            )
            self.assertSequenceEqual(gn_syms, bazel_syms)
            self.assertIn(
                "-Clink-arg=--retain-symbols-file={SOURCE_ROOT}/src/keep.syms",
                gn_syms,
            )

        # Multi-value -C options resolve +/- feature toggles per key (matching
        # comma-separated and repeated forms) and accumulate other multi-value keys.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc "
                "-Clinker-features=+lld -Clinker-features=-lld "
                "-Cremark=foo -Cremark=bar "
                "-Cunsafe-allow-abi-mismatch=sanitizer "
                "-Cunsafe-allow-abi-mismatch=target-feature "
                "main.rs",
                mock_normalizer,
            ),
            (
                "-Clinker-features=-lld",
                "-Cremark=bar",
                "-Cremark=foo",
                "-Cunsafe-allow-abi-mismatch=sanitizer",
                "-Cunsafe-allow-abi-mismatch=target-feature",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc "
                "-Clinker-features=+lld,-lld "
                "-Cremark=foo -Cremark=bar "
                "-Cunsafe-allow-abi-mismatch=sanitizer,target-feature "
                "main.rs",
                mock_normalizer,
            ),
            (
                "-Clinker-features=-lld",
                "-Cremark=bar",
                "-Cremark=foo",
                "-Cunsafe-allow-abi-mismatch=sanitizer",
                "-Cunsafe-allow-abi-mismatch=target-feature",
                "main.rs",
                "rustc",
            ),
        )
        self.assertNotEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Clinker-features=+lld -Clinker-features=-lld main.rs",
                mock_normalizer,
            ),
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc -Clinker-features=-lld -Clinker-features=+lld main.rs",
                mock_normalizer,
            ),
        )

        # Additional built-in rustc lint groups preserve positional order.
        for group, member in (
            ("deprecated_safe", "deprecated_safe_2024"),
            ("edition_future_compatibility", "unmarked_unchecked_type_aliases"),
            ("keyword_idents", "keyword_idents_2024"),
            (
                "unknown_or_malformed_diagnostic_attributes",
                "unknown_diagnostic_attributes",
            ),
        ):
            self.assertNotEqual(
                normalize_rustc_args.normalize_rustc_cmd(
                    f"rustc -A{member} -W{group} main.rs",
                    mock_normalizer,
                ),
                normalize_rustc_args.normalize_rustc_cmd(
                    f"rustc -W{group} -A{member} main.rs",
                    mock_normalizer,
                ),
                msg=group,
            )

    def test_linker_shared_opt_level_and_as_needed_semantics(self) -> None:
        mock_normalizer = MockPathNormalizer()

        # `-shared` is only dropped for shared-object crate types; a stray
        # `-shared` on a binary link must remain visible.
        self.assertIn(
            "-Clink-arg=-shared",
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-shared main.rs",
                mock_normalizer,
            ),
        )
        for shared_crate_type in ("cdylib", "dylib", "proc-macro"):
            self.assertNotIn(
                "-Clink-arg=-shared",
                normalize_rustc_args.normalize_rustc_cmd(
                    f"rustc --crate-type={shared_crate_type} -Clink-arg=-shared lib.rs",
                    mock_normalizer,
                ),
                msg=shared_crate_type,
            )

        # Bare Clang driver `-O{0,1,3,s,z,g}` flags are dropped before `-Wl,`
        # splitting, while explicit `-Wl,-O{0,1,2,3}` linker flags are preserved
        # with last-wins resolution.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-O3 -Clink-arg=-Os -Clink-arg=-Oz -Clink-arg=-Og main.rs",
                mock_normalizer,
            ),
            ("--crate-type=bin", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,-O3 main.rs",
                mock_normalizer,
            ),
            ("--crate-type=bin", "-Clink-arg=-O3", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,-O3 -Clink-arg=-Wl,-O0 main.rs",
                mock_normalizer,
            ),
            ("--crate-type=bin", "-Clink-arg=-O0", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,-O0 -Clink-arg=-Wl,-O3 main.rs",
                mock_normalizer,
            ),
            ("--crate-type=bin", "-Clink-arg=-O3", "main.rs", "rustc"),
        )

        # Direct ld.lld invocations preserve bare -O{0,1,2,3} linker flags,
        # whereas Clang-driver links drop bare driver -O{0,1,2,3} so -O2 does
        # not clobber an earlier -Wl,-O{0,3}.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clinker=prebuilt/ld.lld -Clink-arg=-O2 -Clink-arg=-O0 main.rs",
                mock_normalizer,
            ),
            ("--crate-type=bin", "-Clink-arg=-O0", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clinker=prebuilt/ld.lld -Clink-arg=-O1 main.rs",
                mock_normalizer,
            ),
            ("--crate-type=bin", "-Clink-arg=-O1", "main.rs", "rustc"),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clinker=prebuilt/clang++ -Clink-arg=-Wl,-O3 -Clink-arg=-O2 main.rs",
                mock_normalizer,
            ),
            ("--crate-type=bin", "-Clink-arg=-O3", "main.rs", "rustc"),
        )
        # When -Clinker= is omitted, Fuchsia GnPathNormalizer assumes direct lld
        # (keeping bare -O2), whereas host GnPathNormalizer and BazelPathNormalizer
        # assume a C++ driver (dropping bare -O2 while keeping -Wl,-O2).
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            fuchsia_dir.mkdir(parents=True)
            build_dir.mkdir(parents=True)
            (fuchsia_dir / ".jiri_manifest").write_text("")
            build_utils.BazelPaths.write_topdir_config_for_test(
                fuchsia_dir, "gen/build/bazel\n"
            )
            gn_norm = path_normalizer.GnPathNormalizer(fuchsia_dir, build_dir)
            bazel_norm = path_normalizer.BazelPathNormalizer(
                build_utils.BazelPaths(fuchsia_dir, build_dir)
            )
            self.assertSequenceEqual(
                normalize_rustc_args.normalize_rustc_cmd(
                    "rustc --crate-type=bin --target=x86_64-unknown-fuchsia "
                    "-Clink-arg=-O2 main.rs",
                    gn_norm,
                ),
                (
                    "--crate-type=bin",
                    "--target=x86_64-unknown-fuchsia",
                    "-Clink-arg=-O2",
                    "main.rs",
                    "rustc",
                ),
            )
            self.assertSequenceEqual(
                normalize_rustc_args.normalize_rustc_cmd(
                    "rustc --crate-type=bin --target=x86_64-unknown-linux-gnu "
                    "-Clink-arg=-O2 main.rs",
                    gn_norm,
                ),
                (
                    "--crate-type=bin",
                    "--target=x86_64-unknown-linux-gnu",
                    "main.rs",
                    "rustc",
                ),
            )
            for target in (
                "x86_64-unknown-fuchsia",
                "x86_64-unknown-linux-gnu",
            ):
                self.assertSequenceEqual(
                    normalize_rustc_args.normalize_rustc_cmd(
                        f"rustc --crate-type=bin --target={target} "
                        "-Clink-arg=-O2 main.rs",
                        bazel_norm,
                    ),
                    (
                        "--crate-type=bin",
                        f"--target={target}",
                        "rustc",
                        "{SOURCE_ROOT}/main.rs",
                    ),
                )
                self.assertSequenceEqual(
                    normalize_rustc_args.normalize_rustc_cmd(
                        f"rustc --crate-type=bin --target={target} "
                        "-Clink-arg=-Wl,-O2 main.rs",
                        bazel_norm,
                    ),
                    (
                        "--crate-type=bin",
                        f"--target={target}",
                        "-Clink-arg=-O2",
                        "rustc",
                        "{SOURCE_ROOT}/main.rs",
                    ),
                )

        # --test overrides shared-object crate types so a stray -shared remains
        # visible, and --shared / -Bshareable / --Bshareable normalize like -shared.
        self.assertIn(
            "-Clink-arg=-shared",
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --test --crate-type=cdylib -Clink-arg=-shared lib.rs",
                mock_normalizer,
            ),
        )
        for shared_alias in (
            "-Wl,--shared",
            "-Wl,-Bshareable",
            "-Wl,--Bshareable",
        ):
            self.assertIn(
                "-Clink-arg=-shared",
                normalize_rustc_args.normalize_rustc_cmd(
                    f"rustc --crate-type=bin -Clink-arg={shared_alias} main.rs",
                    mock_normalizer,
                ),
                msg=shared_alias,
            )
            self.assertNotIn(
                "-Clink-arg=-shared",
                normalize_rustc_args.normalize_rustc_cmd(
                    f"rustc --crate-type=cdylib -Clink-arg={shared_alias} lib.rs",
                    mock_normalizer,
                ),
                msg=shared_alias,
            )

        # Adjacent `--as-needed` / `--no-as-needed` toggles without intervening
        # library inputs collapse cleanly, whereas intervening library inputs
        # preserve ordered transitions (including standalone `--push-state` scopes).
        as_then_no = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --crate-type=bin -Clink-arg=-Wl,-as-needed -Clink-arg=-Wl,--no-as-needed main.rs",
            mock_normalizer,
        )
        no_then_as = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --crate-type=bin -Clink-arg=-Wl,-no-as-needed -Clink-arg=-Wl,--as-needed main.rs",
            mock_normalizer,
        )
        self.assertSequenceEqual(
            as_then_no,
            (
                "--crate-type=bin",
                "-Clink-arg=--no-as-needed",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            no_then_as,
            ("--crate-type=bin", "-Clink-arg=--as-needed", "main.rs", "rustc"),
        )
        as_lib_then_no = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --crate-type=bin -Clink-arg=-Wl,--as-needed -Clink-arg=-lfoo "
            "-Clink-arg=-Wl,--no-as-needed main.rs",
            mock_normalizer,
        )
        no_with_lib = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --crate-type=bin -Clink-arg=-Wl,--no-as-needed -Clink-arg=-lfoo main.rs",
            mock_normalizer,
        )
        self.assertNotEqual(as_lib_then_no, no_with_lib)
        self.assertSequenceEqual(
            as_lib_then_no,
            (
                "--crate-type=bin",
                "-Clink-arg=--as-needed",
                "-Clink-arg=--no-as-needed",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,--no-as-needed -Clink-arg=-lfoo "
                "-Clink-arg=-Wl,--as-needed main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "-Clink-arg=--no-as-needed",
                "-Clink-arg=--as-needed",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,--as-needed -Clink-arg=-lfoo "
                "-Clink-arg=-Wl,--as-needed -Clink-arg=-lbar main.rs",
                mock_normalizer,
            ),
            ("--crate-type=bin", "-Clink-arg=--as-needed", "main.rs", "rustc"),
        )
        # Standalone `--push-state`/`--pop-state` scopes wrapping a library
        # (such as fake-clock) match across GN positional .so and Bazel -lfoo.
        bazel_push_no_as_needed = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --crate-type=bin -Clink-arg=-Wl,--push-state,--no-as-needed "
            "-Clink-arg=-lfake_clock -Clink-arg=-Wl,--pop-state main.rs",
            mock_normalizer,
        )
        gn_push_no_as_needed = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --crate-type=bin -Clink-args=--push-state -Clink-args=--no-as-needed "
            "-Clink-arg=obj/libfake_clock.so -Clink-args=--pop-state main.rs",
            mock_normalizer,
        )
        self.assertSequenceEqual(bazel_push_no_as_needed, gn_push_no_as_needed)
        self.assertSequenceEqual(
            bazel_push_no_as_needed,
            (
                "--crate-type=bin",
                "-Clink-arg=--push-state",
                "-Clink-arg=--no-as-needed",
                "-Clink-arg=--pop-state",
                "main.rs",
                "rustc",
            ),
        )
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,--as-needed "
                "-Clink-arg=-Wl,--push-state -Clink-arg=-Wl,--no-as-needed "
                "-Clink-arg=-lfoo -Clink-arg=-Wl,--pop-state main.rs",
                mock_normalizer,
            ),
            (
                "--crate-type=bin",
                "-Clink-arg=--as-needed",
                "-Clink-arg=--push-state",
                "-Clink-arg=--no-as-needed",
                "-Clink-arg=--pop-state",
                "main.rs",
                "rustc",
            ),
        )
        # Empty/no-op `--push-state` scopes with no library input collapse away.
        self.assertSequenceEqual(
            normalize_rustc_args.normalize_rustc_cmd(
                "rustc --crate-type=bin -Clink-arg=-Wl,--push-state "
                "-Clink-arg=-Wl,--as-needed -Clink-arg=-Wl,--pop-state main.rs",
                mock_normalizer,
            ),
            ("--crate-type=bin", "main.rs", "rustc"),
        )

        # static_cpp_standard_library driver flags (-stdlib/-unwindlib/
        # -static-libstdc++/-static-libgcc) normalize identically to GN's
        # expanded lld args.
        gn_static_cpp = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --crate-type=cdylib "
            '"-Clink-args=--push-state -Bstatic -lc++ -Bdynamic -lm --pop-state -l:libunwind.a" '
            "lib.rs",
            mock_normalizer,
        )
        bazel_static_cpp = normalize_rustc_args.normalize_rustc_cmd(
            "rustc --crate-type=cdylib "
            "-Clink-arg=-stdlib=libc++ -Clink-arg=-unwindlib=libunwind "
            "-Clink-arg=-static-libstdc++ -Clink-arg=-static-libgcc lib.rs",
            mock_normalizer,
        )
        self.assertSequenceEqual(gn_static_cpp, bazel_static_cpp)
        self.assertSequenceEqual(
            bazel_static_cpp, ("--crate-type=cdylib", "lib.rs", "rustc")
        )


if __name__ == "__main__":
    unittest.main()
