#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Verifies 1-to-1 equality between emitted Rust coding-table symbols/constants and Lean `CodingTable.lean`."""

import argparse
import dataclasses
import os
import pathlib
import re
import sys
from collections.abc import Mapping, Sequence
from typing import TypeVar

_T = TypeVar("_T")

_U32_MAX = 0xFFFF_FFFF
_U64_MAX = 0xFFFF_FFFF_FFFF_FFFF
_MAX_SYMBOL_HOPS = 8
_WRAPPER_CALL_RE = re.compile(
    r"^[A-Za-z_][A-Za-z0-9_]*\s*\(\s*(.+)\s*\)$", re.DOTALL
)
_IDENT_OR_FIELD0_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_]*)(?:\s*\.\s*0)?$")
_ARRAY_LEN_RE = re.compile(r"^\[\s*u32\s*;\s*([0-9_]+)\s*\]$")
_LEAN_CHUNK_DEF_RE = re.compile(
    r"(?:^|\n)\s*private\s+def\s+(codingBlob_chunk_[0-9]+)\s*:\s*CodingBlob\s*:=\s*\[([^\]]*)\]"
)
_LEAN_MAIN_DEF_RE = re.compile(
    r"(?:^|\n)\s*def\s+codingBlob\s*:\s*CodingBlob\s*:=\s*"
)
_LEAN_ROOTS_CHUNK_DEF_RE = re.compile(
    r"(?:^|\n)\s*private\s+def\s+(codingMethodRoots_chunk_[0-9]+)\s*:\s*List\s+CodingMethodRootSummary\s*:=\s*\[([^\]]*)\]",
    re.DOTALL,
)
_LEAN_ROOTS_MAIN_DEF_RE = re.compile(
    r"(?:^|\n)\s*def\s+codingMethodRoots\s*:\s*List\s+CodingMethodRootSummary\s*:=\s*"
)
_LEAN_TYPE_ROOTS_CHUNK_DEF_RE = re.compile(
    r"(?:^|\n)\s*private\s+def\s+(codingTypeRoots_chunk_[0-9]+)\s*:\s*List\s+CodingTypeRootSummary\s*:=\s*\[([^\]]*)\]",
    re.DOTALL,
)
_LEAN_TYPE_ROOTS_MAIN_DEF_RE = re.compile(
    r"(?:^|\n)\s*def\s+codingTypeRoots\s*:\s*List\s+CodingTypeRootSummary\s*:=\s*"
)
_LEAN_NEXT_DECL_RE = re.compile(
    r"\n\s*(?:private|theorem|def|abbrev|structure|inductive|namespace|end)\b"
)
_RUST_U64_LIT_RE = re.compile(
    r"^(?:0x[0-9a-fA-F][0-9a-fA-F_]*|[0-9][0-9_]*)(?:_?u64)?$"
)
_RUST_U64_CONST_RE = re.compile(
    r"(?:^|\n)\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?const\s+([A-Za-z_][A-Za-z0-9_]*)\s*:\s*u64\s*=\s*([^;]+);"
)
_RUST_OPT_U32_CONST_RE = re.compile(
    r"(?:^|\n)\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?const\s+([A-Za-z_][A-Za-z0-9_]*)\s*:\s*Option\s*<\s*u32\s*>\s*=\s*([^;]+);"
)
_RUST_TYPE_ROOT_CONST_RE = re.compile(
    r"(?:^|\n)\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?const\s+([A-Za-z_][A-Za-z0-9_]*_CODING_ROOT_IDX)\s*:\s*u32\s*=\s*([^;]+);"
)
_RUST_VALIDATOR_FN_RE = re.compile(
    r"(?:^|\n)\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?fn\s+(validate_[A-Za-z0-9_]+_(request|response))\s*\([^)]*\)\s*->\s*Option\s*<\s*u32\s*>\s*\{\s*"
    r"(?:[A-Za-z_][A-Za-z0-9_]*::)*validate_transactional\s*\(\s*"
    r"&\s*(?:[A-Za-z_][A-Za-z0-9_]*::)*([A-Za-z_][A-Za-z0-9_]*)\s*,\s*"
    r"([^,]+?)\s*,\s*"
    r"(true|false)\s*,\s*"
    r"(true|false)\s*,\s*"
    r"([^,]+?)\s*,\s*"
    r"bytes\s*,\s*"
    r"handles\s*,?\s*\)\s*\}",
    re.DOTALL,
)
_RUST_DISPATCHER_HDR_RE = re.compile(
    r"(?:^|\n)\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?fn\s+(validate_(?:request|response))\s*\([^)]*\)\s*->\s*Option\s*<\s*u32\s*>\s*\{",
    re.DOTALL,
)
_RUST_DISPATCH_ARM_RE = re.compile(
    r"([A-Za-z0-9_]+)\s*=>\s*(validate_[A-Za-z0-9_]+_(?:request|response))\s*\(\s*bytes\s*,\s*handles\s*,?\s*\)"
)
_LEAN_SUMMARY_STRUCT_RE = re.compile(r"\{([^{}]*)\}", re.DOTALL)


@dataclasses.dataclass(frozen=True)
class LeanMethodRootSummary:
    ordinal: int
    two_way: bool
    flexible: bool
    has_request: bool
    has_response: bool
    request_root: int | None
    response_root: int | None


@dataclasses.dataclass(frozen=True)
class LeanTypeRootSummary:
    const_name: str
    root_idx: int


@dataclasses.dataclass(frozen=True)
class RustValidatorEntry:
    fn_name: str
    direction: str
    table_symbol: str
    ordinal: int
    two_way: bool
    flexible: bool
    root: int | None


@dataclasses.dataclass(frozen=True)
class VerifyResult:
    word_count: int
    method_count: int
    type_root_count: int
    verified_table_syms: tuple[str, ...]
    verified_dispatchers: tuple[str, ...]


def _resolve_runfile(arg: str) -> pathlib.Path:
    path = pathlib.Path(arg)
    if path.is_file():
        return path
    for env_var in ("RUNFILES_DIR", "TEST_SRCDIR"):
        if (base_dir := os.environ.get(env_var)) is not None:
            cand = pathlib.Path(base_dir) / "_main" / arg
            if cand.is_file():
                return cand
    return path


