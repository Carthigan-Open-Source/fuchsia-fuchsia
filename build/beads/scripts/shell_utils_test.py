# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import unittest

from build.beads.scripts.shell_utils import (
    ParsedShellCommand,
    ShellCommand,
    find_command_with_tool,
)


class TestShellCommand(unittest.TestCase):
    def test_split_simple(self) -> None:
        cmd = ShellCommand("echo a && echo b")
        parts = cmd.split()
        self.assertEqual(
            parts, [ShellCommand("echo a"), ShellCommand("echo b")]
        )

    def test_split_quoted_operator(self) -> None:
        cmd = ShellCommand("echo '&&' || echo b")
        parts = cmd.split()
        self.assertEqual(
            parts, [ShellCommand("echo '&&'"), ShellCommand("echo b")]
        )

    def test_split_chained(self) -> None:
        cmd = ShellCommand("a && b || c && d")
        parts = cmd.split()
        self.assertEqual(
            parts,
            [
                ShellCommand("a"),
                ShellCommand("b"),
                ShellCommand("c"),
                ShellCommand("d"),
            ],
        )

    def test_split_custom_separators(self) -> None:
        cmd = ShellCommand("a ; b ; c")
        parts = cmd.split(separators={";"})
        self.assertEqual(
            parts, [ShellCommand("a"), ShellCommand("b"), ShellCommand("c")]
        )

    def test_unwrap_simple(self) -> None:
        cmd = ShellCommand("wrapper -- inner_cmd arg")
        unwrapped = cmd.unwrap()
        self.assertEqual(unwrapped, ShellCommand("inner_cmd arg"))

    def test_unwrap_nested(self) -> None:
        cmd = ShellCommand("w1 -- w2 -- inner")
        unwrapped = cmd.unwrap()
        self.assertEqual(unwrapped, ShellCommand("w2 -- inner"))

    def test_unwrap_with_flags(self) -> None:
        cmd = ShellCommand("wrapper --opt -- inner --flag")
        unwrapped = cmd.unwrap()
        self.assertEqual(unwrapped, ShellCommand("inner --flag"))

    def test_unwrap_quotes(self) -> None:
        cmd = ShellCommand("wrapper -- 'inner --foo'")
        unwrapped = cmd.unwrap()
        self.assertEqual(unwrapped, ShellCommand("'inner --foo'"))

    def test_unwrap_empty_after_separator(self) -> None:
        cmd = ShellCommand("wrapper --")
        unwrapped = cmd.unwrap()
        self.assertEqual(unwrapped, ShellCommand(""))

    def test_unwrap_no_separator(self) -> None:
        cmd = ShellCommand("echo hello")
        self.assertIsNone(cmd.unwrap())

    def test_parse_simple(self) -> None:
        cmd = ShellCommand("cmd arg")
        parsed = cmd.parse()
        self.assertEqual(parsed, ParsedShellCommand({}, "cmd", ["arg"]))

    def test_parse_with_env(self) -> None:
        cmd = ShellCommand("VAR=1 cmd")
        parsed = cmd.parse()
        self.assertEqual(parsed, ParsedShellCommand({"VAR": "1"}, "cmd", []))

    def test_parse_complex(self) -> None:
        cmd = ShellCommand("VAR=1 ../path/to/cmd --flag")
        parsed = cmd.parse()
        self.assertEqual(
            parsed,
            ParsedShellCommand({"VAR": "1"}, "../path/to/cmd", ["--flag"]),
        )

    def test_parse_quoted_env(self) -> None:
        cmd = ShellCommand('VAR="a b" cmd')
        parsed = cmd.parse()
        self.assertEqual(parsed, ParsedShellCommand({"VAR": "a b"}, "cmd", []))

    def test_parse_env_only(self) -> None:
        cmd = ShellCommand("A=B C=D")
        parsed = cmd.parse()
        self.assertEqual(
            parsed, ParsedShellCommand({"A": "B", "C": "D"}, "", [])
        )

    def test_parse_python_simple(self) -> None:
        cmd = ShellCommand("python3 script.py arg")
        parsed = cmd.parse()
        self.assertEqual(parsed, ParsedShellCommand({}, "script.py", ["arg"]))

    def test_fuchsia_vendored_python(self) -> None:
        cmd = ShellCommand("fuchsia-vendored-python script.py arg")
        parsed = cmd.parse()
        self.assertEqual(parsed, ParsedShellCommand({}, "script.py", ["arg"]))

    def test_parse_python_with_flags(self) -> None:
        cmd = ShellCommand("python3 -u script.py arg")
        parsed = cmd.parse()
        self.assertEqual(parsed, ParsedShellCommand({}, "script.py", ["arg"]))

    def test_parse_python_absolute_path(self) -> None:
        cmd = ShellCommand("/usr/bin/python3 script.py")
        parsed = cmd.parse()
        self.assertEqual(parsed, ParsedShellCommand({}, "script.py", []))

    def test_parse_python_no_script(self) -> None:
        # Fallback to python as tool if no .py script found
        cmd = ShellCommand("python3 -c code")
        parsed = cmd.parse()
        self.assertEqual(
            parsed, ParsedShellCommand({}, "python3", ["-c", "code"])
        )


