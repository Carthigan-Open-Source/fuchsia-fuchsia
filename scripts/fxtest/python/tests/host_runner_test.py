# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import dataclasses
import gc
import io
import os
import pathlib
import struct
import sys
import tempfile
import unittest
import warnings
import zipfile
from collections.abc import Mapping, Sequence
from unittest import mock

import agents.agents as agents_lib
import host_runner
import test_list_file
import tests_json_file
from parameterized import parameterized

_OVERSIZED_MATCHED_CASES = tuple(
    f"OptSuite.Match_{i:04d}_{'a' * 1000}" for i in range(65)
)
_OVERSIZED_UNMATCHED_CASES = tuple(
    f"OtherSuite.Skip_{i:04d}_{'b' * 1000}" for i in range(65)
)
_OVERSIZED_SLOW_CASES = tuple(
    f"OptSuite.Slow_{i:04d}_{'c' * 1000}" for i in range(65)
)
_OVERSIZED_BAD_CHAR_CLASS_CASES = tuple(
    f"OptSuite.Bad_1_{i:04d}_{'d' * 1000}" for i in range(65)
)


def _make_host_test(
    rel_path: str,
    *,
    list_cases_argument: str | None = None,
    execution_entry: test_list_file.TestListExecutionEntry | None = None,
) -> test_list_file.Test:
    return test_list_file.Test(
        tests_json_file.TestEntry(
            tests_json_file.TestSection(
                rel_path,
                f"//{rel_path}",
                "linux",
                path=rel_path,
                list_cases_argument=list_cases_argument,
            )
        ),
        test_list_file.TestListEntry(rel_path, [], execution=execution_entry),
    )


def _write_fixture_files(
    out_dir: pathlib.Path, files: Mapping[str, bytes | str]
) -> None:
    for rel_path, content in files.items():
        dest = out_dir / rel_path
        dest.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(content, bytes):
            dest.write_bytes(content)
        else:
            dest.write_text(content, encoding="utf-8")


def _make_pyz_bytes(main_src: str) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("__main__.py", main_src)
    return buf.getvalue()


def _gn_py_wrapper(name: str) -> str:
    return (
        "#!/bin/bash\n"
        'if [[ "$1" == "--list_host_python_unittests" ]]; then\n'
        f"  exec python3 lister.pyz --list_tests '{name}.pyz'\n"
        "fi\n"
        f"exec python3 '{name}.pyz' -v \"$@\"\n"
    )


def _bazel_py_files(name: str, callable_expr: str) -> Mapping[str, str]:
    rt = f"{name}.runtime_dir"
    rf = f"{rt}/{name}_bin.runfiles/_main"
    return {
        f"{rt}/{name}_bin": '#!/bin/bash\nSTAGE2_BOOTSTRAP="_main/stage2.py"\n',
        f"{rf}/stage2.py": 'MAIN_PATH = "_main/entry_main_callable.py"\n',
        f"{rf}/entry_main_callable.py": f"_main_callable: _typing.Any = {callable_expr}\n",
        f"{name}.sh": (
            "#!/bin/bash\n"
            f'cd -- "$(dirname "${{BASH_SOURCE[0]}}")/{rt}"\n'
            'if [[ "$1" == "--list_host_python_unittests" ]]; then\n'
            f'  exec test_data/python3 -S -u test_data/list_host_python_unittests.py --list_tests "{name}_bin"\n'
            "fi\n"
            f'exec test_data/python3 -S "{name}_bin" "$@"\n'
        ),
    }


@dataclasses.dataclass(frozen=True)
class _DetectCase:
    name: str
    rel_path: str
    expected: host_runner.HostTestRunner | None
    files: Mapping[str, bytes | str] = dataclasses.field(default_factory=dict)
    list_arg: str | None = None
    execution: test_list_file.TestListExecutionEntry | None = None