def _strip_rust_comments(text: str) -> str:
    out_chars: list[str] = []
    idx = 0
    length = len(text)
    while idx < length:
        ch = text[idx]
        if ch == '"':
            out_chars.append(ch)
            idx += 1
            while idx < length:
                str_ch = text[idx]
                out_chars.append(str_ch)
                idx += 1
                if str_ch == "\\" and idx < length:
                    out_chars.append(text[idx])
                    idx += 1
                elif str_ch == '"':
                    break
        elif ch == "/" and idx + 1 < length and text[idx + 1] == "/":
            idx += 2
            while idx < length and text[idx] != "\n":
                idx += 1
        elif ch == "/" and idx + 1 < length and text[idx + 1] == "*":
            idx += 2
            depth = 1
            while idx < length and depth > 0:
                if text[idx : idx + 2] == "/*":
                    depth += 1
                    idx += 2
                elif text[idx : idx + 2] == "*/":
                    depth -= 1
                    idx += 2
                else:
                    if text[idx] == "\n":
                        out_chars.append("\n")
                    idx += 1
        else:
            out_chars.append(ch)
            idx += 1
    return "".join(out_chars)


def _strip_lean_comments(text: str) -> str:
    out_chars: list[str] = []
    idx = 0
    length = len(text)
    while idx < length:
        ch = text[idx]
        if ch == '"':
            out_chars.append(ch)
            idx += 1
            while idx < length:
                str_ch = text[idx]
                out_chars.append(str_ch)
                idx += 1
                if str_ch == "\\" and idx < length:
                    out_chars.append(text[idx])
                    idx += 1
                elif str_ch == '"':
                    break
        elif ch == "-" and idx + 1 < length and text[idx + 1] == "-":
            idx += 2
            while idx < length and text[idx] != "\n":
                idx += 1
        elif ch == "/" and idx + 1 < length and text[idx + 1] == "-":
            idx += 2
            depth = 1
            while idx < length and depth > 0:
                if text[idx : idx + 2] == "/-":
                    depth += 1
                    idx += 2
                elif text[idx : idx + 2] == "-/":
                    depth -= 1
                    idx += 2
                else:
                    if text[idx] == "\n":
                        out_chars.append("\n")
                    idx += 1
        else:
            out_chars.append(ch)
            idx += 1
    return "".join(out_chars)


def _parse_int_literal(
    raw_token: str, max_val: int, source_desc: str, suffixes: Sequence[str]
) -> int:
    tok = raw_token.strip()
    for suf in suffixes:
        if tok.endswith(suf):
            tok = tok[: -len(suf)].strip()
            break
    cleaned = tok.replace("_", "")
    if not cleaned:
        raise ValueError(f"{source_desc}: empty integer token")
    val = int(cleaned, 0)
    if val < 0 or val > max_val:
        raise ValueError(
            f"{source_desc}: value {raw_token!r} ({val}) out of range 0..{max_val}"
        )
    return val


def _parse_u32_word(raw_token: str, source_desc: str) -> int:
    return _parse_int_literal(raw_token, _U32_MAX, source_desc, ("#32", "u32"))


def _parse_u64_word(raw_token: str, source_desc: str) -> int:
    return _parse_int_literal(raw_token, _U64_MAX, source_desc, ("#64", "u64"))


def _parse_word_list_body(inner_body: str, source_desc: str) -> Sequence[int]:
    stripped = inner_body.strip()
    if not stripped:
        return ()
    raw_parts = stripped.split(",")
    parsed_words: list[int] = []
    last_idx = len(raw_parts) - 1
    for idx, part in enumerate(raw_parts):
        if idx == last_idx and not part.strip():
            continue
        parsed_words.append(_parse_u32_word(part, source_desc))
    return tuple(parsed_words)


def _has_rust_item(cleaned_rust: str, sym: str) -> bool:
    item_re = re.compile(
        rf"(?:^|\n)\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:static|const)\s+{re.escape(sym)}\s*:",
        re.DOTALL,
    )
    return item_re.search(cleaned_rust) is not None


def _find_rust_item(cleaned_rust: str, sym: str) -> tuple[str, str]:
    item_re = re.compile(
        rf"(?:^|\n)\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:static|const)\s+{re.escape(sym)}\s*:\s*((?:\[[^\]=]*\]|[^=;])+?)\s*=\s*([^;]+);",
        re.DOTALL,
    )
    if (match := item_re.search(cleaned_rust)) is None:
        raise ValueError(f"Rust symbol {sym!r} not found")
    return match.group(1).strip(), match.group(2).strip()


def _parse_rust_coding_table(
    cleaned_rust: str, symbol: str
) -> tuple[int, Sequence[int]]:
    ty_str, rhs_str = _find_rust_item(cleaned_rust, symbol)
    if (ty_match := _ARRAY_LEN_RE.match(ty_str)) is None:
        raise ValueError(
            f"Rust symbol {symbol!r} has type {ty_str!r}, expected [u32; N]"
        )
    declared_len = int(ty_match.group(1).replace("_", ""), 10)

    cur_sym = symbol
    cur_rhs = rhs_str
    for _ in range(_MAX_SYMBOL_HOPS):
        if (wrap_match := _WRAPPER_CALL_RE.match(cur_rhs)) is not None:
            cur_rhs = wrap_match.group(1).strip()
        if cur_rhs.startswith("[") and cur_rhs.endswith("]"):
            words = _parse_word_list_body(
                cur_rhs[1:-1], f"Rust symbol {cur_sym!r}"
            )
            if len(words) != declared_len:
                raise ValueError(
                    f"Rust symbol {symbol!r} declared [u32; {declared_len}] "
                    f"but initializer has {len(words)} words"
                )
            return declared_len, words
        if (ref_match := _IDENT_OR_FIELD0_RE.match(cur_rhs)) is None:
            raise ValueError(
                f"Unsupported initializer for Rust symbol {cur_sym!r}: {cur_rhs!r}"
            )
        next_sym = ref_match.group(1)
        next_ty, next_rhs = _find_rust_item(cleaned_rust, next_sym)
        if (next_arr := _ARRAY_LEN_RE.match(next_ty)) is not None:
            next_len = int(next_arr.group(1).replace("_", ""), 10)
            if next_len != declared_len:
                raise ValueError(
                    f"Rust symbol {next_sym!r} has length {next_len}, "
                    f"expected {declared_len} from {symbol!r}"
                )
        cur_sym = next_sym
        cur_rhs = next_rhs

    raise ValueError(
        f"Exceeded indirection limit ({_MAX_SYMBOL_HOPS}) resolving Rust symbol {symbol!r}"
    )


