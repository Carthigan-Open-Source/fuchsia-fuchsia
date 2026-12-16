# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import dataclasses
import os
import shlex
import typing as T
from collections.abc import Sequence

# Default separators to split shell commands by.
_DEFAULT_SPLIT_SEPARATORS = {"&&", "||"}


def _split_by_separators(
    cmd_str: str, separators: set[str] = _DEFAULT_SPLIT_SEPARATORS
) -> list[str]:
    """Splits the command string by unquoted separators.

    Returns a list of strings (the chunks) and separators.

    Example:
        _split_by_separators("echo a && echo b") == ['echo a', '&&', 'echo b']
    """

    # Use shlex in non-posix mode to preserve quotes, ensuring we can distinguish
    # '&&' (quoted string) from && (operator).
    #
    # NOTE: In this case we can't have punctuation_chars=True, because it will
    # split on parentheses, which are used in target labels. For example the
    # following command would be split incorrectly:
    #
    #   --remote-flag=--label='//tools/create:create_bin.actual(//build/toolchain:host_x64)'
    #
    lexer = shlex.shlex(cmd_str, posix=False, punctuation_chars=False)
    lexer.whitespace_split = True

    chunks = []
    current_chunk: list[str] = []

    for token in lexer:
        if token in separators:
            if current_chunk:
                chunks.append(" ".join(current_chunk))
                current_chunk = []
            chunks.append(token)
        else:
            current_chunk.append(token)

    if current_chunk:
        chunks.append(" ".join(current_chunk))

    return chunks