_DETECT_CASES = tuple(
    (c.name, c)
    for c in (
        _DetectCase(
            "missing_mobly",
            "missing",
            host_runner.MoblyRunner(),
            list_arg="list_mobly_tests",
        ),
        _DetectCase(
            "missing_py_unittest",
            "missing",
            host_runner.PythonUnittestRunner(),
            list_arg="list_host_python_unittests",
        ),
        _DetectCase(
            "gn_py_unittest",
            "gn_ok.sh",
            host_runner.PythonUnittestRunner(),
            {
                "gn_ok.pyz": _make_pyz_bytes("import sys\nunittest.main()\n"),
                "gn_ok.sh": _gn_py_wrapper("gn_ok"),
            },
            list_arg="list_host_python_unittests",
        ),
        _DetectCase(
            "gn_py_custom",
            "gn_c.sh",
            None,
            {
                "gn_c.pyz": _make_pyz_bytes("import sys\ngn_test_main()\n"),
                "gn_c.sh": _gn_py_wrapper("gn_c"),
            },
            list_arg="list_host_python_unittests",
        ),
        _DetectCase(
            "bazel_py_unittest",
            "bz_ok.sh",
            host_runner.PythonUnittestRunner(),
            _bazel_py_files("bz_ok", "unittest.main"),
            list_arg="list_host_python_unittests",
        ),
        _DetectCase(
            "bazel_py_custom",
            "bz_c.sh",
            None,
            _bazel_py_files("bz_c", "custom_main"),
            list_arg="list_host_python_unittests",
        ),
        _DetectCase(
            "gn_rust_wrapper",
            "rust.sh",
            host_runner.RustRunner(),
            {
                "rust.sh": "#!/bin/bash\nexec env RUST_BACKTRACE=1 host_x64/rust_test_parser 'host_x64/my_bin' \"$@\"\n"
            },
        ),
        _DetectCase(
            "bazel_go_wrapper",
            "go.sh",
            host_runner.GoRunner(),
            {
                "go.sh": '#!/bin/bash\ncd -- "$(dirname "${BASH_SOURCE[0]}")/go.runtime_dir"\nexec "./go_test_parser" ./go_bin -test.timeout 5m -test.v "$@"\n'
            },
        ),
        _DetectCase(
            "direct_go_wrapper",
            "dgo.sh",
            host_runner.GoRunner(),
            {"dgo.sh": '#!/bin/bash\nexec host_x64/my_go_bin -test.v "$@"\n'},
        ),
        _DetectCase(
            "gtest_elf",
            "gt",
            host_runner.GTestRunner("gtest"),
            {"gt": b"\x7fELF\x02\x01\x01\x00--gtest_filter\x00"},
        ),
        _DetectCase(
            "gunit_elf",
            "gu",
            host_runner.GTestRunner("gunit"),
            {"gu": b"\x7fELF\x02\x01\x01\x00--gunit_filter\x00"},
        ),
        _DetectCase(
            "gn_cc_wrapper",
            "host_x64/cc.sh",
            host_runner.GTestRunner("gtest"),
            {
                "host_x64/cc_bin": b"\x7fELF\x02\x01\x01\x00MakeAndRegisterTestInfo\x00",
                "host_x64/cc.sh": '#!/bin/bash\nexec env KEY="val with spaces" env EXTRA=1 host_x64/cc_bin "$@"\n',
            },
        ),
        _DetectCase(
            "bazel_cc_gtest",
            "bcc",
            host_runner.GTestRunner("gtest"),
            {
                "bcc.runtime_dir/cc_bin": b"\x7fELF\x02\x01\x01\x00InitGoogleTest\x00",
                "bcc": '#!/bin/bash\ncd -- "$(dirname "${BASH_SOURCE[0]}")/bcc.runtime_dir"\nexec "./cc_bin" "$@"\n',
            },
        ),
        _DetectCase(
            "bazel_cc_plain",
            "pcc",
            None,
            {
                "pcc.runtime_dir/p_bin": b"\x7fELF\x02\x01\x01\x00plain_main_only\x00",
                "pcc": '#!/bin/bash\ncd -- "$(dirname "${BASH_SOURCE[0]}")/pcc.runtime_dir"\nexec "./p_bin" "$@"\n',
            },
        ),
        _DetectCase(
            "hermetic_mobly_wrapper",
            "mobly.sh",
            host_runner.MoblyRunner(),
            {
                "mobly.sh": '#!/bin/bash\nexec host_x64/mobly_test_parser ./driver ./test "$@"\n'
            },
        ),
        _DetectCase(
            "device_execution_entry_ignored",
            "gt",
            None,
            {"gt": b"\x7fELF\x02\x01\x01\x00--gtest_filter\x00"},
            list_arg="list_host_python_unittests",
            execution=test_list_file.TestListExecutionEntry(
                "fuchsia-pkg://fuchsia.com/pkg#meta/comp.cm"
            ),
        ),
    )
)