def _parse_rust_opt_u32_expr(
    raw_expr: str, opt_consts: Mapping[str, int | None], source_desc: str
) -> int | None:
    expr = raw_expr.strip()
    if expr == "None":
        return None
    if (
        some_match := re.match(r"^Some\s*\(\s*(.+)\s*\)$", expr, re.DOTALL)
    ) is not None:
        return _parse_u32_word(some_match.group(1), source_desc)
    if expr in opt_consts:
        return opt_consts[expr]
    raise ValueError(f"{source_desc}: unresolved Option<u32> expr {raw_expr!r}")


def _parse_rust_u64_expr(
    raw_expr: str, u64_consts: Mapping[str, int], source_desc: str
) -> int:
    expr = raw_expr.strip()
    if expr in u64_consts:
        return u64_consts[expr]
    return _parse_u64_word(expr, source_desc)


def _extract_braced_body(text: str, open_brace_end: int, desc: str) -> str:
    depth = 1
    idx = open_brace_end
    length = len(text)
    while idx < length and depth > 0:
        ch = text[idx]
        if ch == '"':
            idx += 1
            while idx < length:
                str_ch = text[idx]
                idx += 1
                if str_ch == "\\" and idx < length:
                    idx += 1
                elif str_ch == '"':
                    break
            continue
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return text[open_brace_end:idx]
        idx += 1
    raise ValueError(f"Unterminated '{{' in {desc}")


def _parse_rust_validators(
    cleaned_rust: str,
) -> tuple[
    Mapping[str, int],
    Mapping[str, int | None],
    Mapping[str, int],
    Sequence[RustValidatorEntry],
    Mapping[str, Sequence[tuple[int, str]]],
]:
    u64_consts: dict[str, int] = {}
    for match in _RUST_U64_CONST_RE.finditer(cleaned_rust):
        name = match.group(1)
        rhs = match.group(2).strip()
        if _RUST_U64_LIT_RE.match(rhs):
            u64_consts[name] = _parse_u64_word(rhs, f"Rust const {name}")
        elif rhs in u64_consts:
            u64_consts[name] = u64_consts[rhs]
        # Skip non-literal u64 aliases such as `PERSIST_MAGIC_HEADER_V2 = FIDL_PERSIST_HEADER_V2`;
        # validator/dispatcher ordinal expressions still fail closed in `_parse_rust_u64_expr`
        # if they reference any unresolved symbol.

    opt_u32_consts: dict[str, int | None] = {}
    for match in _RUST_OPT_U32_CONST_RE.finditer(cleaned_rust):
        name = match.group(1)
        rhs = match.group(2).strip()
        if rhs == "None":
            opt_u32_consts[name] = None
        elif (
            some_match := re.match(r"^Some\s*\(\s*(.+)\s*\)$", rhs, re.DOTALL)
        ) is not None:
            opt_u32_consts[name] = _parse_u32_word(
                some_match.group(1), f"Rust const {name}"
            )
        else:
            raise ValueError(
                f"Rust const {name}: unsupported Option<u32> value {rhs!r}"
            )

    type_root_consts: dict[str, int] = {}
    for match in _RUST_TYPE_ROOT_CONST_RE.finditer(cleaned_rust):
        name = match.group(1)
        if name in type_root_consts:
            raise ValueError(f"Duplicate Rust type root constant {name!r}")
        type_root_consts[name] = _parse_u32_word(
            match.group(2), f"Rust const {name}"
        )

    validators: list[RustValidatorEntry] = []
    for match in _RUST_VALIDATOR_FN_RE.finditer(cleaned_rust):
        fn_name = match.group(1)
        direction = match.group(2)
        table_sym = match.group(3)
        root_val = _parse_rust_opt_u32_expr(
            match.group(4), opt_u32_consts, f"Rust {fn_name} root"
        )
        two_way = match.group(5) == "true"
        flexible = match.group(6) == "true"
        ord_val = _parse_rust_u64_expr(
            match.group(7), u64_consts, f"Rust {fn_name} ordinal"
        )
        validators.append(
            RustValidatorEntry(
                fn_name=fn_name,
                direction=direction,
                table_symbol=table_sym,
                ordinal=ord_val,
                two_way=two_way,
                flexible=flexible,
                root=root_val,
            )
        )

    dispatchers: dict[str, list[tuple[int, str]]] = {}
    for match in _RUST_DISPATCHER_HDR_RE.finditer(cleaned_rust):
        disp_name = match.group(1)
        if disp_name in dispatchers:
            raise ValueError(
                f"Duplicate Rust dispatcher function {disp_name!r}"
            )
        body = _extract_braced_body(
            cleaned_rust, match.end(), f"Rust {disp_name}"
        )
        arms: list[tuple[int, str]] = []
        for arm in _RUST_DISPATCH_ARM_RE.finditer(body):
            ord_expr = arm.group(1)
            target_fn = arm.group(2)
            ord_val = _parse_rust_u64_expr(
                ord_expr, u64_consts, f"Rust {disp_name} arm"
            )
            arms.append((ord_val, target_fn))
        dispatchers[disp_name] = arms

    return (
        u64_consts,
        opt_u32_consts,
        type_root_consts,
        tuple(validators),
        dispatchers,
    )


def _assemble_lean_chunks(
    expr_body: str, chunk_map: Mapping[str, Sequence[_T]], desc: str
) -> tuple[_T, ...]:
    pieces = expr_body.split("++")
    assembled: list[_T] = []
    for piece in pieces:
        ident = piece.replace("(", "").replace(")", "").strip()
        if not ident:
            raise ValueError(
                f"Empty chunk operand in Lean {desc} expression: {expr_body!r}"
            )
        if (chunk_vals := chunk_map.get(ident)) is None:
            raise ValueError(
                f"Unknown Lean {desc} chunk {ident!r} (defined: {sorted(chunk_map)})"
            )
        assembled.extend(chunk_vals)
    return tuple(assembled)


def _parse_lean_coding_blob(cleaned_lean: str) -> Sequence[int]:
    chunk_map: dict[str, Sequence[int]] = {}
    for match in _LEAN_CHUNK_DEF_RE.finditer(cleaned_lean):
        chunk_name = match.group(1)
        chunk_map[chunk_name] = _parse_word_list_body(
            match.group(2), f"Lean {chunk_name}"
        )

    if (main_match := _LEAN_MAIN_DEF_RE.search(cleaned_lean)) is None:
        raise ValueError("Lean 'def codingBlob : CodingBlob :=' not found")
    tail = cleaned_lean[main_match.end() :].lstrip()
    if tail.startswith("["):
        close_idx = tail.find("]")
        if close_idx < 0:
            raise ValueError("Unterminated '[' in Lean codingBlob list")
        return _parse_word_list_body(tail[1:close_idx], "Lean codingBlob")

    end_idx = (
        next_match.start()
        if (next_match := _LEAN_NEXT_DECL_RE.search(tail)) is not None
        else len(tail)
    )
    expr_body = tail[:end_idx].strip()
    if not expr_body:
        raise ValueError("Empty RHS for Lean codingBlob")
    return _assemble_lean_chunks(expr_body, chunk_map, "codingBlob")


