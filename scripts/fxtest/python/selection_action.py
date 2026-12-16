# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Custom argument actions for argparse."""

import argparse
import types
from collections.abc import Sequence, Set
from typing import Any

END_OPT_SENTINEL = "--_fxtest-end-opt"


def _classify_parser_option(
    parser: argparse.ArgumentParser, arg: str
) -> tuple[int, str | None] | None:
    """Return `(pending_exact, pending_variadic)` if `arg` is an option on `parser`, else `None`."""
    option_tuples = parser._parse_optional(arg)
    if option_tuples is None:
        return None
    if len(option_tuples) != 1:
        return (0, None)

    action, option_string, sep, explicit_arg = option_tuples[0]
    prefix_chars = parser.prefix_chars
    optionals_map = parser._option_string_actions
    while True:
        if action is None:
            return (0, None)
        if explicit_arg is not None:
            if (
                action.nargs == 0
                and len(option_string) >= 2
                and option_string[1] not in prefix_chars
                and explicit_arg != ""
            ):
                if sep or explicit_arg[0] in prefix_chars:
                    return (0, None)
                option_string = option_string[0] + explicit_arg[0]
                if option_string not in optionals_map:
                    return (0, None)
                action = optionals_map[option_string]
                explicit_arg = explicit_arg[1:]
                if not explicit_arg:
                    sep = None
                    explicit_arg = None
                elif explicit_arg[0] == "=":
                    sep = "="
                    explicit_arg = explicit_arg[1:]
                else:
                    sep = ""
                continue
            return (0, None)

        if action.nargs is None:
            return (1, None)
        if isinstance(action.nargs, int):
            return (max(action.nargs, 0), None)
        if action.nargs in ("?", "*", "+"):
            return (0, action.nargs)
        return (0, None)


class EndOptAction(argparse.Action):
    """Internal 0-argument no-op action used to terminate variadic options."""

    def __init__(
        self,
        option_strings: Sequence[str],
        dest: str = argparse.SUPPRESS,
        **kwargs: Any,
    ) -> None:
        kwargs.pop("nargs", None)
        kwargs.pop("default", None)
        kwargs.pop("help", None)
        super().__init__(
            list(option_strings),
            dest,
            nargs=0,
            default=argparse.SUPPRESS,
            help=argparse.SUPPRESS,
            **kwargs,
        )

    def __call__(
        self,
        parser: argparse.ArgumentParser,
        namespace: argparse.Namespace,
        values: str | Sequence[Any] | None,
        option_string: str | None = None,
    ) -> None:
        pass