class TestHostRunner(unittest.TestCase):
    def setUp(self) -> None:
        super().setUp()
        self._unraisable_events: list[sys.UnraisableHookArgs] = []
        self._orig_unraisablehook = sys.unraisablehook
        sys.unraisablehook = self._unraisable_events.append
        self._warnings_cm = warnings.catch_warnings(record=True)
        self._caught_warnings = self._warnings_cm.__enter__()
        warnings.simplefilter("always", ResourceWarning)
        self.addCleanup(self._verify_no_leaks)

        agent_vars = frozenset(agents_lib.get_agent_env_vars())
        clean_env = {k: v for k, v in os.environ.items() if k not in agent_vars}
        env_patcher = mock.patch.dict(os.environ, clean_env, clear=True)
        env_patcher.start()
        self.addCleanup(env_patcher.stop)

    def _verify_no_leaks(self) -> None:
        gc.collect()
        self._warnings_cm.__exit__(None, None, None)
        sys.unraisablehook = self._orig_unraisablehook
        self.assertSequenceEqual(
            tuple(
                w
                for w in self._caught_warnings
                if issubclass(w.category, ResourceWarning)
            ),
            (),
        )
        self.assertSequenceEqual(self._unraisable_events, ())

    @parameterized.expand(
        (
            ("substring_match", ("case_2",), ("Suite.test_case_2",)),
            (
                "glob_wildcard_match",
                ("*case_[13]",),
                ("Suite.test_case_1", "Suite.test_case_3"),
            ),
            (
                "multiple_positive_or_semantics",
                ("*case_1", "other_case"),
                ("Suite.test_case_1", "Other.other_case"),
            ),
            (
                "negative_exclusion_only",
                ("-*case_*",),
                ("Other.other_case", "mod::rust_leaf_a"),
            ),
            (
                "positive_and_negative",
                ("Suite.*", "-*case_2"),
                ("Suite.test_case_1", "Suite.test_case_3"),
            ),
            (
                "unqualified_leaf_glob_matches_method_name",
                ("test_case_[12]",),
                ("Suite.test_case_1", "Suite.test_case_2"),
            ),
            (
                "unqualified_leaf_glob_matches_rust_colon_leaf",
                ("rust_leaf_*",),
                ("mod::rust_leaf_a",),
            ),
            (
                "question_mark_glob_matches_leaf",
                ("test_case_?",),
                ("Suite.test_case_1", "Suite.test_case_2", "Suite.test_case_3"),
            ),
            (
                "dot_separator_disables_leaf_fallback",
                ("[!S.]*", "-Other*", "-mod*"),
                (),
            ),
            (
                "colon_separator_disables_leaf_fallback",
                ("[!m::]*", "-Suite*", "-Other*"),
                (),
            ),
        )
    )
    def test_filter_test_cases(
        self,
        _name: str,
        filters: Sequence[str],
        expected: Sequence[str],
    ) -> None:
        all_cases = (
            "Suite.test_case_1",
            "Suite.test_case_2",
            "Suite.test_case_3",
            "Other.other_case",
            "mod::rust_leaf_a",
        )
        self.assertSequenceEqual(
            host_runner._filter_test_cases(all_cases, filters),
            expected,
        )
        self.assertSequenceEqual(
            host_runner._filter_test_cases(("Suite.sub/case_1",), ("sub/*",)),
            (),
        )

    def test_parse_gtest_list_output_gtest_and_zxtest(self) -> None:
        raw_output = "\n".join(
            (
                "starting tool fbl-gmock-test",
                "Running main() from gmock_main.cc",
                "  banner_detail_ignored",
                "Running\tbanner",
                "  tab_banner_detail_ignored",
                "RefPtrGmockTest.",
                "  PointeeProperty",
                "  ignored space noise",
                "  ignored\ttab_noise",
                "  DISABLED_SkippedCase",
                "Instantiation/ParamSuite.",
                "  MyCase/0  # GetParam() = 42",
                "Instantiation/DISABLED_Suite.",
                "  ParamDisabledCase",
                "TypedSuite/0.  # TypeParam = int",
                "  MyTypedCase",
                "DISABLED_Suite.",
                "  NeverRunsByDefault",
                "ZxtestArgsParser",
                "  .General",
                "  .OptionalTypes",
            )
        )
        runner = host_runner.GTestRunner("gtest")
        self.assertSequenceEqual(
            runner.parse_list_output(raw_output, include_disabled=False),
            (
                "RefPtrGmockTest.PointeeProperty",
                "Instantiation/ParamSuite.MyCase/0",
                "TypedSuite/0.MyTypedCase",
                "ZxtestArgsParser.General",
                "ZxtestArgsParser.OptionalTypes",
            ),
        )
        self.assertSequenceEqual(
            runner.parse_list_output(raw_output, include_disabled=True),
            (
                "RefPtrGmockTest.PointeeProperty",
                "RefPtrGmockTest.DISABLED_SkippedCase",
                "Instantiation/ParamSuite.MyCase/0",
                "Instantiation/DISABLED_Suite.ParamDisabledCase",
                "TypedSuite/0.MyTypedCase",
                "DISABLED_Suite.NeverRunsByDefault",
                "ZxtestArgsParser.General",
                "ZxtestArgsParser.OptionalTypes",
            ),
        )

    @parameterized.expand(
        (
            (
                "glob_subtest_and_top_exclude",
                ("Test*Builder/sub_*", "TestOther", "-TestAEMUBuilder"),
                (
                    "-test.run",
                    "^Test.*Builder$/^sub_.*$|TestOther",
                    "-test.skip",
                    "TestAEMUBuilder",
                ),
            ),
            (
                "char_classes_negation_and_unclosed_bracket",
                ("Test[AQ]EMU*/case_[ab]/not_[!ab]/raw_[",),
                (
                    "-test.run",
                    r"^Test[AQ]EMU.*$/^case_[ab]$/^not_[^ab]$/^raw_\[$",
                ),
            ),
            (
                "escapes_regex_metacharacters",
                ("TestFoo.v1*",),
                ("-test.run", r"^TestFoo\.v1.*$"),
            ),
            (
                "subtest_exclusion_preserves_top_level",
                ("TestOther", "-TestOther/sub_bad"),
                ("-test.run", "TestOther", "-test.skip", "TestOther/sub_bad"),
            ),
            (
                "negative_only_omits_test_run",
                ("-TestAEMU*",),
                ("-test.skip", "^TestAEMU.*$"),
            ),
            (
                "posix_like_bracket_escapes_inner_open_bracket_for_re2",
                ("TestOther/[[:foo:]]*",),
                ("-test.run", r"TestOther/^[\[:foo:]\].*$"),
            ),
            (
                "reversed_char_range_uses_empty_re2_class",
                ("TestOther/[z-a]*", "TestOther/[a-a]*"),
                (
                    "-test.run",
                    r"TestOther/^[^\x00-\x{10FFFF}].*$|TestOther/^[a-a].*$",
                ),
            ),
            (
                "negated_reversed_char_range_matches_any_char",
                ("TestOther/[!z-a]",),
                ("-test.run", "TestOther/^.$"),
            ),
            (
                "leading_close_bracket_hyphens_and_backslash_in_char_class",
                (r"TestOther/[]a]/[-z]/[a-]/[\b]",),
                ("-test.run", r"TestOther/^[\]a]$/^[\-z]$/^[a\-]$/^[\\b]$"),
            ),
            (
                "leading_caret_range_and_reversed_prefix_caret_range",
                ("TestOther/[^-c]*", "TestOther/[z-a^-c]*"),
                ("-test.run", r"TestOther/^[\^-c].*$|TestOther/^[\^-c].*$"),
            ),
            (
                "whitespace_and_nonprintable_in_char_class",
                ("TestOther/[ -Z]*/[\t-Z]*/[\u200b]*",),
                (
                    "-test.run",
                    r"TestOther/^[\x20-Z].*$/^[\x09-Z].*$/^[\x{200b}].*$",
                ),
            ),
            (
                "nonprintable_outside_char_class_plain_and_glob",
                (
                    "TestOther/foo\u200bbar/a\x00b",
                    "TestOther/foo\u200b*/a\x08*",
                ),
                (
                    "-test.run",
                    r"TestOther/foo\x{200b}bar/a\x00b|TestOther/^foo\x{200b}.*$/^a\x08.*$",
                ),
            ),
            (
                "whitespace_outside_char_class_preserved_for_go_rewrite",
                ("TestOther/my subtest/a\tb", "TestOther/my sub*/a\t*"),
                (
                    "-test.run",
                    "TestOther/my\\ subtest/a\\\tb|TestOther/^my\\ sub.*$/^a\\\t.*$",
                ),
            ),
        )
    )
    def test_go_build_filter_args(
        self,
        _name: str,
        filters: Sequence[str],
        expected: Sequence[str],
    ) -> None:
        top_cases = (
            "TestAEMUBuilder",
            "TestQEMUBuilder",
            "TestFoo.v1_alpha",
            "TestOther",
        )
        self.assertSequenceEqual(
            host_runner.GoRunner().build_filter_args(top_cases, filters),
            expected,
        )

    @parameterized.expand(
        (
            ("unmatched_positive", ("TestNonExistent",)),
            ("negative_only_excludes_all_top_level", ("-Test*",)),
        )
    )
    def test_go_build_filter_args_raises_no_matching_cases(
        self, _name: str, filters: Sequence[str]
    ) -> None:
        top_cases = ("TestAEMUBuilder", "TestQEMUBuilder", "TestOther")
        with self.assertRaises(host_runner.NoMatchingCasesError):
            host_runner.GoRunner().build_filter_args(top_cases, filters)

    @parameterized.expand(
        (
            (
                "exact_complement_when_unmatched_fits",
                (*_OVERSIZED_MATCHED_CASES, "Suite.Case_1", "Suite.Case_2"),
                ("-Case_[12]",),
                "--gtest_filter=*-Suite.Case_1:Suite.Case_2",
            ),
            (
                "all_cases_matched_returns_universal_wildcard",
                _OVERSIZED_MATCHED_CASES,
                ("*",),
                "--gtest_filter=*",
            ),
            (
                "qualified_glob_and_substring",
                (*_OVERSIZED_MATCHED_CASES, *_OVERSIZED_UNMATCHED_CASES),
                ("OptSuite.Match*", "sub"),
                "--gtest_filter=OptSuite.Match*:*sub*",
            ),
            (
                "unqualified_leaf_glob",
                (*_OVERSIZED_MATCHED_CASES, *_OVERSIZED_UNMATCHED_CASES),
                ("Opt*",),
                "--gtest_filter=Opt*:*.Opt*",
            ),
            (
                "leading_star_separator_and_positive_delimiter_translation",
                (*_OVERSIZED_MATCHED_CASES, *_OVERSIZED_UNMATCHED_CASES),
                ("*Opt*", "Instantiation/Param*", "ns::Case*", "foo-bar"),
                "--gtest_filter=*Opt*:Instantiation/Param*:ns??Case*:*foo?bar*",
            ),
            (
                "unclosed_negation_bracket_preserved_on_positive_fallback",
                (*_OVERSIZED_MATCHED_CASES, *_OVERSIZED_UNMATCHED_CASES),
                ("*Match*", "Case_[!]_1"),
                "--gtest_filter=*Match*:Case_[!]_1:*.Case_[!]_1",
            ),
            (
                "bare_dash_falls_back_to_star",
                (*_OVERSIZED_MATCHED_CASES, *_OVERSIZED_BAD_CHAR_CLASS_CASES),
                ("-", "-Bad_[12]*"),
                "--gtest_filter=*",
            ),
            (
                "positive_char_class_range_superset_approximation",
                (*_OVERSIZED_MATCHED_CASES, *_OVERSIZED_UNMATCHED_CASES),
                ("Match_[0-9]*",),
                "--gtest_filter=Match_?*:*.Match_?*",
            ),
            (
                "scoped_excluded_exact_ignores_unselected_suites_on_double_overflow",
                (
                    *_OVERSIZED_MATCHED_CASES,
                    *_OVERSIZED_UNMATCHED_CASES,
                    "OptSuite.Bad_1",
                ),
                ("Opt*", "-Other*", "-Bad_[12]*"),
                "--gtest_filter=Opt*:*.Opt*-OptSuite.Bad_1",
            ),
            (
                "oversized_char_class_exclusion_dropped_without_widening",
                (*_OVERSIZED_MATCHED_CASES, *_OVERSIZED_BAD_CHAR_CLASS_CASES),
                ("Opt*", "-Bad_[12]*"),
                "--gtest_filter=Opt*:*.Opt*",
            ),
            (
                "negative_only_leaf_glob_unclosed_bracket_and_foreign_colon_guard",
                (*_OVERSIZED_MATCHED_CASES, *_OVERSIZED_SLOW_CASES),
                ("-Slow*", "-Bad_[!]_1", "-ns::Case*"),
                "--gtest_filter=-Slow*:*.Slow*:Bad_[!]_1:*.Bad_[!]_1",
            ),
            (
                "combined_positive_and_negative",
                (*_OVERSIZED_MATCHED_CASES, *_OVERSIZED_SLOW_CASES),
                ("Opt*", "-Slow*", "-Suite.Bad*"),
                "--gtest_filter=Opt*:*.Opt*-Slow*:*.Slow*:Suite.Bad*",
            ),
        )
    )
    def test_build_gtest_filter_arg_oversized_fallback(
        self,
        _name: str,
        all_cases: Sequence[str],
        filters: Sequence[str],
        expected: str,
    ) -> None:
        self.assertSequenceEqual(
            host_runner.GTestRunner("gtest").build_filter_args(
                all_cases, filters
            ),
            (expected,),
        )
        self.assertSequenceEqual(
            host_runner.GTestRunner("gunit").build_filter_args(
                all_cases, filters
            ),
            (expected.replace("--gtest_filter=", "--gunit_filter=", 1),),
        )

    def test_detect_elf_gtest_runner_mmap_markers_and_magic(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = pathlib.Path(tmp)
            zxtest_elf = tmp_dir / "zxtest_elf"
            zxtest_elf.write_bytes(
                b"\x7fELF" + (b"\x00" * 20) + b"_ZN6zxtest6Runner\x00"
            )
            # Compat gunit binaries may also link InitGoogleTest; gunit must win.
            gunit_compat_elf = tmp_dir / "gunit_compat_elf"
            gunit_compat_elf.write_bytes(
                b"\x7fELF"
                + (b"\x00" * 20)
                + b"InitGoogleTest\x00InitGoogleUnit\x00"
            )
            unmarked_elf = tmp_dir / "unmarked_elf"
            unmarked_elf.write_bytes(b"\x7fELF" + (b"\x00" * 80))
            empty_file = tmp_dir / "empty_file"
            empty_file.write_bytes(b"")
            three_byte_elf = tmp_dir / "three_byte_elf"
            three_byte_elf.write_bytes(b"\x7fEL")
            four_byte_elf = tmp_dir / "four_byte_elf"
            four_byte_elf.write_bytes(b"\x7fELF")
            dir_entry = tmp_dir / "dir_entry"
            dir_entry.mkdir()
            unreadable_elf = tmp_dir / "unreadable_elf"
            unreadable_elf.write_bytes(b"\x7fELF--gtest_filter\x00")
            unreadable_elf.chmod(0o000)
            non_elf_with_marker = tmp_dir / "script.sh"
            non_elf_with_marker.write_bytes(b"#!/bin/sh\n--gtest_filter\n")
            symlink_elf = tmp_dir / "symlink_elf"
            symlink_elf.symlink_to(zxtest_elf)
            fifo_entry = tmp_dir / "fifo_entry"
            os.mkfifo(fifo_entry)

            try:
                self.assertEqual(
                    host_runner._detect_elf_gtest_runner(zxtest_elf),
                    host_runner.GTestRunner("gtest"),
                )
                self.assertEqual(
                    host_runner._detect_elf_gtest_runner(symlink_elf),
                    host_runner.GTestRunner("gtest"),
                )
                self.assertEqual(
                    host_runner._detect_elf_gtest_runner(gunit_compat_elf),
                    host_runner.GTestRunner("gunit"),
                )
                fifo_mock = mock.create_autospec(
                    pathlib.Path, instance=True, spec_set=True
                )
                fifo_mock.is_file.side_effect = fifo_entry.is_file
                fifo_mock.open.side_effect = AssertionError(
                    "FIFO must not be opened"
                )
                self.assertIsNone(
                    host_runner._detect_elf_gtest_runner(fifo_mock)
                )
                for non_matching in (
                    unmarked_elf,
                    empty_file,
                    three_byte_elf,
                    four_byte_elf,
                    dir_entry,
                    non_elf_with_marker,
                ):
                    self.assertIsNone(
                        host_runner._detect_elf_gtest_runner(non_matching)
                    )
                if os.geteuid() != 0:
                    self.assertIsNone(
                        host_runner._detect_elf_gtest_runner(unreadable_elf)
                    )
            finally:
                unreadable_elf.chmod(0o600)

        # Match fnmatchcase bracket semantics: [!a] negates, [^a] is literal ^ or a.
        self.assertEqual(
            host_runner._glob_segment_to_go_regex("sub_[!a]"), "^sub_[^a]$"
        )
        self.assertEqual(
            host_runner._glob_segment_to_go_regex("sub_[^a]"), r"^sub_[\^a]$"
        )

    @parameterized.expand(_DETECT_CASES)
    def test_detect_host_test_runner(
        self, _name: str, case: _DetectCase
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            _write_fixture_files(pathlib.Path(tmp), case.files)
            actual = host_runner.detect_host_test_runner(
                _make_host_test(
                    case.rel_path,
                    list_cases_argument=case.list_arg,
                    execution_entry=case.execution,
                ),
                tmp,
            )
            self.assertEqual(actual, case.expected)

    def test_is_mobly_property_and_corrupt_or_oversized_pyz(self) -> None:
        self.assertTrue(host_runner.MoblyRunner().is_mobly)
        for non_mobly in (
            host_runner.PythonUnittestRunner(),
            host_runner.RustRunner(),
            host_runner.GoRunner(),
            host_runner.GTestRunner("gtest"),
        ):
            self.assertFalse(non_mobly.is_mobly)
        with self.assertRaises(AttributeError):
            setattr(host_runner.MoblyRunner(), "is_mobly", False)

        with tempfile.TemporaryDirectory() as tmp:
            out_dir = pathlib.Path(tmp)
            valid_pyz = bytearray(
                _make_pyz_bytes("import unittest\nunittest.main()\n" * 10)
            )
            # 1. Corrupt deflate payload -> zlib.error
            corrupt_deflate = bytearray(valid_pyz)
            local_name_len = struct.unpack_from("<H", corrupt_deflate, 26)[0]
            local_extra_len = struct.unpack_from("<H", corrupt_deflate, 28)[0]
            data_offset = 30 + local_name_len + local_extra_len
            corrupt_deflate[data_offset : data_offset + 6] = b"\xff" * 6

            # 2. Encrypted flag bit (general purpose bit 0) -> RuntimeError
            encrypted_pyz = bytearray(valid_pyz)
            cd_offset = encrypted_pyz.rfind(b"PK\x01\x02")
            encrypted_pyz[6] |= 0x01
            encrypted_pyz[cd_offset + 8] |= 0x01

            # 3. Unsupported compression method (99) -> NotImplementedError
            bad_method_pyz = bytearray(valid_pyz)
            struct.pack_into("<H", bad_method_pyz, 8, 99)
            struct.pack_into("<H", bad_method_pyz, cd_offset + 10, 99)

            # 4. Missing __main__.py -> KeyError
            no_main_buf = io.BytesIO()
            with zipfile.ZipFile(no_main_buf, "w") as zf:
                zf.writestr("other.py", "unittest.main()\n")

            # 5. Oversized __main__.py (> 64 KiB)
            oversized_pyz = _make_pyz_bytes("unittest.main()\n" + ("#" * 70000))

            for idx, payload in enumerate(
                (
                    bytes(corrupt_deflate),
                    bytes(encrypted_pyz),
                    bytes(bad_method_pyz),
                    no_main_buf.getvalue(),
                    oversized_pyz,
                    b"not a zip archive",
                )
            ):
                name = f"bad_{idx}"
                (out_dir / f"{name}.pyz").write_bytes(payload)
                (out_dir / f"{name}.sh").write_text(_gn_py_wrapper(name))
                self.assertFalse(
                    host_runner._pyz_uses_unittest_main(out_dir / f"{name}.pyz")
                )
                self.assertIsNone(
                    host_runner.detect_host_test_runner(
                        _make_host_test(
                            f"{name}.sh",
                            list_cases_argument="list_host_python_unittests",
                        ),
                        tmp,
                    )
                )

            # Exact 64 KiB boundary & invalid UTF-8 bytes still decode and match.
            exact_prefix = b"# \xff\xfe"
            exact_suffix = b"\nunittest.main()\n"
            exact_src = (
                exact_prefix
                + b"#"
                * (
                    host_runner._MAX_WRAPPER_SCRIPT_BYTES
                    - len(exact_prefix)
                    - len(exact_suffix)
                )
                + exact_suffix
            )
            exact_buf = io.BytesIO()
            with zipfile.ZipFile(
                exact_buf, "w", compression=zipfile.ZIP_DEFLATED
            ) as zf:
                zf.writestr("__main__.py", exact_src)
            exact_pyz = out_dir / "exact_64k.pyz"
            exact_pyz.write_bytes(exact_buf.getvalue())
            self.assertTrue(host_runner._pyz_uses_unittest_main(exact_pyz))

            class _TruncatedZipFile(zipfile.ZipFile):
                def read(
                    self,
                    name: str | zipfile.ZipInfo,
                    pwd: bytes | None = None,
                ) -> bytes:
                    raise EOFError("truncated")

            with mock.patch.object(
                host_runner,
                "zipfile",
                autospec=True,
                spec_set=True,
                wraps=zipfile,
            ) as mock_zipfile:
                mock_zipfile.ZipFile = _TruncatedZipFile
                mock_zipfile.BadZipFile = zipfile.BadZipFile
                mock_zipfile.LargeZipFile = zipfile.LargeZipFile
                self.assertFalse(host_runner._pyz_uses_unittest_main(exact_pyz))

            # Directory & FIFO must return False without opening ZipFile.
            (out_dir / "dir_target.pyz").mkdir()
            fifo_pyz = out_dir / "fifo_target.pyz"
            os.mkfifo(fifo_pyz)
            with mock.patch.object(
                host_runner,
                "zipfile",
                autospec=True,
                spec_set=True,
                wraps=zipfile,
            ) as mock_zipfile:
                mock_zipfile.BadZipFile = zipfile.BadZipFile
                mock_zipfile.LargeZipFile = zipfile.LargeZipFile
                mock_zipfile.ZipFile.side_effect = AssertionError(
                    "non-file must not be opened"
                )
                self.assertFalse(
                    host_runner._pyz_uses_unittest_main(
                        out_dir / "dir_target.pyz"
                    )
                )
                self.assertFalse(host_runner._pyz_uses_unittest_main(fifo_pyz))

            # Unreadable regular .pyz file exercises OSError handling.
            unreadable_pyz = out_dir / "unreadable.pyz"
            unreadable_pyz.write_bytes(bytes(valid_pyz))
            unreadable_pyz.chmod(0o000)
            try:
                if os.geteuid() != 0:
                    self.assertFalse(
                        host_runner._pyz_uses_unittest_main(unreadable_pyz)
                    )
            finally:
                unreadable_pyz.chmod(0o600)

    def test_parse_list_output_ansi_crlf_noise_and_gtest_delimiter_sanitization(
        self,
    ) -> None:
        self.assertSequenceEqual(
            host_runner.MoblyRunner().parse_list_output(
                "\x1b[32m==========>   <==========\x1b[0m\r\n"
                "ignored_under_empty_class\r\n"
                "\x1b]0;title\x07\x1b[1;32m==========> RealSuite <==========\x1b[0m\r\n"
                "  \x1b[36mtest_alpha\x1b[0m  \r\n"
                "noise with spaces\r\n"
                "test_alpha\r\n"
                "\x1b]8;;https://example.com\x1b\\\x1b[1 qtest_beta\x1b]8;;\x1b\\\r\n",
                include_disabled=False,
            ),
            ("test_alpha", "test_beta"),
        )
        self.assertSequenceEqual(
            host_runner.PythonUnittestRunner().parse_list_output(
                "Loading test fixtures...\r\n"
                "bare_word\r\n"
                "bad..name\r\n"
                "123bad.test_x\r\n"
                "\x1b[32mpkg.MySuite.test_one\x1b[0m\r\n"
                "pkg.MySuite.test_one\r\n"
                "\x1b[1;32mMySuite.test_two\x1b[0m\r\n",
                include_disabled=False,
            ),
            ("pkg.MySuite.test_one", "MySuite.test_two"),
        )
        self.assertSequenceEqual(
            host_runner.RustRunner().parse_list_output(
                ": test\r\n"
                "has space: test\r\n"
                "\x1b[33mmod::case_one: test\x1b[0m\r\n"
                "mod::case_one: test\r\n"
                "\x1b[?25lcase_two: test\x1b[?25h\r\n",
                include_disabled=False,
            ),
            ("mod::case_one", "case_two"),
        )
        self.assertSequenceEqual(
            host_runner.GoRunner().parse_list_output(
                "\x1b[32mTestAlpha\x1b[0m\r\nTestAlpha\r\nPASS\r\n\x1b[1;34mBenchmarkOne\x1b[0m\r\n",
                include_disabled=False,
            ),
            ("TestAlpha", "BenchmarkOne"),
        )
        self.assertSequenceEqual(
            host_runner.GTestRunner("gtest").parse_list_output(
                "\x1b]0;gt\x07\x1b[1mSuite.\x1b[0m\r\n"
                "  \x1b]8;;https://example.com\x1b\\\x1b[32mCaseA\x1b[0m\x1b]8;;\x1b\\\r\n"
                "  CaseA\r\n  \x1b]0;a\x07CaseB  # \x07\r\n",
                include_disabled=False,
            ),
            ("Suite.CaseA", "Suite.CaseB"),
        )
        self.assertSequenceEqual(
            host_runner._filter_test_cases(
                ("Suite.A", "Suite.A", "Suite.B"), ("Suite.*",)
            ),
            ("Suite.A", "Suite.B"),
        )

        # Delimiter-bearing GoogleTest case names sanitize ':' and '-' and exclude colliding cases.
        gtest = host_runner.GTestRunner("gtest")
        self.assertSequenceEqual(
            gtest.build_filter_args(
                ("Suite.Case-1", "Suite.Other"), ("Case-1",)
            ),
            ("--gtest_filter=Suite.Case?1",),
        )
        self.assertSequenceEqual(
            gtest.build_filter_args(
                ("Suite.Case-1", "Suite.Case_1"), ("Case-1",)
            ),
            ("--gtest_filter=Suite.Case?1-Suite.Case_1",),
        )
        self.assertSequenceEqual(
            gtest.build_filter_args(
                (*_OVERSIZED_MATCHED_CASES, "Suite.Dash-Unmatched"),
                ("Opt*",),
            ),
            ("--gtest_filter=*-Suite.Dash?Unmatched",),
        )

    def test_gtest_delimiter_collision_and_length_bounds(self) -> None:
        gtest = host_runner.GTestRunner("gtest")
        # 1. Namespaced '::' colliding unmatched sibling is safely sanitized and excluded.
        self.assertSequenceEqual(
            gtest.build_filter_args(
                ("ns::Suite.Case-1", "ns::Suite.Case_1"), ("Case-1",)
            ),
            ("--gtest_filter=ns??Suite.Case?1-ns??Suite.Case_1",),
        )
        # 1b. Literal '[' in GTest case names is not a glob character class in _compile_gtest_glob.
        self.assertSequenceEqual(
            gtest.build_filter_args(
                ("Suite[ab].Case-1", "Suite[ab].Case_1", "Suitea.Case_1"),
                ("*Case-1",),
            ),
            ("--gtest_filter=Suite[ab].Case?1-Suite[ab].Case_1",),
        )
        self.assertSequenceEqual(
            gtest.build_filter_args(
                ("Suite[ab].Case*", "Suitea.Case_1", "Suite[ab].Case-1"),
                ("*Case[*]", "Suitea.Case_1"),
            ),
            ("--gtest_filter=Suite[ab].Case*:Suitea.Case_1-Suite[ab].Case?1",),
        )
        # 2. Literal '?' or '*' in matched case triggers collision check even without ':' or '-'.
        self.assertSequenceEqual(
            gtest.build_filter_args(
                ("Suite.Case?1", "Suite.Case_1"), ("Suite.Case[?]1",)
            ),
            ("--gtest_filter=Suite.Case?1-Suite.Case_1",),
        )
        self.assertSequenceEqual(
            gtest.build_filter_args(
                ("Suite.Case*1", "Suite.Case_1"), ("Suite.Case[*]1",)
            ),
            ("--gtest_filter=Suite.Case*1-Suite.Case_1",),
        )
        # 3. Unmatched case whose sanitized or wildcard pattern collides with a matched case is NOT excluded.
        self.assertSequenceEqual(
            gtest.build_filter_args(
                ("Suite.Case-1", "Suite.Case:1"), ("Case-1",)
            ),
            ("--gtest_filter=Suite.Case?1",),
        )
        self.assertSequenceEqual(
            gtest.build_filter_args(
                ("Suite.Case?1", "Suite.Case*1"), ("Suite.Case[?]1",)
            ),
            ("--gtest_filter=Suite.Case?1",),
        )
        # 4. Oversized complement falls back when an unmatched case collides after sanitization.
        colliding_unmatched = f"OptSuite.Match-0000_{'a' * 1000}"
        self.assertSequenceEqual(
            gtest.build_filter_args(
                (*_OVERSIZED_MATCHED_CASES, colliding_unmatched),
                ("OptSuite.Match_*",),
            ),
            ("--gtest_filter=OptSuite.Match_*",),
        )
        # 5. Negative fallback sanitizes safe delimiter-bearing excludes while skipping colliding ones.
        self.assertSequenceEqual(
            gtest.build_filter_args(
                (
                    *_OVERSIZED_MATCHED_CASES,
                    *_OVERSIZED_UNMATCHED_CASES,
                    "OptSuite.Bad-1",
                    colliding_unmatched,
                ),
                ("Opt*", "-Other*", "-Bad-*", "-*Match-0000*"),
            ),
            ("--gtest_filter=Opt*:*.Opt*-OptSuite.Bad?1",),
        )
        # 6. Oversized positive filter expression resets to '*' (and scopes excludes against '*').
        huge_pos_filters = tuple(
            f"HugePos_{i}_{'x' * 1000}" for i in range(140)
        )
        all_double_overflow = (
            *_OVERSIZED_MATCHED_CASES,
            *_OVERSIZED_UNMATCHED_CASES,
        )
        self.assertSequenceEqual(
            gtest.build_filter_args(
                all_double_overflow, (*huge_pos_filters, "Opt*")
            ),
            ("--gtest_filter=*",),
        )
        self.assertSequenceEqual(
            gtest.build_filter_args(
                (*all_double_overflow, "SuiteC.DropMe"),
                (*huge_pos_filters, "Opt*", "-SuiteC.DropMe"),
            ),
            ("--gtest_filter=*-SuiteC.DropMe",),
        )
        # 7. Oversized negative fallback expression is dropped to stay within _MAX_GTEST_FILTER_ARG_LENGTH.
        huge_neg_filters = tuple(
            f"-HugeNeg_{i}_{'z' * 1000}" for i in range(140)
        )
        neg_overflow_args = gtest.build_filter_args(
            (*_OVERSIZED_MATCHED_CASES, *_OVERSIZED_SLOW_CASES),
            ("Opt*", "-Slow*", *huge_neg_filters),
        )
        self.assertSequenceEqual(
            neg_overflow_args, ("--gtest_filter=Opt*:*.Opt*",)
        )
        self.assertLessEqual(
            len(neg_overflow_args[0]),
            host_runner._MAX_GTEST_FILTER_ARG_LENGTH + 20,
        )

    def test_is_multi_device_test(self) -> None:
        """Verify `--multi-device` detection across GN/Bazel wrappers and extra_args."""
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = pathlib.Path(tmp)
            _write_fixture_files(
                out_dir,
                {
                    "gn_multi.sh": (
                        "#!/bin/bash\nset -e\n"
                        "  exec env PYTHONUNBUFFERED=1 host_x64/mobly_test_parser "
                        "'host_x64/mobly_driver' '--multi-device' \"$@\"\n"
                    ),
                    "bazel_multi.sh": (
                        "#!/bin/bash\nset -e\n"
                        'cd -- "$(dirname "${BASH_SOURCE[0]}")/t.runtime_dir"\n'
                        'exec env PYTHONUNBUFFERED=1 "./mobly_test_parser" --multi-device "$@"\n'
                    ),
                    "single.sh": (
                        "#!/bin/bash\nset -e\n"
                        "# --multi-device in a comment must not match\n"
                        'exec env PYTHONUNBUFFERED=1 "./mobly_test_parser" --flag=foo--multi-device "$@"\n'
                    ),
                    "elf_bin": b"\x7fELF\x02\x01\x01\x00--multi-device\x00",
                },
            )

            def _make_e2e(path: str) -> test_list_file.Test:
                return test_list_file.Test(
                    tests_json_file.TestEntry(
                        tests_json_file.TestSection(
                            path, f"//{path}", "linux", path=path
                        ),
                        environments=[
                            tests_json_file.EnvironmentEntry(
                                dimensions=tests_json_file.DimensionsEntry(
                                    device_type="AEMU"
                                )
                            )
                        ],
                    ),
                    test_list_file.TestListEntry(path, []),
                )

            self.assertTrue(
                host_runner.is_multi_device_test(
                    _make_e2e("gn_multi.sh"), str(out_dir)
                )
            )
            self.assertTrue(
                host_runner.is_multi_device_test(
                    _make_e2e("bazel_multi.sh"), str(out_dir)
                )
            )
            self.assertFalse(
                host_runner.is_multi_device_test(
                    _make_e2e("single.sh"), str(out_dir)
                )
            )
            self.assertTrue(
                host_runner.is_multi_device_test(
                    _make_e2e("single.sh"),
                    str(out_dir),
                    extra_args=("--multi-device",),
                )
            )
            self.assertFalse(
                host_runner.is_multi_device_test(
                    _make_e2e("elf_bin"), str(out_dir)
                )
            )
            self.assertFalse(
                host_runner.is_multi_device_test(
                    _make_e2e("missing.sh"), str(out_dir)
                )
            )
            self.assertFalse(
                host_runner.is_multi_device_test(
                    _make_host_test("gn_multi.sh"),
                    str(out_dir),
                    extra_args=("--multi-device",),
                )
            )


if __name__ == "__main__":
    unittest.main()