def _parse_lean_bool(raw: str, desc: str) -> bool:
    tok = raw.strip()
    if tok == "true":
        return True
    if tok == "false":
        return False
    raise ValueError(f"{desc}: expected Lean bool, got {raw!r}")


def _parse_lean_opt_u32(raw: str, desc: str) -> int | None:
    tok = raw.strip()
    if tok == "none":
        return None
    if (m := re.match(r"^some\s+(.+)$", tok)) is not None:
        return _parse_u32_word(m.group(1), desc)
    raise ValueError(f"{desc}: expected Lean Option CodingWord, got {raw!r}")


def _parse_lean_method_root_list_body(
    inner_body: str, source_desc: str
) -> Sequence[LeanMethodRootSummary]:
    stripped = inner_body.strip()
    if not stripped:
        return ()
    out: list[LeanMethodRootSummary] = []
    for idx, struct_match in enumerate(
        _LEAN_SUMMARY_STRUCT_RE.finditer(stripped)
    ):
        fields: dict[str, str] = {}
        for part in struct_match.group(1).split(","):
            entry = part.strip()
            if not entry:
                continue
            if ":=" not in entry:
                raise ValueError(
                    f"{source_desc}[{idx}]: expected 'field := val', got {entry!r}"
                )
            k, v = entry.split(":=", 1)
            fields[k.strip()] = v.strip()
        required = (
            "ordinal",
            "twoWay",
            "flexible",
            "hasRequest",
            "hasResponse",
            "requestRoot",
            "responseRoot",
        )
        for req in required:
            if req not in fields:
                raise ValueError(f"{source_desc}[{idx}]: missing field {req!r}")
        out.append(
            LeanMethodRootSummary(
                ordinal=_parse_u64_word(
                    fields["ordinal"], f"{source_desc}[{idx}].ordinal"
                ),
                two_way=_parse_lean_bool(
                    fields["twoWay"], f"{source_desc}[{idx}].twoWay"
                ),
                flexible=_parse_lean_bool(
                    fields["flexible"], f"{source_desc}[{idx}].flexible"
                ),
                has_request=_parse_lean_bool(
                    fields["hasRequest"], f"{source_desc}[{idx}].hasRequest"
                ),
                has_response=_parse_lean_bool(
                    fields["hasResponse"], f"{source_desc}[{idx}].hasResponse"
                ),
                request_root=_parse_lean_opt_u32(
                    fields["requestRoot"], f"{source_desc}[{idx}].requestRoot"
                ),
                response_root=_parse_lean_opt_u32(
                    fields["responseRoot"], f"{source_desc}[{idx}].responseRoot"
                ),
            )
        )
    return tuple(out)


def _parse_lean_method_roots(
    cleaned_lean: str,
) -> Sequence[LeanMethodRootSummary]:
    chunk_map: dict[str, Sequence[LeanMethodRootSummary]] = {}
    for match in _LEAN_ROOTS_CHUNK_DEF_RE.finditer(cleaned_lean):
        chunk_name = match.group(1)
        chunk_map[chunk_name] = _parse_lean_method_root_list_body(
            match.group(2), f"Lean {chunk_name}"
        )

    if (main_match := _LEAN_ROOTS_MAIN_DEF_RE.search(cleaned_lean)) is None:
        raise ValueError(
            "Lean 'def codingMethodRoots : List CodingMethodRootSummary :=' not found"
        )
    tail = cleaned_lean[main_match.end() :].lstrip()
    if tail.startswith("["):
        close_idx = tail.find("]")
        if close_idx < 0:
            raise ValueError("Unterminated '[' in Lean codingMethodRoots list")
        return _parse_lean_method_root_list_body(
            tail[1:close_idx], "Lean codingMethodRoots"
        )

    end_idx = (
        next_match.start()
        if (next_match := _LEAN_NEXT_DECL_RE.search(tail)) is not None
        else len(tail)
    )
    expr_body = tail[:end_idx].strip()
    if not expr_body:
        raise ValueError("Empty RHS for Lean codingMethodRoots")
    return _assemble_lean_chunks(expr_body, chunk_map, "codingMethodRoots")


def _parse_lean_string_literal(raw: str, desc: str) -> str:
    tok = raw.strip()
    if len(tok) < 2 or not (tok.startswith('"') and tok.endswith('"')):
        raise ValueError(f"{desc}: expected Lean string literal, got {raw!r}")
    inner = tok[1:-1]
    return inner.replace('\\"', '"').replace("\\\\", "\\")


def _parse_lean_type_root_list_body(
    inner_body: str, source_desc: str
) -> Sequence[LeanTypeRootSummary]:
    stripped = inner_body.strip()
    if not stripped:
        return ()
    out: list[LeanTypeRootSummary] = []
    for idx, struct_match in enumerate(
        _LEAN_SUMMARY_STRUCT_RE.finditer(stripped)
    ):
        fields: dict[str, str] = {}
        for part in struct_match.group(1).split(","):
            entry = part.strip()
            if not entry:
                continue
            if ":=" not in entry:
                raise ValueError(
                    f"{source_desc}[{idx}]: expected 'field := val', got {entry!r}"
                )
            k, v = entry.split(":=", 1)
            fields[k.strip()] = v.strip()
        for req in ("constName", "rootIdx"):
            if req not in fields:
                raise ValueError(f"{source_desc}[{idx}]: missing field {req!r}")
        out.append(
            LeanTypeRootSummary(
                const_name=_parse_lean_string_literal(
                    fields["constName"], f"{source_desc}[{idx}].constName"
                ),
                root_idx=_parse_u32_word(
                    fields["rootIdx"], f"{source_desc}[{idx}].rootIdx"
                ),
            )
        )
    return tuple(out)