class ShellCommand:
    """Represents a shell command."""

    def __init__(self, command: str | list[str]):
        if isinstance(command, list):
            self._str = shlex.join(command)
        else:
            self._str = command

    def __str__(self) -> str:
        return self._str

    def __repr__(self) -> str:
        return f"ShellCommand({self._str!r})"

    def __eq__(self, other: object) -> bool:
        if not isinstance(other, ShellCommand):
            return NotImplemented
        return self._str == other._str

    def split(
        self, separators: set[str] = _DEFAULT_SPLIT_SEPARATORS
    ) -> list[ShellCommand]:
        """Splits the command by top-level && and || separators.

        Returns separated subcommands as ShellCommand objects. Separators are dropped.
        """
        chunks = _split_by_separators(self._str, separators)
        result: list[ShellCommand] = []
        for chunk in chunks:
            if chunk in separators:
                continue
            else:
                result.append(ShellCommand(chunk))
        return result

    def unwrap(self) -> T.Optional[ShellCommand]:
        """Unwraps the command by stripping the first wrapper script.

        Parses outer `env` trampolines (including `env -S` / `--split-string`)
        and looks for the first `--` argument passed to the wrapper tool,
        returning everything after it.
        """
        parsed = self.parse()
        if parsed.tool == "--":
            inner_tokens = parsed.args
        else:
            try:
                idx = parsed.args.index("--")
            except ValueError:
                return None
            inner_tokens = parsed.args[idx + 1 :]

        if not inner_tokens:
            return ShellCommand("")

        return ShellCommand(inner_tokens)

    def parse(self) -> ParsedShellCommand:
        """Parses the command into env vars, tool, and args.

        This uses a heuristic where the first token that doesn't contain '=' is
        considered the tool. Everything before it is environment variables.

        If the tool is a python interpreter, we heuristically look for the first
        argument ending in .py and treat that as the tool.
        """
        tokens = shlex.split(self._str)

        env_vars: dict[str, str] = {}
        tool: str | None = None
        args: list[str] = []
        ignore_inherited_env = False
        unset_env_vars: list[str] = []

        idx = 0
        while idx < len(tokens):
            token = tokens[idx]
            varname, sep, value = token.partition("=")
            if (
                sep == "="
                and varname
                and not varname.startswith("-")
                and all(c.isalnum() or c == "_" for c in varname)
                and not varname[0].isdigit()
            ):
                env_vars[varname] = value
                idx += 1
                continue

            if os.path.basename(token) == "env":
                idx += 1
                parsing_env_opts = True
                while idx < len(tokens):
                    env_tok = tokens[idx]
                    if parsing_env_opts:
                        if env_tok == "--":
                            parsing_env_opts = False
                            idx += 1
                            continue
                        if env_tok in ("-", "-i", "--ignore-environment"):
                            ignore_inherited_env = True
                            env_vars.clear()
                            unset_env_vars.clear()
                            idx += 1
                            continue
                        if env_tok in (
                            "--null",
                            "--debug",
                            "--default-signal",
                            "--ignore-signal",
                            "--block-signal",
                        ) or env_tok.startswith(
                            (
                                "--default-signal=",
                                "--ignore-signal=",
                                "--block-signal=",
                            )
                        ):
                            idx += 1
                            continue
                        if env_tok == "--unset":
                            if idx + 1 < len(tokens):
                                unset_var = tokens[idx + 1]
                                env_vars.pop(unset_var, None)
                                unset_env_vars.append(unset_var)
                                idx += 2
                            else:
                                idx += 1
                            continue
                        if env_tok.startswith("--unset="):
                            unset_var = env_tok[len("--unset=") :]
                            env_vars.pop(unset_var, None)
                            unset_env_vars.append(unset_var)
                            idx += 1
                            continue
                        if env_tok in ("--chdir", "--argv0"):
                            idx += 2 if idx + 1 < len(tokens) else 1
                            continue
                        if env_tok.startswith(("--chdir=", "--argv0=")):
                            idx += 1
                            continue
                        if env_tok == "--split-string":
                            if idx + 1 < len(tokens):
                                tokens[idx : idx + 2] = shlex.split(
                                    tokens[idx + 1]
                                )
                            else:
                                idx += 1
                            continue
                        if env_tok.startswith("--split-string="):
                            split_val = env_tok[len("--split-string=") :]
                            tokens[idx : idx + 1] = shlex.split(split_val)
                            continue
                        if (
                            env_tok.startswith("-")
                            and not env_tok.startswith("--")
                            and len(env_tok) > 1
                        ):
                            chars = env_tok[1:]
                            j = 0
                            consumed = False
                            while j < len(chars):
                                ch = chars[j]
                                if ch in ("i", "-"):
                                    ignore_inherited_env = True
                                    env_vars.clear()
                                    unset_env_vars.clear()
                                    j += 1
                                elif ch in ("0", "v"):
                                    j += 1
                                elif ch == "u":
                                    if j + 1 < len(chars):
                                        unset_var = chars[j + 1 :]
                                        idx += 1
                                    elif idx + 1 < len(tokens):
                                        unset_var = tokens[idx + 1]
                                        idx += 2
                                    else:
                                        unset_var = ""
                                        idx += 1
                                    if unset_var:
                                        env_vars.pop(unset_var, None)
                                        unset_env_vars.append(unset_var)
                                    consumed = True
                                    break
                                elif ch in ("C", "P", "a"):
                                    if j + 1 < len(chars):
                                        idx += 1
                                    elif idx + 1 < len(tokens):
                                        idx += 2
                                    else:
                                        idx += 1
                                    consumed = True
                                    break
                                elif ch == "S":
                                    if j + 1 < len(chars):
                                        split_val = chars[j + 1 :]
                                        next_idx = idx + 1
                                    elif idx + 1 < len(tokens):
                                        split_val = tokens[idx + 1]
                                        next_idx = idx + 2
                                    else:
                                        split_val = ""
                                        next_idx = idx + 1
                                    tokens[idx:next_idx] = shlex.split(
                                        split_val
                                    )
                                    consumed = True
                                    break
                                else:
                                    j += 1
                            if not consumed:
                                idx += 1
                            continue
                    ev_name, ev_sep, ev_val = env_tok.partition("=")
                    if (
                        ev_sep == "="
                        and ev_name
                        and not ev_name.startswith("-")
                        and all(c.isalnum() or c == "_" for c in ev_name)
                        and not ev_name[0].isdigit()
                    ):
                        parsing_env_opts = False
                        env_vars[ev_name] = ev_val
                        idx += 1
                        continue
                    break
                continue

            tool = token
            args = tokens[idx + 1 :]
            break

        if not tool:
            return ParsedShellCommand(
                env_vars,
                "",
                [],
                ignore_inherited_env=ignore_inherited_env,
                unset_env_vars=tuple(unset_env_vars),
            )

        # Heuristic: if tool is python, look for the actual script.
        base = os.path.basename(tool)
        if (
            base == "python"
            or base.startswith("python3")
            or base.startswith("fuchsia-vendored-python")
        ):
            for i, arg in enumerate(args):
                if arg == "--":
                    break
                if arg.endswith(".py"):
                    tool = arg
                    args = args[i + 1 :]
                    break

        return ParsedShellCommand(
            env_vars,
            tool,
            args,
            ignore_inherited_env=ignore_inherited_env,
            unset_env_vars=tuple(unset_env_vars),
        )


def find_command_with_tool(
    commands: list[ShellCommand], tool: str
) -> T.Optional[ShellCommand]:
    """
    Find the first command in the list that uses the given tool.
    Matches the basename of the tool.

    Args:
        commands: List of shell commands to search through.
        tool: Name of the tool to look for.

    Returns:
        The first command that uses the given tool, or None if not found.
    """
    for command in commands:
        current_command: ShellCommand | None = command
        while current_command:
            if os.path.basename(current_command.parse().tool) == tool:
                return current_command
            current_command = current_command.unwrap()
    return None


@dataclasses.dataclass
class ParsedShellCommand:
    """Represents a parsed shell command.

    To reconstruct the effective child environment: start from the inherited
    environment unless `ignore_inherited_env` is True (empty base), remove any
    variables named in `unset_env_vars`, and then apply `env_vars`.
    """

    env_vars: dict[str, str]
    tool: str
    args: list[str]
    ignore_inherited_env: bool = False
    unset_env_vars: Sequence[str] = ()