class SelectionAction(argparse.Action):
    """Support appending selections to a single list in argparse.

    This action stores any value for the options in the destination.
    If multiple option strings are provided, use the longest as the canonical version.

    Example:
        parser.add_argument('-a', '--and', action=SelectionAction, dest='selection')
        parser.add_argument('selection', action=SelectionAction, dest='selection')
        assert (
            parser.parse_args(['value', '-a', 'other', '--and', 'another']).selection ==
            ['value', '--and', 'other', '--and', 'another']
        )
    """

    _COMPONENT_REPLACE = "__COMPONENT_____"
    _PACKAGE_REPLACE = "__PACKAGE_____"
    _AND_REPLACE = "__AND_____"
    _LITERAL_PREFIX = "__LITERAL_____"

    _CANONICAL_MAPPING = types.MappingProxyType(
        {
            _COMPONENT_REPLACE: "--component",
            _PACKAGE_REPLACE: "--package",
            _AND_REPLACE: "--and",
        }
    )
    _REPLACE_MAPPING = types.MappingProxyType(
        {
            "-c": _COMPONENT_REPLACE,
            "--component": _COMPONENT_REPLACE,
            "-p": _PACKAGE_REPLACE,
            "--package": _PACKAGE_REPLACE,
            "-a": _AND_REPLACE,
            "--and": _AND_REPLACE,
        }
    )

    def __init__(
        self,
        option_strings: Sequence[str],
        dest: str,
        nargs: int | str | None = None,
        **kwargs: Any,
    ) -> None:
        """Create a SelectionAction.

        Args:
            option_strings: Sequence of options. See argparse documentation.
            dest: Destination variable. See argparse documentation.
            nargs: Number of arguments. See argparse documentation.
        """
        self._dest = dest
        if nargs is None:
            nargs = "*"
        super().__init__(list(option_strings), dest, nargs=nargs, **kwargs)

    def __call__(
        self,
        parser: argparse.ArgumentParser,
        namespace: argparse.Namespace,
        values: str | Sequence[Any] | None,
        option_string: str | None = None,
    ) -> None:
        """Call this parser.

        See argparse documentation for details.
        """
        existing = getattr(namespace, self._dest, None)
        items: list[str] = list(existing) if existing is not None else []
        # When zero positional arguments are passed for `nargs="*"`, argparse
        # initializes `namespace.<dest> = self.default` and invokes the action
        # with `values is self.default`; avoid re-appending the default list.
        if values and values is not self.default:
            raw_values = (
                (values,)
                if isinstance(values, str)
                else tuple(str(v) for v in values)
            )
            items.extend(self._postprocess_args(raw_values))
        setattr(namespace, self._dest, items)

    @classmethod
    def _postprocess_args(cls, arg_list: Sequence[str]) -> Sequence[str]:
        """Convert args back from stand-in positionals to canonical values.

        See preprocess_args for details.

        Args:
            arg_list: Arguments to process.

        Returns:
            Processed args, suitable for selection parsing.
        """
        return tuple(
            arg.removeprefix(cls._LITERAL_PREFIX)
            if arg.startswith(cls._LITERAL_PREFIX)
            else cls._CANONICAL_MAPPING.get(arg, arg)
            for arg in arg_list
        )

    @classmethod
    def preprocess_args(
        cls,
        arg_list: Sequence[str],
        zero_arg_short_flags: Set[str] = frozenset(),
        parser: argparse.ArgumentParser | None = None,
    ) -> list[str]:
        """Handle known selection flags, converting them to positionals.

        Argparse really does not like interleaving positional arguments and
        switches, and when you do it does not preserve the ordering.

        We avoid this situation by converting each switch for which ordering is
        needed (-a, -c, -p) and converting them to a stand-in value which is
        not a switch. This will be passed verbatim as a positional argument,
        and can then be post-processed later to change back to the canonical
        flag names for selection processing.

        Args:
            arg_list: Arguments to process.
            zero_arg_short_flags: Single-character 0-argument boolean flags on
                the parser that may precede -a/-c/-p in a short-option cluster
                (e.g. `-vp foo` -> `['-v', '__PACKAGE_____', 'foo']`).
            parser: Optional ArgumentParser whose option operand `nargs` state
                is tracked so non-selection option values are preserved verbatim
                and variadic options (`?`, `*`, `+`) stop before `-a`/`-c`/`-p`.

        Returns:
            Processed list, suitable to pass to argparse.
        """
        processed_args: list[str] = []
        pending_exact = 0
        pending_variadic: str | None = None

        for i, arg in enumerate(arg_list):
            if arg == "--":
                processed_args.extend(arg_list[i:])
                break
            if pending_exact > 0:
                processed_args.append(arg)
                pending_exact -= 1
                continue
            if (
                parser is not None
                and END_OPT_SENTINEL in parser._option_string_actions
                and (
                    arg == END_OPT_SENTINEL
                    or arg.startswith(f"{END_OPT_SENTINEL}=")
                )
            ):
                raise argparse.ArgumentError(
                    None, f"unrecognized arguments: {arg}"
                )

            flag, eq, val = arg.partition("=")
            prefix_flags: Sequence[str]
            sel_flag: str | None
            if flag in cls._REPLACE_MAPPING:
                prefix_flags = ()
                sel_flag = flag
            elif (
                flag.startswith("-")
                and not flag.startswith("--")
                and len(flag) >= 3
                and f"-{flag[-1]}" in cls._REPLACE_MAPPING
                and all(ch in zero_arg_short_flags for ch in flag[1:-1])
            ):
                prefix_flags = tuple(f"-{ch}" for ch in flag[1:-1])
                sel_flag = f"-{flag[-1]}"
            else:
                prefix_flags = ()
                sel_flag = None

            if sel_flag is not None:
                if eq and sel_flag in ("-a", "--and"):
                    raise argparse.ArgumentError(
                        None,
                        f"argument {sel_flag}: ignored explicit argument {val!r}",
                    )
                if (
                    pending_variadic is not None
                    and not prefix_flags
                    and parser is not None
                    and END_OPT_SENTINEL in parser._option_string_actions
                ):
                    processed_args.append(END_OPT_SENTINEL)
                pending_variadic = None
                if eq:
                    processed_args.extend(
                        (
                            *prefix_flags,
                            cls._REPLACE_MAPPING[sel_flag],
                            f"{cls._LITERAL_PREFIX}{val}",
                        )
                    )
                else:
                    processed_args.extend(
                        (*prefix_flags, cls._REPLACE_MAPPING[sel_flag])
                    )
                continue

            if parser is not None:
                if (
                    classified := _classify_parser_option(parser, arg)
                ) is not None:
                    pending_exact, pending_variadic = classified
                    processed_args.append(arg)
                    continue
                if pending_variadic is not None:
                    processed_args.append(arg)
                    if pending_variadic == "?":
                        pending_variadic = None
                    continue

            if arg in cls._CANONICAL_MAPPING or arg.startswith(
                cls._LITERAL_PREFIX
            ):
                processed_args.append(f"{cls._LITERAL_PREFIX}{arg}")
            else:
                processed_args.append(arg)
        return processed_args


class InvalidAction(argparse.Action):
    """Argparse action that raises ArgumentError if it is ever called.

    We pre-process certain command line flags so they are treated
    as positional arguments for the purpose of having an ordered
    list of selections interleaved with other flags. If an un-preprocessed
    or invalidly clustered selection flag (such as `-pc` or `-pa`) reaches
    argparse directly, reject it as an ArgumentError rather than crashing.
    """

    def __call__(
        self,
        parser: argparse.ArgumentParser,
        namespace: argparse.Namespace,
        values: str | Sequence[Any] | None,
        option_string: str | None = None,
    ) -> None:
        """Call this parser.

        See argparse documentation for details.
        """
        flag_display = option_string or "/".join(self.option_strings)
        raise argparse.ArgumentError(
            self,
            f"unexpected or invalidly clustered selection flag: {flag_display}",
        )