def _parse_lean_type_roots(
    cleaned_lean: str,
) -> Sequence[LeanTypeRootSummary]:
    chunk_map: dict[str, Sequence[LeanTypeRootSummary]] = {}
    for match in _LEAN_TYPE_ROOTS_CHUNK_DEF_RE.finditer(cleaned_lean):
        chunk_name = match.group(1)
        chunk_map[chunk_name] = _parse_lean_type_root_list_body(
            match.group(2), f"Lean {chunk_name}"
        )

    if (
        main_match := _LEAN_TYPE_ROOTS_MAIN_DEF_RE.search(cleaned_lean)
    ) is None:
        raise ValueError(
            "Lean 'def codingTypeRoots : List CodingTypeRootSummary :=' not found"
        )
    tail = cleaned_lean[main_match.end() :].lstrip()
    if tail.startswith("["):
        close_idx = tail.find("]")
        if close_idx < 0:
            raise ValueError("Unterminated '[' in Lean codingTypeRoots list")
        return _parse_lean_type_root_list_body(
            tail[1:close_idx], "Lean codingTypeRoots"
        )

    end_idx = (
        next_match.start()
        if (next_match := _LEAN_NEXT_DECL_RE.search(tail)) is not None
        else len(tail)
    )
    expr_body = tail[:end_idx].strip()
    if not expr_body:
        raise ValueError("Empty RHS for Lean codingTypeRoots")
    return _assemble_lean_chunks(expr_body, chunk_map, "codingTypeRoots")


def _compare_word_lists(
    sym_name: str,
    declared_len: int,
    rust_words: Sequence[int],
    lean_words: Sequence[int],
) -> str | None:
    if declared_len == 0:
        if rust_words or lean_words:
            return (
                f"Expected empty 0-word table for {sym_name}, "
                f"got rust={len(rust_words)} lean={len(lean_words)}"
            )
        return None

    if not rust_words or not lean_words:
        return (
            f"Expected non-empty coding table for {sym_name} (declared {declared_len}), "
            f"got rust={len(rust_words)} lean={len(lean_words)}"
        )

    if len(rust_words) != len(lean_words):
        return (
            f"Word count mismatch: Rust {sym_name} has {len(rust_words)} words "
            f"([u32; {declared_len}]), Lean codingBlob has {len(lean_words)} words"
        )

    mismatch_count = 0
    first_detail: str | None = None
    for idx, (rw, lw) in enumerate(zip(rust_words, lean_words)):
        if rw != lw:
            mismatch_count += 1
            if first_detail is None:
                first_detail = (
                    f"word[{idx}]: rust=0x{rw:08x} != lean=0x{lw:08x}"
                )

    if first_detail is not None:
        return (
            f"{mismatch_count} word mismatch(es) between Rust {sym_name} and Lean codingBlob "
            f"(first at {first_detail})"
        )
    return None


def _verify_pair(
    rust_text: str, lean_text: str, symbol: str
) -> tuple[VerifyResult | None, str | None]:
    cleaned_rust = _strip_rust_comments(rust_text)
    cleaned_lean = _strip_lean_comments(lean_text)

    lean_words = _parse_lean_coding_blob(cleaned_lean)
    lean_roots = _parse_lean_method_roots(cleaned_lean)
    lean_type_roots = _parse_lean_type_roots(cleaned_lean)

    declared_len, rust_words = _parse_rust_coding_table(cleaned_rust, symbol)
    if (
        err := _compare_word_lists(symbol, declared_len, rust_words, lean_words)
    ) is not None:
        return None, err

    lean_req_expected: dict[int, tuple[bool, bool, int | None]] = {}
    lean_resp_expected: dict[int, tuple[bool, bool, int | None]] = {}
    for s in lean_roots:
        if s.has_request:
            lean_req_expected[s.ordinal] = (
                s.two_way,
                s.flexible,
                s.request_root,
            )
        if s.has_response:
            lean_resp_expected[s.ordinal] = (
                s.two_way,
                s.flexible,
                s.response_root,
            )

    lean_type_expected: dict[str, int] = {}
    for ts in lean_type_roots:
        if ts.const_name in lean_type_expected:
            return (
                None,
                f"Duplicate Lean codingTypeRoots entry for {ts.const_name!r}",
            )
        lean_type_expected[ts.const_name] = ts.root_idx

    verified_table_syms_list: list[str] = [symbol]
    verified_table_syms: set[str] = {symbol}
    requires_coding_table_data = bool(
        lean_words
        or lean_req_expected
        or lean_resp_expected
        or lean_type_expected
    )
    if _has_rust_item(cleaned_rust, "CODING_TABLE_DATA"):
        data_len, data_words = _parse_rust_coding_table(
            cleaned_rust, "CODING_TABLE_DATA"
        )
        if (
            err := _compare_word_lists(
                "CODING_TABLE_DATA", data_len, data_words, lean_words
            )
        ) is not None:
            return None, err
        if "CODING_TABLE_DATA" not in verified_table_syms:
            verified_table_syms.add("CODING_TABLE_DATA")
            verified_table_syms_list.append("CODING_TABLE_DATA")
    elif requires_coding_table_data:
        return (
            None,
            "Missing required Rust static 'CODING_TABLE_DATA' "
            "(expected for non-empty coding table, method validators, or type roots)",
        )

    (
        _,
        _,
        rust_type_roots,
        rust_validators,
        rust_dispatchers,
    ) = _parse_rust_validators(cleaned_rust)
    for v in rust_validators:
        if v.table_symbol not in verified_table_syms:
            v_len, v_words = _parse_rust_coding_table(
                cleaned_rust, v.table_symbol
            )
            if (
                err := _compare_word_lists(
                    v.table_symbol, v_len, v_words, lean_words
                )
            ) is not None:
                return None, err
            verified_table_syms.add(v.table_symbol)
            verified_table_syms_list.append(v.table_symbol)

    if missing_types := sorted(set(lean_type_expected) - set(rust_type_roots)):
        return (
            None,
            f"Lean codingTypeRoots constant(s) missing from Rust: "
            f"{missing_types[:5]}",
        )
    if extra_types := sorted(set(rust_type_roots) - set(lean_type_expected)):
        return (
            None,
            f"Rust *_CODING_ROOT_IDX constant(s) absent from Lean codingTypeRoots: "
            f"{extra_types[:5]}",
        )
    for const_name, lean_idx in lean_type_expected.items():
        rust_idx = rust_type_roots[const_name]
        if rust_idx != lean_idx:
            return (
                None,
                f"Rust const {const_name} = {rust_idx} != Lean codingTypeRoots {lean_idx}",
            )

    seen_req_ords: set[int] = set()
    seen_resp_ords: set[int] = set()
    fn_by_name: dict[str, RustValidatorEntry] = {}
    for v in rust_validators:
        fn_by_name[v.fn_name] = v
        actual = (v.two_way, v.flexible, v.root)
        if v.direction == "request":
            if (exp := lean_req_expected.get(v.ordinal)) is None:
                return (
                    None,
                    f"Rust validator {v.fn_name} references request ordinal "
                    f"0x{v.ordinal:016x} absent from Lean codingMethodRoots",
                )
            if actual != exp:
                return (
                    None,
                    f"Rust validator {v.fn_name} (ordinal 0x{v.ordinal:016x}) "
                    f"has (two_way, flexible, root)={actual} != Lean {exp}",
                )
            seen_req_ords.add(v.ordinal)
        else:
            if (exp := lean_resp_expected.get(v.ordinal)) is None:
                return (
                    None,
                    f"Rust validator {v.fn_name} references response ordinal "
                    f"0x{v.ordinal:016x} absent from Lean codingMethodRoots",
                )
            if actual != exp:
                return (
                    None,
                    f"Rust validator {v.fn_name} (ordinal 0x{v.ordinal:016x}) "
                    f"has (two_way, flexible, root)={actual} != Lean {exp}",
                )
            seen_resp_ords.add(v.ordinal)

    if missing_req := sorted(set(lean_req_expected) - seen_req_ords):
        return (
            None,
            f"Lean codingMethodRoots request ordinal(s) missing from Rust validators: "
            f"{[hex(o) for o in missing_req[:5]]}",
        )
    if missing_resp := sorted(set(lean_resp_expected) - seen_resp_ords):
        return (
            None,
            f"Lean codingMethodRoots response ordinal(s) missing from Rust validators: "
            f"{[hex(o) for o in missing_resp[:5]]}",
        )

    verified_dispatchers: list[str] = []
    for disp_name, expected_dir, expected_ords in (
        ("validate_request", "request", set(lean_req_expected)),
        ("validate_response", "response", set(lean_resp_expected)),
    ):
        if disp_name not in rust_dispatchers:
            return (
                None,
                f"Missing required Rust dispatcher function {disp_name!r}",
            )
        dispatched_ords: set[int] = set()
        for ord_val, target_fn in rust_dispatchers[disp_name]:
            if (entry := fn_by_name.get(target_fn)) is None:
                return (
                    None,
                    f"Rust {disp_name} dispatches ordinal 0x{ord_val:016x} to "
                    f"unverified validator {target_fn!r}",
                )
            if entry.direction != expected_dir or entry.ordinal != ord_val:
                return (
                    None,
                    f"Rust {disp_name} dispatches ordinal 0x{ord_val:016x} to "
                    f"{target_fn} (direction={entry.direction}, ordinal=0x{entry.ordinal:016x})",
                )
            dispatched_ords.add(ord_val)
        if dispatched_ords != expected_ords:
            return (
                None,
                f"Rust {disp_name} ordinal set mismatch: "
                f"missing={[hex(o) for o in sorted(expected_ords - dispatched_ords)[:5]]}, "
                f"extra={[hex(o) for o in sorted(dispatched_ords - expected_ords)[:5]]}",
            )
        verified_dispatchers.append(disp_name)

    return (
        VerifyResult(
            word_count=len(rust_words),
            method_count=len(lean_roots),
            type_root_count=len(lean_type_roots),
            verified_table_syms=tuple(verified_table_syms_list),
            verified_dispatchers=tuple(verified_dispatchers),
        ),
        None,
    )


