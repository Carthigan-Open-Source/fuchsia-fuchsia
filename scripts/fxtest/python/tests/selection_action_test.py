# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import unittest
from collections.abc import Sequence

import selection_action
from parameterized import parameterized


class TestSelectionAction(unittest.TestCase):
    def _make_parser(self, use_invalid_action: bool) -> argparse.ArgumentParser:
        flag_action: type[argparse.Action] = (
            selection_action.InvalidAction
            if use_invalid_action
            else selection_action.SelectionAction
        )
        parser = argparse.ArgumentParser(
            exit_on_error=False, allow_abbrev=False
        )
        parser.add_argument(
            selection_action.END_OPT_SENTINEL,
            action=selection_action.EndOptAction,
        )
        parser.add_argument("-v", "--verbose", action="store_true")
        parser.add_argument(
            "-f", "--filter", action="append", default=[], dest="filters"
        )
        parser.add_argument(
            "--opt-num", nargs="?", type=int, const=1, default=None
        )
        parser.add_argument("--levels", nargs="*", default=[])
        parser.add_argument("--required-items", nargs="+", default=[])
        for short_flag, long_flag in (
            ("-p", "--package"),
            ("-c", "--component"),
            ("-a", "--and"),
        ):
            parser.add_argument(
                short_flag,
                long_flag,
                action=flag_action,
                nargs=0,
                default=argparse.SUPPRESS,
                dest="option",
            )
        parser.add_argument(
            "option",
            action=selection_action.SelectionAction,
            nargs="*",
            default=[],
        )
        return parser

    @parameterized.expand(
        [
            (
                "interleaved_flags",
                False,
                [
                    "-p",
                    "one",
                    "two",
                    "-c",
                    "three",
                    "-a",
                    "four",
                    "--and",
                    "five",
                ],
                [
                    "--package",
                    "one",
                    "two",
                    "--component",
                    "three",
                    "--and",
                    "four",
                    "--and",
                    "five",
                ],
            ),
            (
                "equals_syntax_and_dash_prefixed_operands",
                True,
                [
                    "--package=one",
                    "-p=two",
                    "--component=three",
                    "-c=four",
                    "--package=--and",
                    "-p=-a",
                    "--package=--help",
                    "-p=-v",
                    "__AND_____",
                ],
                [
                    "--package",
                    "one",
                    "--package",
                    "two",
                    "--component",
                    "three",
                    "--component",
                    "four",
                    "--package",
                    "--and",
                    "--package",
                    "-a",
                    "--package",
                    "--help",
                    "--package",
                    "-v",
                    "__AND_____",
                ],
            ),
            (
                "short_flag_clusters_with_zero_arg_booleans",
                True,
                ["-vp", "one", "-va", "-vc=-v"],
                [
                    "--package",
                    "one",
                    "--and",
                    "--component",
                    "-v",
                ],
            ),
            (
                "empty_args_initializes_empty_list",
                True,
                [],
                [],
            ),
        ]
    )
    def test_selection_action(
        self,
        _name: str,
        use_invalid_action: bool,
        cli_args: Sequence[str],
        expected: Sequence[str],
    ) -> None:
        parser = self._make_parser(use_invalid_action=use_invalid_action)
        parsed = parser.parse_intermixed_args(
            selection_action.SelectionAction.preprocess_args(
                cli_args,
                zero_arg_short_flags=frozenset({"v"}),
                parser=parser,
            )
        )
        self.assertSequenceEqual(parsed.option, expected)
        if "-p=-v" in cli_args:
            self.assertFalse(parsed.verbose)
        if "-vp" in cli_args:
            self.assertTrue(parsed.verbose)

    def test_parser_aware_variadic_and_value_options(self) -> None:
        parser = self._make_parser(use_invalid_action=True)
        self.assertNotIn(
            selection_action.END_OPT_SENTINEL, parser.format_help()
        )

        for cli_args, expected_sel, expected_levels in (
            (
                ["--levels", "WARN", "-p", "pkg"],
                ("--package", "pkg"),
                ("WARN",),
            ),
            (
                ["--levels", "WARN", "-p=pkg"],
                ("--package", "pkg"),
                ("WARN",),
            ),
            (["--levels", "-p", "pkg"], ("--package", "pkg"), ()),
            (
                ["--levels", "WARN", "-vp", "pkg"],
                ("--package", "pkg"),
                ("WARN",),
            ),
            (
                ["--levels", "__PACKAGE_____", "-c", "comp"],
                ("--component", "comp"),
                ("__PACKAGE_____",),
            ),
        ):
            with self.subTest(cli_args=cli_args):
                parsed = parser.parse_intermixed_args(
                    selection_action.SelectionAction.preprocess_args(
                        cli_args,
                        zero_arg_short_flags=frozenset({"v"}),
                        parser=parser,
                    )
                )
                self.assertSequenceEqual(parsed.option, expected_sel)
                self.assertSequenceEqual(parsed.levels, expected_levels)
                self.assertNotIn("_fxtest_end_opt", vars(parsed))

        opt_const = parser.parse_intermixed_args(
            selection_action.SelectionAction.preprocess_args(
                ["--opt-num", "-p", "pkg"], parser=parser
            )
        )
        self.assertEqual(opt_const.opt_num, 1)
        self.assertSequenceEqual(opt_const.option, ["--package", "pkg"])

        opt_explicit = parser.parse_intermixed_args(
            selection_action.SelectionAction.preprocess_args(
                ["--opt-num", "3", "__PACKAGE_____"], parser=parser
            )
        )
        self.assertEqual(opt_explicit.opt_num, 3)
        self.assertSequenceEqual(opt_explicit.option, ["__PACKAGE_____"])

        plus_ok = parser.parse_intermixed_args(
            selection_action.SelectionAction.preprocess_args(
                ["--required-items", "alpha", "-p", "pkg"], parser=parser
            )
        )
        self.assertSequenceEqual(plus_ok.required_items, ["alpha"])
        self.assertSequenceEqual(plus_ok.option, ["--package", "pkg"])

        literal_vals = parser.parse_intermixed_args(
            selection_action.SelectionAction.preprocess_args(
                [
                    "--filter",
                    "__PACKAGE_____",
                    "-vf",
                    "__LITERAL_____x",
                    "sel_one",
                ],
                zero_arg_short_flags=frozenset({"v"}),
                parser=parser,
            )
        )
        self.assertTrue(literal_vals.verbose)
        self.assertSequenceEqual(
            literal_vals.filters, ["__PACKAGE_____", "__LITERAL_____x"]
        )
        self.assertSequenceEqual(literal_vals.option, ["sel_one"])

    def test_preprocess_preserves_double_dash_tail_verbatim(self) -> None:
        raw = ["-p", "pkg", "--", "-c", "comp", "--and=keep", "-a"]
        preprocessed = selection_action.SelectionAction.preprocess_args(raw)
        self.assertSequenceEqual(
            preprocessed[-5:],
            ["--", "-c", "comp", "--and=keep", "-a"],
        )

    def test_selection_action_does_not_mutate_default_list(self) -> None:
        default_items = ["preset"]
        parser = argparse.ArgumentParser(exit_on_error=False)
        parser.add_argument(
            "option",
            action=selection_action.SelectionAction,
            nargs="*",
            default=default_items,
        )
        first = parser.parse_intermixed_args(["one"])
        second = parser.parse_intermixed_args(["two"])
        self.assertSequenceEqual(default_items, ["preset"])
        self.assertSequenceEqual(first.option, ["preset", "one"])
        self.assertSequenceEqual(second.option, ["preset", "two"])

    @parameterized.expand(
        [
            ("unpreprocessed_short_p", ["-p"], False),
            ("and_with_equals", ["--and=five"], True),
            ("short_a_with_equals", ["-a=six"], True),
            ("clustered_va_with_equals", ["-va=six"], True),
            ("ambiguous_cluster_pc", ["-pc", "foo"], True),
            ("ambiguous_cluster_pa", ["-pa", "foo"], True),
            ("abbreviated_long_pack", ["--pack", "foo"], True),
            ("missing_one_arg_before_p", ["--filter", "-p", "foo"], True),
            ("missing_one_arg_before_a", ["--filter", "-a"], True),
            (
                "missing_plus_arg_before_p",
                ["--required-items", "-p", "x"],
                True,
            ),
            ("raw_end_opt_sentinel", [selection_action.END_OPT_SENTINEL], True),
        ]
    )
    def test_invalid_or_ambiguous_forms_raise_argument_error(
        self, _name: str, cli_args: Sequence[str], preprocess: bool
    ) -> None:
        parser = self._make_parser(use_invalid_action=True)
        with self.assertRaises(argparse.ArgumentError):
            tokens = (
                selection_action.SelectionAction.preprocess_args(
                    cli_args,
                    zero_arg_short_flags=frozenset({"v"}),
                    parser=parser,
                )
                if preprocess
                else cli_args
            )
            parser.parse_intermixed_args(tokens)