class TestFindCommandWithTool(unittest.TestCase):
    def test_find_simple(self) -> None:
        cmd = ShellCommand("my_tool arg")
        found = find_command_with_tool([cmd], "my_tool")
        self.assertEqual(found, cmd)

    def test_find_wrapped(self) -> None:
        cmd = ShellCommand("wrapper -- my_tool arg")
        found = find_command_with_tool([cmd], "my_tool")
        self.assertEqual(found, ShellCommand("my_tool arg"))

    def test_find_in_list(self) -> None:
        cmd1 = ShellCommand("other_tool arg")
        cmd2 = ShellCommand("my_tool arg")
        found = find_command_with_tool([cmd1, cmd2], "my_tool")
        self.assertEqual(found, cmd2)

    def test_find_wrapped_in_list(self) -> None:
        cmd1 = ShellCommand("other_tool arg")
        cmd2 = ShellCommand("wrapper -- my_tool arg")
        found = find_command_with_tool([cmd1, cmd2], "my_tool")
        self.assertEqual(found, ShellCommand("my_tool arg"))

    def test_not_found(self) -> None:
        cmd = ShellCommand("other_tool arg")
        self.assertIsNone(find_command_with_tool([cmd], "my_tool"))

    def test_python_script(self) -> None:
        cmd = ShellCommand("python3 script.py arg")
        found = find_command_with_tool([cmd], "script.py")
        self.assertEqual(found, cmd)

    def test_python_script_wrapped(self) -> None:
        cmd = ShellCommand("wrapper -- python3 script.py arg")
        found = find_command_with_tool([cmd], "script.py")
        self.assertEqual(found, ShellCommand("python3 script.py arg"))

    def test_find_multi_wrapped(self) -> None:
        cmd = ShellCommand("wrapper1 -- wrapper2 -- my_tool arg")
        found = find_command_with_tool([cmd], "my_tool")
        self.assertEqual(found, ShellCommand("my_tool arg"))

    def test_parse_and_find_env_trampolines(self) -> None:
        cmd = ShellCommand("/usr/bin/env FOO=1 BAR=2 rustc --crate-type=bin")
        self.assertEqual(
            cmd.parse(),
            ParsedShellCommand(
                {"FOO": "1", "BAR": "2"}, "rustc", ["--crate-type=bin"]
            ),
        )
        self.assertEqual(find_command_with_tool([cmd], "rustc"), cmd)

        cmd_ignore = ShellCommand("OUTER=1 env -i BAR=2 /path/to/rustc main.rs")
        self.assertEqual(
            cmd_ignore.parse(),
            ParsedShellCommand(
                {"BAR": "2"},
                "/path/to/rustc",
                ["main.rs"],
                ignore_inherited_env=True,
            ),
        )

        cmd_unset = ShellCommand(
            "KEEP=1 DROP=1 env -u DROP --unset=OTHER BAR=2 rustc main.rs"
        )
        self.assertEqual(
            cmd_unset.parse(),
            ParsedShellCommand(
                {"KEEP": "1", "BAR": "2"},
                "rustc",
                ["main.rs"],
                unset_env_vars=("DROP", "OTHER"),
            ),
        )

        cmd_dash = ShellCommand("OUTER=1 env - FOO=1 tool --flag")
        self.assertEqual(
            cmd_dash.parse(),
            ParsedShellCommand(
                {"FOO": "1"},
                "tool",
                ["--flag"],
                ignore_inherited_env=True,
            ),
        )

        cmd_opts_stop = ShellCommand("env FOO=1 -u BAR")
        self.assertEqual(
            cmd_opts_stop.parse(),
            ParsedShellCommand(
                {"FOO": "1"},
                "-u",
                ["BAR"],
            ),
        )

        cmd_chdir = ShellCommand("env -C /work/dir rustc main.rs")
        self.assertEqual(
            cmd_chdir.parse(),
            ParsedShellCommand({}, "rustc", ["main.rs"]),
        )
        self.assertEqual(
            find_command_with_tool([cmd_chdir], "rustc"), cmd_chdir
        )

        cmd_long_chdir = ShellCommand("env --chdir=/work/dir rustc main.rs")
        self.assertEqual(
            cmd_long_chdir.parse(),
            ParsedShellCommand({}, "rustc", ["main.rs"]),
        )

        cmd_combined_iu = ShellCommand(
            "OUTER=1 env -iu OUTER KEEP=2 rustc main.rs"
        )
        self.assertEqual(
            cmd_combined_iu.parse(),
            ParsedShellCommand(
                {"KEEP": "2"},
                "rustc",
                ["main.rs"],
                ignore_inherited_env=True,
                unset_env_vars=("OUTER",),
            ),
        )

        cmd_combined_ic = ShellCommand(
            "OUTER=1 env -iC /work/dir FOO=1 rustc main.rs"
        )
        self.assertEqual(
            cmd_combined_ic.parse(),
            ParsedShellCommand(
                {"FOO": "1"},
                "rustc",
                ["main.rs"],
                ignore_inherited_env=True,
            ),
        )

        cmd_split_string = ShellCommand(
            'env -S "FOO=1 rustc --crate-type=bin" main.rs'
        )
        self.assertEqual(
            cmd_split_string.parse(),
            ParsedShellCommand(
                {"FOO": "1"},
                "rustc",
                ["--crate-type=bin", "main.rs"],
            ),
        )

        # unwrap() expands env -S/--split-string, skips env's own `--`, and
        # stops python .py heuristic scanning at `--`.
        wrapped_split = ShellCommand(
            "env -S 'FOO=1 wrapper.sh -- rustc main.rs'"
        )
        self.assertEqual(wrapped_split.unwrap(), ShellCommand("rustc main.rs"))
        self.assertEqual(
            find_command_with_tool([wrapped_split], "rustc"),
            ShellCommand("rustc main.rs"),
        )
        self.assertIsNone(ShellCommand("env -- FOO=1 rustc main.rs").unwrap())
        self.assertEqual(
            ShellCommand(
                "python3 binary_wrapper -- python3 inner.py arg"
            ).unwrap(),
            ShellCommand("python3 inner.py arg"),
        )


if __name__ == "__main__":
    unittest.main()