def _run_self_tests():
    rust_shared = (
        "// comment with pub static CODING_TABLE: [u32; 99] = [0];\n"
        "const CODING_TABLE_WORDS: [u32; 3] = [0x00100106, 0x00000020, 0x0010000a,];\n"
        "static CODING_TABLE_DATA: [u32; 3] = CODING_TABLE_WORDS;\n"
        "pub static CODING_TABLE: [u32; 3] = CODING_TABLE_WORDS;\n"
        "pub const MY_UINT8_CODING_ROOT_IDX: u32 = 2;\n"
        "pub const ECHO_PING_ORDINAL: u64 = 0x0000000000001234;\n"
        "pub const ECHO_PING_REQ_ROOT: Option<u32> = Some(2);\n"
        "pub const ECHO_PING_RESP_ROOT: Option<u32> = None;\n"
        "#[curry::verified]\n"
        "pub fn validate_echo_ping_request(bytes: &[u8], handles: &[HandleInfo]) -> Option<u32> {\n"
        "    validate_transactional(&CODING_TABLE_DATA, ECHO_PING_REQ_ROOT, true, false, ECHO_PING_ORDINAL, bytes, handles)\n"
        "}\n"
        "#[curry::verified]\n"
        "pub fn validate_echo_ping_response(bytes: &[u8], handles: &[HandleInfo]) -> Option<u32> {\n"
        "    validate_transactional(&CODING_TABLE_DATA, ECHO_PING_RESP_ROOT, true, false, ECHO_PING_ORDINAL, bytes, handles)\n"
        "}\n"
        "pub fn validate_request(bytes: &[u8], handles: &[HandleInfo]) -> Option<u32> {\n"
        "    match ord {\n"
        "        ECHO_PING_ORDINAL => validate_echo_ping_request(bytes, handles),\n"
        "        _ => None,\n"
        "    }\n"
        "}\n"
        "pub fn validate_response(bytes: &[u8], handles: &[HandleInfo]) -> Option<u32> {\n"
        "    match ord {\n"
        "        ECHO_PING_ORDINAL => validate_echo_ping_response(bytes, handles),\n"
        "        _ => None,\n"
        "    }\n"
        "}\n"
    )
    lean_direct = (
        "/- block comment def codingBlob : CodingBlob := [0x99#32] -/\n"
        "def codingBlob : CodingBlob := [0x100106#32, 0x20#32, 0x10000a#32]\n"
        "def codingMethodRoots : List CodingMethodRootSummary :=\n"
        "  [{ ordinal := 0x1234#64, twoWay := true, flexible := false, hasRequest := true, hasResponse := true, requestRoot := some 0x2#32, responseRoot := none }]\n"
        "def codingTypeRoots : List CodingTypeRootSummary :=\n"
        '  [{ constName := "MY_UINT8_CODING_ROOT_IDX", rootIdx := 0x2#32 }]\n'
    )
    res, err = _verify_pair(rust_shared, lean_direct, "CODING_TABLE")
    assert err is None and res is not None, err
    assert (
        res.word_count == 3
        and res.method_count == 1
        and res.type_root_count == 1
    )

    # Chunked Lean codingBlob + chunked codingMethodRoots + chunked codingTypeRoots.
    lean_chunked = (
        "private def codingBlob_chunk_0 : CodingBlob := [0x100106#32, 0x20#32]\n\n"
        "private def codingBlob_chunk_1 : CodingBlob := [0x10000a#32]\n\n"
        "def codingBlob : CodingBlob :=\n"
        "  (codingBlob_chunk_0 ++\n"
        "    codingBlob_chunk_1)\n\n"
        "theorem codingBlob_eq : codingTable.encodeBlob = codingBlob := by decide\n"
        "private def codingMethodRoots_chunk_0 : List CodingMethodRootSummary :=\n"
        "  [{ ordinal := 0x1234#64, twoWay := true, flexible := false, hasRequest := true, hasResponse := true, requestRoot := some 0x2#32, responseRoot := none }]\n"
        "def codingMethodRoots : List CodingMethodRootSummary := codingMethodRoots_chunk_0\n"
        "private def codingTypeRoots_chunk_0 : List CodingTypeRootSummary :=\n"
        '  [{ constName := "MY_UINT8_CODING_ROOT_IDX", rootIdx := 0x2#32 }]\n'
        "def codingTypeRoots : List CodingTypeRootSummary := codingTypeRoots_chunk_0\n"
    )
    res_chunked, err_chunked = _verify_pair(
        rust_shared, lean_chunked, "CODING_TABLE"
    )
    assert err_chunked is None and res_chunked is not None, err_chunked
    assert (
        res_chunked.word_count == 3
        and res_chunked.method_count == 1
        and res_chunked.type_root_count == 1
    )

    # Empty library with no methods and no type roots passes when dispatchers are present.
    rust_empty = (
        "pub static CODING_TABLE: [u32; 0] = [];\n"
        "pub fn validate_request(_bytes: &[u8], _handles: &[HandleInfo]) -> Option<u32> { None }\n"
        "pub fn validate_response(_bytes: &[u8], _handles: &[HandleInfo]) -> Option<u32> {\n"
        "    None\n"
        "}\n"
    )
    lean_empty = (
        "def codingBlob : CodingBlob := []\n"
        "def codingMethodRoots : List CodingMethodRootSummary := []\n"
        "def codingTypeRoots : List CodingTypeRootSummary := []\n"
    )
    res_empty, err_empty = _verify_pair(rust_empty, lean_empty, "CODING_TABLE")
    assert err_empty is None and res_empty is not None, err_empty
    assert (
        res_empty.word_count == 0
        and res_empty.method_count == 0
        and res_empty.type_root_count == 0
        and res_empty.verified_table_syms == ("CODING_TABLE",)
    )

    # Multiline wrapped dispatcher arm with trailing comma after `handles` passes.
    rust_multiline_arm = rust_shared.replace(
        "ECHO_PING_ORDINAL => validate_echo_ping_request(bytes, handles),",
        "ECHO_PING_ORDINAL =>\n            validate_echo_ping_request(\n                bytes,\n                handles,\n            ),",
    )
    res_ml, err_ml = _verify_pair(
        rust_multiline_arm, lean_direct, "CODING_TABLE"
    )
    assert err_ml is None and res_ml is not None, err_ml
    assert res_ml.word_count == 3 and res_ml.method_count == 1

    # Positive: persist-facet Rust crates define non-literal u64 aliases like
    # `PERSIST_MAGIC_HEADER_V2: u64 = FIDL_PERSIST_HEADER_V2` and may have 0 protocol methods.
    rust_persist_only = (
        "pub const PERSIST_MAGIC_HEADER_V2: u64 = FIDL_PERSIST_HEADER_V2;\n"
        "pub const MY_UINT8_CODING_ROOT_IDX: u32 = 0;\n"
        "static CODING_TABLE_DATA: [u32; 1] = [0x00010000];\n"
        "pub static CODING_TABLE: [u32; 1] = CODING_TABLE_DATA;\n"
        "pub fn validate_request(_ordinal: u64, _bytes: &[u8], _handles: &[HandleInfo]) -> Option<u32> { None }\n"
        "pub fn validate_response(_ordinal: u64, _bytes: &[u8], _handles: &[HandleInfo]) -> Option<u32> { None }\n"
    )
    lean_persist_only = (
        "def codingBlob : CodingBlob := [0x00010000#32]\n"
        "def codingMethodRoots : List CodingMethodRootSummary := []\n"
        "def codingTypeRoots : List CodingTypeRootSummary :=\n"
        '  [{ constName := "MY_UINT8_CODING_ROOT_IDX", rootIdx := 0x0#32 }]\n'
    )
    res_p, err_p = _verify_pair(
        rust_persist_only, lean_persist_only, "CODING_TABLE"
    )
    assert err_p is None and res_p is not None, err_p
    assert (
        res_p.word_count == 1
        and res_p.method_count == 0
        and res_p.type_root_count == 1
    )

    # Negative: CODING_TABLE mismatch fails.
    _, err_bad = _verify_pair(
        "pub static CODING_TABLE: [u32; 2] = [0x00000001, 0x00000002];\n",
        "def codingBlob : CodingBlob := [0x1#32, 0x3#32]\n"
        "def codingMethodRoots : List CodingMethodRootSummary := []\n"
        "def codingTypeRoots : List CodingTypeRootSummary := []\n",
        "CODING_TABLE",
    )
    assert err_bad is not None

    # Negative: CODING_TABLE matches, but CODING_TABLE_DATA points to different words -> fails!
    rust_bad_data = rust_shared.replace(
        "static CODING_TABLE_DATA: [u32; 3] = CODING_TABLE_WORDS;",
        "static CODING_TABLE_DATA: [u32; 3] = [0x00100106, 0x00000020, 0xdeadbeef];",
    )
    _, err_bad_data = _verify_pair(rust_bad_data, lean_direct, "CODING_TABLE")
    assert err_bad_data is not None and "CODING_TABLE_DATA" in err_bad_data

    # Negative: missing CODING_TABLE_DATA on non-empty table -> fails closed!
    rust_missing_data = rust_shared.replace(
        "static CODING_TABLE_DATA: [u32; 3] = CODING_TABLE_WORDS;\n", ""
    )
    _, err_missing_data = _verify_pair(
        rust_missing_data, lean_direct, "CODING_TABLE"
    )
    assert (
        err_missing_data is not None and "CODING_TABLE_DATA" in err_missing_data
    )

    # Negative: mutated <TYPE>_CODING_ROOT_IDX -> fails!
    rust_bad_type_root = rust_shared.replace(
        "pub const MY_UINT8_CODING_ROOT_IDX: u32 = 2;",
        "pub const MY_UINT8_CODING_ROOT_IDX: u32 = 3;",
    )
    _, err_bad_type_root = _verify_pair(
        rust_bad_type_root, lean_direct, "CODING_TABLE"
    )
    assert (
        err_bad_type_root is not None
        and "MY_UINT8_CODING_ROOT_IDX" in err_bad_type_root
    )

    # Negative: missing <TYPE>_CODING_ROOT_IDX -> fails!
    rust_missing_type_root = rust_shared.replace(
        "pub const MY_UINT8_CODING_ROOT_IDX: u32 = 2;\n", ""
    )
    _, err_missing_type_root = _verify_pair(
        rust_missing_type_root, lean_direct, "CODING_TABLE"
    )
    assert (
        err_missing_type_root is not None
        and "MY_UINT8_CODING_ROOT_IDX" in err_missing_type_root
    )

    # Negative: extra <TYPE>_CODING_ROOT_IDX -> fails!
    rust_extra_type_root = (
        rust_shared + "pub const EXTRA_CODING_ROOT_IDX: u32 = 0;\n"
    )
    _, err_extra_type_root = _verify_pair(
        rust_extra_type_root, lean_direct, "CODING_TABLE"
    )
    assert (
        err_extra_type_root is not None
        and "EXTRA_CODING_ROOT_IDX" in err_extra_type_root
    )

    # Negative: missing validate_request dispatcher -> fails closed!
    rust_no_req_disp = re.sub(
        r"pub fn validate_request\([^)]*\)[^{]*\{.*?\n\}\n",
        "",
        rust_shared,
        flags=re.DOTALL,
    )
    _, err_no_req_disp = _verify_pair(
        rust_no_req_disp, lean_direct, "CODING_TABLE"
    )
    assert err_no_req_disp is not None and "validate_request" in err_no_req_disp

    # Negative: missing validate_response dispatcher -> fails closed!
    rust_no_resp_disp = re.sub(
        r"pub fn validate_response\([^)]*\)[^{]*\{.*?\n\}\n",
        "",
        rust_shared,
        flags=re.DOTALL,
    )
    _, err_no_resp_disp = _verify_pair(
        rust_no_resp_disp, lean_direct, "CODING_TABLE"
    )
    assert (
        err_no_resp_disp is not None and "validate_response" in err_no_resp_disp
    )

    # Negative: wrong REQ_ROOT -> fails!
    rust_bad_root = rust_shared.replace(
        "pub const ECHO_PING_REQ_ROOT: Option<u32> = Some(2);",
        "pub const ECHO_PING_REQ_ROOT: Option<u32> = Some(0);",
    )
    _, err_bad_root = _verify_pair(rust_bad_root, lean_direct, "CODING_TABLE")
    assert err_bad_root is not None

    # Negative: wrong RESP_ROOT -> fails!
    rust_bad_resp = rust_shared.replace(
        "pub const ECHO_PING_RESP_ROOT: Option<u32> = None;",
        "pub const ECHO_PING_RESP_ROOT: Option<u32> = Some(2);",
    )
    _, err_bad_resp = _verify_pair(rust_bad_resp, lean_direct, "CODING_TABLE")
    assert err_bad_resp is not None

    # Negative: wrong ORDINAL -> fails!
    rust_bad_ord = rust_shared.replace(
        "pub const ECHO_PING_ORDINAL: u64 = 0x0000000000001234;",
        "pub const ECHO_PING_ORDINAL: u64 = 0x0000000000009999;",
    )
    _, err_bad_ord = _verify_pair(rust_bad_ord, lean_direct, "CODING_TABLE")
    assert err_bad_ord is not None

    # Negative: wrong flexible flag -> fails!
    rust_bad_flex = rust_shared.replace(
        "ECHO_PING_REQ_ROOT, true, false,",
        "ECHO_PING_REQ_ROOT, true, true,",
    )
    _, err_bad_flex = _verify_pair(rust_bad_flex, lean_direct, "CODING_TABLE")
    assert err_bad_flex is not None


