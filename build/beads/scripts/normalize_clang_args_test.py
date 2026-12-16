# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import pathlib
import tempfile
import unittest

from build.bazel.scripts import build_utils
from build.beads.scripts import normalize_clang_args, path_normalizer


class MockPathNormalizer(path_normalizer.PathNormalizer):
    def normalize_path(self, path: str) -> str:
        if path == "../..":
            return "{SOURCE_ROOT}"
        if path.startswith("../../"):
            return f"{path[6:]}"
        return path


class NormalizeClangArgsTest(unittest.TestCase):
    def test_normalize_c_compile_flags(self) -> None:
        normalizer = MockPathNormalizer()
        cmd = (
            "../../prebuilt/third_party/clang/linux-x64/bin/clang "
            "-MD -MF obj/foo/bar.d "
            "-I../../src/include "
            "-I ../../other/include "
            "-DDEBUG=1 -D_GNU_SOURCE "
            "-fcolor-diagnostics "
            "-c ../../src/foo.c "
            "-o obj/src/foo.o"
        )
        normalized = normalize_clang_args.normalize_clang_cmd(
            cmd, normalizer, action_type=normalize_clang_args.ACTION_C_COMPILE
        )
        self.assertIn("clang", normalized)
        self.assertIn("-Isrc/include", normalized)
        self.assertIn("-Iother/include", normalized)
        self.assertIn("-DDEBUG=1", normalized)
        self.assertIn("-D_GNU_SOURCE", normalized)
        self.assertIn("src/foo.c", normalized)

        # Output/dep/diagnostic flags should be omitted
        self.assertNotIn("-MD", normalized)
        self.assertNotIn("-fcolor-diagnostics", normalized)
        self.assertNotIn("obj/src/foo.o", normalized)

    def test_normalize_cpp_compile_flags(self) -> None:
        normalizer = MockPathNormalizer()
        cmd = (
            "../../prebuilt/third_party/clang/linux-x64/bin/clang++ "
            "-std=c++20 "
            "-Wall -Wextra "
            "-O2 "
            "-isystem ../../prebuilt/include "
            "-c ../../src/main.cc "
            "-o obj/src/main.o"
        )
        normalized = normalize_clang_args.normalize_clang_cmd(
            cmd, normalizer, action_type=normalize_clang_args.ACTION_CPP_COMPILE
        )
        self.assertIn("clang", normalized)
        self.assertIn("-std=c++20", normalized)
        self.assertIn("-Wall", normalized)
        self.assertIn("-Wextra", normalized)
        self.assertIn("-O2", normalized)
        self.assertIn("-isystemprebuilt/include", normalized)
        self.assertIn("src/main.cc", normalized)

    def test_normalize_assemble_flags(self) -> None:
        normalizer = MockPathNormalizer()
        cmd = (
            "../../prebuilt/third_party/clang/linux-x64/bin/clang "
            "-D__ASSEMBLER__ "
            "-I../../src/arch/x64 "
            "-O2 -Wall -fstack-clash-protection "
            "-Wa,--mrelax-relocations=yes "
            "-c ../../src/arch/x64/entry.S "
            "-o obj/src/arch/x64/entry.o"
        )
        normalized = normalize_clang_args.normalize_clang_cmd(
            cmd, normalizer, action_type=normalize_clang_args.ACTION_ASSEMBLE
        )
        self.assertIn("clang", normalized)
        self.assertIn("-D__ASSEMBLER__", normalized)
        self.assertIn("-Isrc/arch/x64", normalized)
        self.assertIn("-Wa,--mrelax-relocations=yes", normalized)
        self.assertIn("src/arch/x64/entry.S", normalized)

        # C/C++-only flags should be omitted for assembly actions
        self.assertNotIn("-O2", normalized)
        self.assertNotIn("-Wall", normalized)
        self.assertNotIn("-fstack-clash-protection", normalized)

    def test_normalize_cpp_link_flags(self) -> None:
        normalizer = MockPathNormalizer()
        cmd = (
            "../../prebuilt/third_party/clang/linux-x64/bin/clang++ "
            "--driver-mode=g++ "
            "-Wl,--Map=out/bin/my_bin.map "
            "-Wl,--color-diagnostics "
            "-Wl,-z,rel "
            "-Wl,--start-group "
            "-L../../prebuilt/lib "
            "-Wl,-L../../other/lib "
            "-L../../src/foo/gen/lib "
            "-Wl,-L../../src/bar/gen/lib "
            "-L{OUTPUT_BASE}/gen/lib "
            "-Lgen "
            "-Lgen/src/zircon/lib/zircon/zircon.x86_64 "
            "-Lx64-shared/gen "
            "-Lx64-shared/gen/src/foo "
            "-Wl,-Lx64-shared/gen/src/bar "
            "-lfoo -lbar "
            "obj/src/foo.o obj/src/bar.pic.o "
            "-o out/bin/my_bin"
        )
        normalized = normalize_clang_args.normalize_clang_cmd(
            cmd, normalizer, action_type=normalize_clang_args.ACTION_CPP_LINK
        )
        self.assertIn("clang", normalized)
        self.assertIn("-Lprebuilt/lib", normalized)
        self.assertIn("-Lother/lib", normalized)
        self.assertIn("-Lsrc/foo/gen/lib", normalized)
        self.assertIn("-Lsrc/bar/gen/lib", normalized)
        self.assertIn("-L{OUTPUT_BASE}/gen/lib", normalized)
        self.assertIn("-Wl,-zrel", normalized)

        # Object files, library inputs, generated IFS search paths, and map files should be omitted
        self.assertNotIn("-Lgen", normalized)
        self.assertNotIn(
            "-Lgen/src/zircon/lib/zircon/zircon.x86_64", normalized
        )
        self.assertNotIn("-Lx64-shared/gen", normalized)
        self.assertNotIn("-Lx64-shared/gen/src/foo", normalized)
        self.assertNotIn("-Lx64-shared/gen/src/bar", normalized)
        self.assertNotIn("obj/src/foo.o", normalized)
        self.assertNotIn("obj/src/bar.pic.o", normalized)
        self.assertNotIn("--driver-mode=g++", normalized)
        self.assertNotIn("-Wl,--color-diagnostics", normalized)
        self.assertNotIn("-lfoo", normalized)
        self.assertNotIn("-lbar", normalized)
        self.assertNotIn("-Wl,--start-group", normalized)

        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            fuchsia_dir.mkdir(parents=True)
            build_dir.mkdir(parents=True)
            gn_norm = path_normalizer.GnPathNormalizer(fuchsia_dir, build_dir)
            gn_cmd = (
                "clang++ "
                "-L../../gen/lib "
                "-Wl,-L../../gen/other "
                "-L../gen/out_lib "
                "-L/gen/abs_lib "
                "-Lx64-shared/gen "
                "-Wl,-Lx64-shared/gen/foo "
                "-o out/bin/my_bin"
            )
            gn_normalized = normalize_clang_args.normalize_clang_cmd(
                gn_cmd,
                gn_norm,
                action_type=normalize_clang_args.ACTION_CPP_LINK,
            )
            self.assertIn("-L{SOURCE_ROOT}/gen/lib", gn_normalized)
            self.assertIn("-L{SOURCE_ROOT}/gen/other", gn_normalized)
            self.assertIn("-L{OUT_ROOT}/gen/out_lib", gn_normalized)
            self.assertIn("-L/gen/abs_lib", gn_normalized)
            self.assertNotIn("-Lx64-shared/gen", gn_normalized)
            self.assertNotIn("-Lx64-shared/gen/foo", gn_normalized)

    def test_normalize_prefix_map_flags_with_gn_normalizer(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            fuchsia_dir.mkdir(parents=True)
            build_dir.mkdir(parents=True)

            gn_norm = path_normalizer.GnPathNormalizer(fuchsia_dir, build_dir)

            cmd_gn = (
                f"clang++ -ffile-prefix-map={fuchsia_dir}=../.. "
                f"-ffile-prefix-map={fuchsia_dir}/out=.. "
                f"-ffile-prefix-map={build_dir}=. "
                "-c ../../src/foo.cc -o obj/foo.o"
            )
            normalized_gn = normalize_clang_args.normalize_clang_cmd(
                cmd_gn,
                action_type=normalize_clang_args.ACTION_CPP_COMPILE,
                normalizer=gn_norm,
            )
            self.assertIn(
                "-ffile-prefix-map={SOURCE_ROOT}={SOURCE_ROOT}", normalized_gn
            )
            self.assertIn(
                "-ffile-prefix-map={OUT_ROOT}={OUT_ROOT}", normalized_gn
            )
            self.assertIn(
                "-ffile-prefix-map={BUILD_DIR}={BUILD_DIR}", normalized_gn
            )

            cmd_comp_dir = "clang++ -ffile-compilation-dir=. -c foo.cc -o foo.o"
            normalized_comp_dir = normalize_clang_args.normalize_clang_cmd(
                cmd_comp_dir,
                action_type=normalize_clang_args.ACTION_CPP_COMPILE,
                normalizer=gn_norm,
            )
            self.assertIn("-ffile-compilation-dir=.", normalized_comp_dir)

    def test_normalize_wl_two_arg_linker_flags(self) -> None:
        normalizer = MockPathNormalizer()

        norm_soname_comma = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wl,-soname,libfoo.so -o out/libfoo.so",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        norm_soname_eq = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wl,--soname=libfoo.so -o out/libfoo.so",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        norm_soname_single_eq = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wl,-soname=libfoo.so -o out/libfoo.so",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        norm_soname_split = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wl,-soname -Wl,libfoo.so -o out/libfoo.so",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        self.assertEqual(norm_soname_comma, norm_soname_eq)
        self.assertEqual(norm_soname_comma, norm_soname_single_eq)
        self.assertEqual(norm_soname_comma, norm_soname_split)
        self.assertIn("-Wl,-soname=libfoo.so", norm_soname_comma)

        norm_rpath_comma = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wl,-rpath,/pkg/lib -Wl,-rpath,$ORIGIN/lib "
            "-Wl,-rpath,../../prebuilt/lib -o out/my_bin",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        norm_rpath_eq = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wl,--rpath=/pkg/lib -Wl,-rpath=$ORIGIN/lib "
            "-Wl,--rpath=../../prebuilt/lib -o out/my_bin",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        self.assertEqual(norm_rpath_comma, norm_rpath_eq)
        self.assertIn("-Wl,-rpath=/pkg/lib", norm_rpath_comma)
        self.assertIn("-Wl,-rpath=$ORIGIN/lib", norm_rpath_comma)
        self.assertIn("-Wl,-rpath=prebuilt/lib", norm_rpath_comma)

        norm_mllvm_comma = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wl,-mllvm,--stack-size-section -o out/my_bin",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        norm_mllvm_eq = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wl,--mllvm=--stack-size-section -o out/my_bin",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        self.assertEqual(norm_mllvm_comma, norm_mllvm_eq)
        self.assertIn("-Wl,--mllvm=--stack-size-section", norm_mllvm_comma)

        norm_ignored = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wl,-Map,out/bin/my_bin.map "
            "-Wl,-dependency-file,out/bin/my_bin.d -o out/my_bin",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        self.assertEqual(norm_ignored, ["clang"])

        norm_script_comma = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wl,-T,../../src/link.ld "
            "-Wl,--version-script,../../src/syms.ld -o out/my_bin",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        norm_script_eq = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wl,--script=../../src/link.ld "
            "-Wl,--version-script=../../src/syms.ld -o out/my_bin",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        norm_script_compact = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wl,-T../../src/link.ld "
            "-Wl,--version-script=../../src/syms.ld -o out/my_bin",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        self.assertEqual(norm_script_comma, norm_script_eq)
        self.assertEqual(norm_script_comma, norm_script_compact)
        self.assertIn("-Wl,-Tsrc/link.ld", norm_script_comma)
        self.assertIn("-Wl,--version-script=src/syms.ld", norm_script_comma)

    def test_normalize_root_include_dirs(self) -> None:
        normalizer = MockPathNormalizer()
        cmd = (
            "clang -I../.. -I../../gen -I../../src/my_lib "
            "-iquote../.. -iquote../../src/my_quote "
            "-c foo.c -o foo.o"
        )
        normalized = normalize_clang_args.normalize_clang_cmd(
            cmd, normalizer, action_type=normalize_clang_args.ACTION_C_COMPILE
        )
        self.assertNotIn("-I{SOURCE_ROOT}", normalized)
        self.assertNotIn("-Igen", normalized)
        self.assertNotIn("-iquote{SOURCE_ROOT}", normalized)
        self.assertIn("-Isrc/my_lib", normalized)
        self.assertIn("-iquotesrc/my_quote", normalized)

    def test_normalize_profile_and_coverage_flags(self) -> None:
        normalizer = MockPathNormalizer()
        cmd = (
            "clang++ "
            "-fprofile-list=../../gen/build/config/profile/profile-source-files.list "
            "-fprofile-list=../../build/config/profile/profile-cts.list "
            "-fprofile-use=../../src/data/pgo.profdata "
            "-c foo.cc -o foo.o"
        )
        normalized = normalize_clang_args.normalize_clang_cmd(
            cmd,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
            pgo_profile_path="../../src/data/pgo.profdata",
        )
        self.assertIn(
            "-fprofile-list=<GENERATED>/profile-source-files.list", normalized
        )
        self.assertIn("-fprofile-list=<GENERATED>/profile-cts.list", normalized)
        self.assertIn("-fprofile-use=<GENERATED>/pgo.profdata", normalized)

        cmd_bazel_cts = (
            "clang++ "
            "-fprofile-list=external/fuchsia_build_info+/profile-cts.list "
            "-c foo.cc -o foo.o"
        )
        normalized_bazel_cts = normalize_clang_args.normalize_clang_cmd(
            cmd_bazel_cts,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn(
            "-fprofile-list=<GENERATED>/profile-cts.list", normalized_bazel_cts
        )

        # Unconfigured or mismatched -fprofile-use= paths must NOT be collapsed.
        cmd_custom_pgo = "clang++ -fprofile-use=../../build/beads/verifications/BUILD.gn -c foo.cc -o foo.o"
        normalized_custom_pgo = normalize_clang_args.normalize_clang_cmd(
            cmd_custom_pgo,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
            pgo_profile_path="../../src/data/pgo.profdata",
        )
        self.assertIn(
            "-fprofile-use=build/beads/verifications/BUILD.gn",
            normalized_custom_pgo,
        )
        self.assertNotIn(
            "-fprofile-use=<GENERATED>/pgo.profdata", normalized_custom_pgo
        )

        # On link actions, -fprofile-list= should be omitted
        cmd_link = (
            "clang++ -fprofile-list=../../gen/build/config/profile/profile-source-files.list "
            "foo.o -o foo"
        )
        normalized_link_prof = normalize_clang_args.normalize_clang_cmd(
            cmd_link,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        self.assertNotIn("-fprofile-list", "".join(normalized_link_prof))

        # On assemble actions, profile, sanitizer, and pubnames flags should be omitted
        cmd_asm = (
            "clang -fsanitize=address -fsanitize-coverage=trace-pc-guard "
            "-fprofile-instr-generate -fcoverage-mapping -gpubnames -ggnu-pubnames "
            "-c entry.S -o entry.o"
        )
        normalized_asm = normalize_clang_args.normalize_clang_cmd(
            cmd_asm,
            normalizer,
            action_type=normalize_clang_args.ACTION_ASSEMBLE,
        )
        self.assertNotIn("-fsanitize=address", normalized_asm)
        self.assertNotIn("-fsanitize-coverage=trace-pc-guard", normalized_asm)
        self.assertNotIn("-fprofile-instr-generate", normalized_asm)
        self.assertNotIn("-fcoverage-mapping", normalized_asm)
        self.assertNotIn("-gpubnames", normalized_asm)
        self.assertNotIn("-ggnu-pubnames", normalized_asm)

        cmd_compile_pubnames = "clang++ -gpubnames -c foo.cc -o foo.o"
        normalized_compile_pubnames = normalize_clang_args.normalize_clang_cmd(
            cmd_compile_pubnames,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-gpubnames", normalized_compile_pubnames)

    def test_whole_archive_linker_flags_dropped_on_link_only(self) -> None:
        normalizer = MockPathNormalizer()
        link_cmd = (
            "clang++ -Wl,-whole-archive libopts.a -Wl,-no-whole-archive "
            "-Wl,--whole-archive libextra.a -Wl,--no-whole-archive -o my_bin"
        )
        normalized_link = normalize_clang_args.normalize_clang_cmd(
            link_cmd,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_LINK,
        )
        self.assertNotIn("-Wl,-whole-archive", normalized_link)
        self.assertNotIn("-Wl,-no-whole-archive", normalized_link)
        self.assertNotIn("-Wl,--whole-archive", normalized_link)
        self.assertNotIn("-Wl,--no-whole-archive", normalized_link)

        # On compile actions, these flags should NOT be dropped
        compile_cmd = "clang++ -Wl,-whole-archive -c main.cc -o main.o"
        normalized_compile = normalize_clang_args.normalize_clang_cmd(
            compile_cmd,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-Wl,-whole-archive", normalized_compile)

    def test_warning_group_order_sensitivity(self) -> None:
        normalizer = MockPathNormalizer()
        # -Wconversion followed by -Wno-sign-conversion leaves -Wno-sign-conversion active
        cmd_correct = (
            "clang++ -Wall -Wextra -Wconversion -Wno-sign-conversion -c main.cc"
        )
        norm_correct = normalize_clang_args.normalize_clang_cmd(
            cmd_correct,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-Wconversion", norm_correct)
        self.assertIn("-Wno-sign-conversion", norm_correct)

        # Reversed order: -Wno-sign-conversion followed by -Wconversion re-enables -Wsign-conversion,
        # so -Wno-sign-conversion must be dropped as overridden.
        cmd_reversed = (
            "clang++ -Wall -Wextra -Wno-sign-conversion -Wconversion -c main.cc"
        )
        norm_reversed = normalize_clang_args.normalize_clang_cmd(
            cmd_reversed,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-Wconversion", norm_reversed)
        self.assertNotIn("-Wno-sign-conversion", norm_reversed)
        self.assertNotEqual(norm_correct, norm_reversed)

        # Exact pair override
        cmd_fallthrough_off = "clang++ -Wimplicit-fallthrough -Wno-implicit-fallthrough -c main.cc"
        norm_fallthrough_off = normalize_clang_args.normalize_clang_cmd(
            cmd_fallthrough_off,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertNotIn("-Wimplicit-fallthrough", norm_fallthrough_off)
        self.assertIn("-Wno-implicit-fallthrough", norm_fallthrough_off)

        cmd_fallthrough_on = "clang++ -Wno-implicit-fallthrough -Wimplicit-fallthrough -c main.cc"
        norm_fallthrough_on = normalize_clang_args.normalize_clang_cmd(
            cmd_fallthrough_on,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-Wimplicit-fallthrough", norm_fallthrough_on)
        self.assertNotIn("-Wno-implicit-fallthrough", norm_fallthrough_on)
        self.assertNotEqual(norm_fallthrough_off, norm_fallthrough_on)

        # Group suppression overrides earlier subflag and -Werror=<subflag>
        norm_sub_then_nogrp = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wsign-conversion -Wno-conversion -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        norm_nogrp_then_sub = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wno-conversion -Wsign-conversion -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertNotIn("-Wsign-conversion", norm_sub_then_nogrp)
        self.assertIn("-Wsign-conversion", norm_nogrp_then_sub)
        self.assertNotEqual(norm_sub_then_nogrp, norm_nogrp_then_sub)

        # -Werror=<diag> vs -Wno-<diag> (and -Wno-<group>) preserve order
        norm_err_then_no = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Werror=sign-conversion -Wno-sign-conversion -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        norm_no_then_err = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wno-sign-conversion -Werror=sign-conversion -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertNotIn("-Werror=sign-conversion", norm_err_then_no)
        self.assertIn("-Wno-sign-conversion", norm_err_then_no)
        self.assertIn("-Werror=sign-conversion", norm_no_then_err)
        self.assertNotIn("-Wno-sign-conversion", norm_no_then_err)
        self.assertNotEqual(norm_err_then_no, norm_no_then_err)

        norm_err_sub_then_nogrp = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Werror=sign-conversion -Wno-conversion -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertNotIn("-Werror=sign-conversion", norm_err_sub_then_nogrp)
        self.assertIn("-Wno-conversion", norm_err_sub_then_nogrp)

        # -Werror=<group> overrides earlier -Wno-<subflag> and -Wno-error=<subflag>
        norm_no_sub_then_err_grp = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wno-sign-conversion -Werror=conversion -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertNotIn("-Wno-sign-conversion", norm_no_sub_then_err_grp)
        self.assertIn("-Werror=conversion", norm_no_sub_then_err_grp)

        norm_no_err_sub_then_err_grp = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wno-error=sign-conversion -Werror=conversion -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertNotIn(
            "-Wno-error=sign-conversion", norm_no_err_sub_then_err_grp
        )
        self.assertIn("-Werror=conversion", norm_no_err_sub_then_err_grp)

        # -Wno-error=<diag> downgrades earlier -Werror=<diag> (or subflag) to -W<diag>
        norm_err_then_no_err = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Werror=return-type -Wno-error=return-type -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertNotIn("-Werror=return-type", norm_err_then_no_err)
        self.assertIn("-Wreturn-type", norm_err_then_no_err)
        self.assertIn("-Wno-error=return-type", norm_err_then_no_err)

        norm_err_sub_then_no_err_grp = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Werror=sign-conversion -Wno-error=conversion -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertNotIn(
            "-Werror=sign-conversion", norm_err_sub_then_no_err_grp
        )
        self.assertIn("-Wsign-conversion", norm_err_sub_then_no_err_grp)
        self.assertIn("-Wno-error=conversion", norm_err_sub_then_no_err_grp)

        # Flags not controlled by -Wall/-Wextra in Clang are not dropped (-Wall
        # alone does not control -Wsign-compare, whereas -Wextra does).
        norm_independent_wall = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wno-array-bounds -Wno-deprecated-this-capture "
            "-Wno-sign-compare -Wall -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-Wno-array-bounds", norm_independent_wall)
        self.assertIn("-Wno-deprecated-this-capture", norm_independent_wall)
        self.assertIn("-Wno-sign-compare", norm_independent_wall)

        norm_independent_extra = normalize_clang_args.normalize_clang_cmd(
            "clang++ -Wno-cast-function-type -Wno-empty-body -Wno-type-limits "
            "-Wno-sign-compare -Wextra -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-Wno-cast-function-type", norm_independent_extra)
        self.assertIn("-Wno-empty-body", norm_independent_extra)
        self.assertIn("-Wno-type-limits", norm_independent_extra)
        self.assertNotIn("-Wno-sign-compare", norm_independent_extra)

    def test_opt_and_boolean_flag_order_sensitivity(self) -> None:
        normalizer = MockPathNormalizer()
        cmd_o0_last = "clang++ -O2 -O0 -c main.cc"
        norm_o0 = normalize_clang_args.normalize_clang_cmd(
            cmd_o0_last,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-O0", norm_o0)
        self.assertNotIn("-O2", norm_o0)

        cmd_o2_last = "clang++ -O0 -O2 -c main.cc"
        norm_o2 = normalize_clang_args.normalize_clang_cmd(
            cmd_o2_last,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-O2", norm_o2)
        self.assertNotIn("-O0", norm_o2)
        self.assertNotEqual(norm_o0, norm_o2)

        cmd_frame_ptr_on = (
            "clang++ -fomit-frame-pointer -fno-omit-frame-pointer -c main.cc"
        )
        norm_fp_on = normalize_clang_args.normalize_clang_cmd(
            cmd_frame_ptr_on,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-fno-omit-frame-pointer", norm_fp_on)
        self.assertNotIn("-fomit-frame-pointer", norm_fp_on)

        cmd_frame_ptr_off = (
            "clang++ -fno-omit-frame-pointer -fomit-frame-pointer -c main.cc"
        )
        norm_fp_off = normalize_clang_args.normalize_clang_cmd(
            cmd_frame_ptr_off,
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-fomit-frame-pointer", norm_fp_off)
        self.assertNotIn("-fno-omit-frame-pointer", norm_fp_off)
        self.assertNotEqual(norm_fp_on, norm_fp_off)

    def test_sanitizer_pic_pie_and_machine_flag_order_sensitivity(self) -> None:
        normalizer = MockPathNormalizer()

        # -fsanitize=undefined followed by -fno-sanitize=vptr keeps both, and a
        # trailing -fno-sanitize=undefined strips both -fsanitize=undefined and
        # the redundant -fno-sanitize=vptr.
        norm_ubsan_no_vptr = normalize_clang_args.normalize_clang_cmd(
            "clang++ -fsanitize=undefined -fno-sanitize=vptr -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-fsanitize=undefined", norm_ubsan_no_vptr)
        self.assertIn("-fno-sanitize=vptr", norm_ubsan_no_vptr)
        self.assertSequenceEqual(
            normalize_clang_args.normalize_clang_cmd(
                "clang++ -fsanitize=undefined -fno-sanitize=vptr -fno-sanitize=undefined -c main.cc",
                normalizer,
                action_type=normalize_clang_args.ACTION_CPP_COMPILE,
            ),
            ("-fno-sanitize=undefined", "clang", "main.cc"),
        )

        # Non-undefined checks (nullability-* and implicit-*-integer-truncation)
        # must survive -fno-sanitize=undefined.
        norm_non_ubsan = normalize_clang_args.normalize_clang_cmd(
            "clang++ -fsanitize=nullability-arg,implicit-unsigned-integer-truncation "
            "-fno-sanitize=undefined -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-fsanitize=nullability-arg", norm_non_ubsan)
        self.assertIn(
            "-fsanitize=implicit-unsigned-integer-truncation", norm_non_ubsan
        )

        # Reversed order re-enables vptr via -fsanitize=undefined, dropping -fno-sanitize=vptr.
        norm_no_vptr_then_ubsan = normalize_clang_args.normalize_clang_cmd(
            "clang++ -fno-sanitize=vptr -fsanitize=undefined -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-fsanitize=undefined", norm_no_vptr_then_ubsan)
        self.assertNotIn("-fno-sanitize=vptr", norm_no_vptr_then_ubsan)
        self.assertNotEqual(norm_ubsan_no_vptr, norm_no_vptr_then_ubsan)

        # -fsanitize=address -fno-sanitize=all vs reversed order.
        norm_asan_disabled = normalize_clang_args.normalize_clang_cmd(
            "clang++ -fsanitize=address -fno-sanitize=all -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertSequenceEqual(
            norm_asan_disabled, ("-fno-sanitize=all", "clang", "main.cc")
        )

        norm_all_off_then_asan = normalize_clang_args.normalize_clang_cmd(
            "clang++ -fno-sanitize=all -fsanitize=address -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-fsanitize=address", norm_all_off_then_asan)
        self.assertNotEqual(norm_asan_disabled, norm_all_off_then_asan)

        # -fsanitize-coverage=trace-pc-guard vs -fsanitize-coverage=0 order.
        norm_sancov_off = normalize_clang_args.normalize_clang_cmd(
            "clang++ -fsanitize-coverage=trace-pc-guard -fsanitize-coverage=0 -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        norm_sancov_on = normalize_clang_args.normalize_clang_cmd(
            "clang++ -fsanitize-coverage=0 -fsanitize-coverage=trace-pc-guard -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-fsanitize-coverage=0", norm_sancov_off)
        self.assertNotIn("-fsanitize-coverage=trace-pc-guard", norm_sancov_off)
        self.assertIn("-fsanitize-coverage=trace-pc-guard", norm_sancov_on)
        self.assertNotIn("-fsanitize-coverage=0", norm_sancov_on)
        self.assertNotEqual(norm_sancov_off, norm_sancov_on)

        # -fPIE vs -fPIC order sensitivity (last wins).
        norm_pic_last = normalize_clang_args.normalize_clang_cmd(
            "clang++ -fPIE -fPIC -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        norm_pie_last = normalize_clang_args.normalize_clang_cmd(
            "clang++ -fPIC -fPIE -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-fPIC", norm_pic_last)
        self.assertNotIn("-fPIE", norm_pic_last)
        self.assertIn("-fPIE", norm_pie_last)
        self.assertNotIn("-fPIC", norm_pie_last)
        self.assertNotEqual(norm_pic_last, norm_pie_last)

        # Linux target: -fPIC -fPIE overrides -fPIC then strips redundant -fPIE.
        norm_linux_pie = normalize_clang_args.normalize_clang_cmd(
            "clang++ --target=x86_64-unknown-linux-gnu -fPIC -fPIE -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertNotIn("-fPIC", norm_linux_pie)
        self.assertNotIn("-fPIE", norm_linux_pie)

        # -m<x> / -mno-<x> order sensitivity.
        norm_m_off = normalize_clang_args.normalize_clang_cmd(
            "clang++ -momit-leaf-frame-pointer -mno-omit-leaf-frame-pointer -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        norm_m_on = normalize_clang_args.normalize_clang_cmd(
            "clang++ -mno-omit-leaf-frame-pointer -momit-leaf-frame-pointer -c main.cc",
            normalizer,
            action_type=normalize_clang_args.ACTION_CPP_COMPILE,
        )
        self.assertIn("-mno-omit-leaf-frame-pointer", norm_m_off)
        self.assertNotIn("-momit-leaf-frame-pointer", norm_m_off)
        self.assertIn("-momit-leaf-frame-pointer", norm_m_on)
        self.assertNotIn("-mno-omit-leaf-frame-pointer", norm_m_on)
        self.assertNotEqual(norm_m_off, norm_m_on)

    def test_bazel_canonical_prefix_map_stripping(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp) / "fuchsia"
            build_dir = fuchsia_dir / "out" / "default"
            fuchsia_dir.mkdir(parents=True)
            build_dir.mkdir(parents=True)
            (fuchsia_dir / ".jiri_manifest").write_text("")
            build_utils.BazelPaths.write_topdir_config_for_test(
                fuchsia_dir, "gen/build/bazel"
            )

            bazel_norm = path_normalizer.BazelPathNormalizer(
                build_utils.BazelPaths(fuchsia_dir, build_dir)
            )
            gn_norm = path_normalizer.GnPathNormalizer(fuchsia_dir, build_dir)
            noop_norm = path_normalizer.MockPathNormalizer()

            # LINT.IfChange(in_tree_clang_prefix_map)
            pairs = (
                ("", "../../"),
                (".", "."),
                ("./", "../../"),
                ("./bazel-out/", "bazel-out/"),
                ("./external/", "external/"),
                ("./fuchsia_build_generated/", "fuchsia_build_generated/"),
                ("../", "../"),
                ("bazel-out/", "bazel-out/"),
                ("external/", "external/"),
                ("fuchsia_build_generated/", "fuchsia_build_generated/"),
                ("/", "/"),
            )
            # LINT.ThenChange(
            #   //build/bazel_sdk/bazel_rules_fuchsia/common/toolchains/clang/toolchain_utils.bzl:in_tree_clang_prefix_map,
            #   //build/beads/scripts/normalize_clang_args.py:in_tree_clang_prefix_map,
            #   //build/config/BUILD.bazel:in_tree_clang_prefix_map,
            # )
            self.assertSequenceEqual(
                normalize_clang_args._CANONICAL_BAZEL_CLANG_PREFIX_MAP_PAIRS,
                pairs,
            )
            dot_slash_idx = pairs.index(("./", "../../"))
            for guarded_dot_slash in (
                ("./bazel-out/", "bazel-out/"),
                ("./external/", "external/"),
                ("./fuchsia_build_generated/", "fuchsia_build_generated/"),
            ):
                self.assertGreater(
                    pairs.index(guarded_dot_slash), dot_slash_idx
                )
            canonical_flags = [
                f"{opt}={old}={new}"
                for opt in ("-fdebug-prefix-map", "-fcoverage-prefix-map")
                for old, new in pairs
            ] + [
                normalize_clang_args._CANONICAL_BAZEL_CLANG_MACRO_PREFIX_MAP_FLAG,
            ]
            cmd_tokens = (
                ["clang++", "-c", "src/foo.cc"]
                + canonical_flags
                + [
                    "-fdebug-prefix-map",
                    "=../../",
                    "-fcoverage-prefix-map",
                    "=../../",
                    "-fmacro-prefix-map",
                    "./=",
                ]
            )
            cmd = " ".join(cmd_tokens)
            for action in (
                normalize_clang_args.ACTION_C_COMPILE,
                normalize_clang_args.ACTION_CPP_COMPILE,
                normalize_clang_args.ACTION_ASSEMBLE,
            ):
                normalized = normalize_clang_args.normalize_clang_cmd(
                    cmd, bazel_norm, action_type=action
                )
                for flag in canonical_flags:
                    self.assertNotIn(flag, normalized)
                self.assertEqual(
                    normalized, ["clang", "{SOURCE_ROOT}/src/foo.cc"]
                )

            # Link actions retain canonical prefix-map flags to surface leaks.
            link_normalized = normalize_clang_args.normalize_clang_cmd(
                "clang++ -fdebug-prefix-map==../../ -fcoverage-prefix-map==../../ -fmacro-prefix-map=./= -o out/bin",
                bazel_norm,
                action_type=normalize_clang_args.ACTION_CPP_LINK,
            )
            self.assertIn("-fdebug-prefix-map==../../", link_normalized)
            self.assertIn("-fcoverage-prefix-map==../../", link_normalized)
            self.assertIn("-fmacro-prefix-map={SOURCE_ROOT}=", link_normalized)

            # Unexpected target-local overrides remain unstripped on compile actions.
            override_normalized = normalize_clang_args.normalize_clang_cmd(
                "clang++ -fdebug-prefix-map=/custom=/other -fcoverage-prefix-map=/custom=/other -fmacro-prefix-map=/custom=/other -c src/foo.cc",
                bazel_norm,
                action_type=normalize_clang_args.ACTION_CPP_COMPILE,
            )
            self.assertIn(
                "-fdebug-prefix-map=/custom=/other", override_normalized
            )
            self.assertIn(
                "-fcoverage-prefix-map=/custom=/other", override_normalized
            )
            self.assertIn(
                "-fmacro-prefix-map=/custom=/other", override_normalized
            )

            # GN normalizer resolves "../.."; noop normalizer keeps verbatim.
            self.assertEqual(
                normalize_clang_args.normalize_clang_arg(
                    "-fdebug-prefix-map==../../", gn_norm
                ),
                "-fdebug-prefix-map=={SOURCE_ROOT}/",
            )
            self.assertEqual(
                normalize_clang_args.normalize_clang_arg(
                    "-fcoverage-prefix-map==../../", gn_norm
                ),
                "-fcoverage-prefix-map=={SOURCE_ROOT}/",
            )
            self.assertEqual(
                normalize_clang_args.normalize_clang_arg(
                    "-fmacro-prefix-map=./=", gn_norm
                ),
                "-fmacro-prefix-map={BUILD_DIR}=",
            )
            self.assertEqual(
                normalize_clang_args.normalize_clang_arg(
                    "-fdebug-prefix-map==../../", noop_norm
                ),
                "-fdebug-prefix-map==../../",
            )
            self.assertEqual(
                normalize_clang_args.normalize_clang_arg(
                    "-fcoverage-prefix-map==../../", noop_norm
                ),
                "-fcoverage-prefix-map==../../",
            )
            self.assertEqual(
                normalize_clang_args.normalize_clang_arg(
                    "-fmacro-prefix-map=./=", noop_norm
                ),
                "-fmacro-prefix-map=./=",
            )


if __name__ == "__main__":
    unittest.main()