def main(argv: Sequence[str] | None = None) -> int:
    _run_self_tests()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--rust",
        required=True,
        help="Path to generated Rust file containing CODING_TABLE.",
    )
    parser.add_argument(
        "--lean",
        required=True,
        help="Path to generated Lean file containing codingBlob, codingMethodRoots, and codingTypeRoots.",
    )
    parser.add_argument(
        "--symbol",
        default="CODING_TABLE",
        help="Rust static/const symbol name to verify (default: CODING_TABLE).",
    )
    parsed_args = parser.parse_args(
        list(argv) if argv is not None else sys.argv[1:]
    )
    rust_path = _resolve_runfile(str(parsed_args.rust))
    lean_path = _resolve_runfile(str(parsed_args.lean))
    symbol = str(parsed_args.symbol)

    if not rust_path.is_file():
        print(f"ERROR: Rust file not found: {rust_path}", file=sys.stderr)
        return 2
    if not lean_path.is_file():
        print(f"ERROR: Lean file not found: {lean_path}", file=sys.stderr)
        return 2

    rust_text = rust_path.read_text(encoding="utf-8")
    lean_text = lean_path.read_text(encoding="utf-8")
    try:
        result, mismatch_err = _verify_pair(rust_text, lean_text, symbol)
    except ValueError as exc:
        print(
            f"FAIL: verify_coding_table_blob parse error ({rust_path} vs {lean_path}): {exc}",
            file=sys.stderr,
        )
        return 1

    if mismatch_err is not None or result is None:
        print(
            f"FAIL: verify_coding_table_blob mismatch ({rust_path} vs {lean_path}): {mismatch_err}",
            file=sys.stderr,
        )
        return 1

    verified_syms = ", ".join(result.verified_table_syms)
    verified_disps = ", ".join(result.verified_dispatchers)
    print(
        f"PASS: verify_coding_table_blob verified {verified_syms}, "
        f"{result.method_count} method root/ordinal entries, "
        f"{result.type_root_count} type root constants, and "
        f"dispatchers ({verified_disps}) ({result.word_count} u32 words)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
