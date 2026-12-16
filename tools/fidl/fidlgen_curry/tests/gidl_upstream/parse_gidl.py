#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Complete hermetic parser for all 29 upstream Fuchsia FIDL GIDL conformance files.

Parses every `success`, `encode_success`, `decode_success`, `encode_failure`, and
`decode_failure` block from `gidl_files/*.gidl`, resolves types and values against
the compiled `conformance.fidl.json` IR, and writes canonical JSON vectors for both:
  1. Lean `//sdk/vx/tcb/fidl/` (`GidlUpstreamRunner.lean`), and
  2. Rust `vx_fidl_wire` / `vx_fidl_walk` / `vx_fidl` / `fidlgen_curry` host runners.
"""

import argparse
import glob
import hashlib
import json
import os
import struct
import types
from collections.abc import Mapping, Sequence
from typing import Any

# Zircon handle object types & rights matching upstream GIDL / zircon/rights.h.
_OBJ_TYPES = types.MappingProxyType(
    {
        "none": 0,
        "channel": 4,
        "event": 5,
    }
)

_BASE_RIGHTS_BITS = {
    "none": 0x00000000,
    "duplicate": 0x00000001,
    "transfer": 0x00000002,
    "read": 0x00000004,
    "write": 0x00000008,
    "execute": 0x00000010,
    "map": 0x00000020,
    "get_property": 0x00000040,
    "set_property": 0x00000080,
    "enumerate": 0x00000100,
    "destroy": 0x00000200,
    "set_policy": 0x00000400,
    "get_policy": 0x00000800,
    "signal": 0x00001000,
    "signal_peer": 0x00002000,
    "wait": 0x00004000,
    "inspect": 0x00008000,
    "manage_job": 0x00010000,
    "manage_process": 0x00020000,
    "manage_thread": 0x00040000,
    "apply_profile": 0x00080000,
    "same_rights": 0x80000000,
}
_BASIC_RIGHTS = (
    _BASE_RIGHTS_BITS["transfer"]
    | _BASE_RIGHTS_BITS["duplicate"]
    | _BASE_RIGHTS_BITS["wait"]
    | _BASE_RIGHTS_BITS["inspect"]
)
_RIGHTS_BITS = types.MappingProxyType(
    _BASE_RIGHTS_BITS
    | {
        "basic": _BASIC_RIGHTS,
        "event_default": _BASIC_RIGHTS | _BASE_RIGHTS_BITS["signal"],
        "channel_default": (
            (_BASIC_RIGHTS & ~_BASE_RIGHTS_BITS["duplicate"])
            | _BASE_RIGHTS_BITS["read"]
            | _BASE_RIGHTS_BITS["write"]
            | _BASE_RIGHTS_BITS["signal"]
            | _BASE_RIGHTS_BITS["signal_peer"]
        ),
    }
)

_DEFAULT_RIGHTS_FOR_TYPE = types.MappingProxyType(
    {
        "channel": _RIGHTS_BITS["channel_default"],
        "event": _RIGHTS_BITS["event_default"],
    }
)

# Mapping from GIDL error codes to acceptable `Sdk.Vx.Tcb.Fidl.Schema.SchemaError` tags.
_GIDL_TO_SCHEMA_ERRS = types.MappingProxyType(
    {
        "COUNT_EXCEEDS_LIMIT": ("vectorTooLong", "stringTooLong"),
        "ENVELOPE_BYTES_EXCEED_MESSAGE_LENGTH": (
            "tooFewBytes",
            "invalidEnvelopeNumBytes",
        ),
        "ENVELOPE_HANDLES_EXCEED_MESSAGE_LENGTH": (
            "missingHandle",
            "invalidEnvelopeNumHandles",
            "invalidEnvelopeNumBytes",
        ),
        "EXCEEDED_MAX_OUT_OF_LINE_DEPTH": ("depthExceeded",),
        "FLEXIBLE_UNION_UNKNOWN_FIELD": ("unknownStrictUnionOrdinal",),
        "INCORRECT_HANDLE_TYPE": ("handleTypeMismatch",),
        "INVALID_BOOLEAN": ("invalidBool",),
        "INVALID_EMPTY_STRUCT": ("nonZeroPadding",),
        "INVALID_HANDLE_PRESENCE_INDICATOR": ("invalidPresenceIndicator",),
        "INVALID_INLINE_BIT_IN_ENVELOPE": ("invalidEnvelopeFlags",),
        "INVALID_INLINE_MARKER_IN_ENVELOPE": ("invalidEnvelopeFlags",),
        "INVALID_NON_ZERO": ("invalidNonZero",),
        "INVALID_NUM_BYTES_IN_ENVELOPE": (
            "invalidEnvelopeNumBytes",
            "invalidEnvelopeFlags",
            "tooManyBytes",
            "tooFewBytes",
        ),
        "INVALID_NUM_HANDLES_IN_ENVELOPE": (
            "invalidEnvelopeNumHandles",
            "invalidEnvelopeNumBytes",
            "unexpectedHandles",
            "missingHandle",
        ),
        "INVALID_PADDING_BYTE": ("nonZeroPadding",),
        "INVALID_PRESENCE_INDICATOR": ("invalidPresenceIndicator",),
        "MISSING_REQUIRED_HANDLE_RIGHTS": ("handleRightsMismatch",),
        "NON_EMPTY_STRING_WITH_NULL_BODY": ("nonEmptyStringWithNullBody",),
        "NON_EMPTY_VECTOR_WITH_NULL_BODY": (
            "nonEmptyVectorWithNullBody",
            "invalidPresenceIndicator",
        ),
        "NON_NULLABLE_TYPE_WITH_NULL_VALUE": (
            "nonNullableWithNullValue",
            "nonEmptyZeroEnvelope",
            "invalidPresenceIndicator",
        ),
        "NON_RESOURCE_UNKNOWN_HANDLES": (
            "unexpectedHandles",
            "invalidEnvelopeNumHandles",
        ),
        "STRICT_BITS_UNKNOWN_BIT": ("invalidStrictBits",),
        "STRICT_ENUM_UNKNOWN_VALUE": ("invalidStrictEnum",),
        "STRICT_UNION_UNKNOWN_FIELD": ("unknownStrictUnionOrdinal",),
        "STRING_COUNT_EXCEEDS_32_BIT_LIMIT": ("countExceeds32BitLimit",),
        "STRING_NOT_UTF8": ("invalidUtf8",),
        "STRING_TOO_LONG": ("stringTooLong",),
        "TABLE_COUNT_EXCEEDS_32_BIT_LIMIT": ("countExceeds32BitLimit",),
        "TOO_FEW_BYTES": ("tooFewBytes",),
        "TOO_FEW_BYTES_IN_PRIMARY_OBJECT": ("tooFewBytes",),
        "TOO_FEW_HANDLES": ("missingHandle",),
        "TOO_MANY_BYTES_IN_MESSAGE": (
            "tooManyBytes",
            "invalidEnvelopeNumBytes",
        ),
        "TOO_MANY_HANDLES_IN_MESSAGE": (
            "unexpectedHandles",
            "invalidEnvelopeNumHandles",
        ),
        "UNION_FIELD_NOT_SET": (
            "nonEmptyZeroEnvelope",
            "unionOrdinalZeroWithNonNull",
            "invalidUnionOrdinal",
            "nonNullableWithNullValue",
        ),
        "VECTOR_COUNT_EXCEEDS_32_BIT_LIMIT": ("countExceeds32BitLimit",),
    }
)


def _method_ordinal(type_short_name: str) -> int:
    """Deterministic 64-bit FIDL ordinal matching `inject_conformance_protocol.py`."""
    h = hashlib.sha256(
        f"test.conformance/Conformance.Check{type_short_name}".encode()
    ).digest()
    val = int.from_bytes(h[:8], "little") & 0x7FFF_FFFF_FFFF_FFFF
    return val if val != 0 else 1


def _camel_to_snake(name: str) -> str:
    """Convert UpperCamelCase FIDL identifier to fidlgen_curry snake_case."""
    out: list[str] = []
    n = len(name)
    for i, ch in enumerate(name):
        if ch.isupper():
            prev_is_lower_or_digit = i > 0 and (
                name[i - 1].islower() or name[i - 1].isdigit()
            )
            next_is_lower = i + 1 < n and name[i + 1].islower()
            prev_is_upper = i > 0 and name[i - 1].isupper()
            if i > 0 and (
                prev_is_lower_or_digit or (prev_is_upper and next_is_lower)
            ):
                out.append("_")
            out.append(ch.lower())
        else:
            out.append(ch)
    return "".join(out)


# =============================================================================
# Lexer
# =============================================================================


class _Token:
    __slots__ = ("kind", "val", "line")

    def __init__(self, kind: str, val: Any, line: int):
        self.kind = kind
        self.val = val
        self.line = line

    def __repr__(self) -> str:
        return f"_Token({self.kind!r}, {self.val!r}, L{self.line})"


def _unescape_string_bytes(raw: str) -> bytes:
    """Decode a GIDL string literal body into raw bytes (preserving invalid UTF-8)."""
    out = bytearray()
    i = 0
    n = len(raw)
    while i < n:
        ch = raw[i]
        if ch != "\\":
            out.extend(ch.encode("utf-8"))
            i += 1
            continue
        i += 1
        if i >= n:
            raise ValueError("unterminated escape in string")
        esc = raw[i]
        i += 1
        if esc == "n":
            out.append(0x0A)
        elif esc == "r":
            out.append(0x0D)
        elif esc == "t":
            out.append(0x09)
        elif esc == "\\":
            out.append(0x5C)
        elif esc == '"':
            out.append(0x22)
        elif esc == "'":
            out.append(0x27)
        elif esc == "0":
            out.append(0x00)
        elif esc == "x":
            if i + 2 > n:
                raise ValueError(f"short \\x escape in {raw!r}")
            out.append(int(raw[i : i + 2], 16))
            i += 2
        elif esc == "u":
            if i < n and raw[i] == "{":
                end = raw.index("}", i + 1)
                cp = int(raw[i + 1 : end], 16)
                out.extend(chr(cp).encode("utf-8"))
                i = end + 1
            else:
                cp = int(raw[i : i + 4], 16)
                out.extend(chr(cp).encode("utf-8"))
                i += 4
        else:
            raise ValueError(f"unknown escape \\{esc} in {raw!r}")
    return bytes(out)


def _tokenize(text: str) -> list[_Token]:
    tokens: list[_Token] = []
    i = 0
    n = len(text)
    line = 1
    while i < n:
        ch = text[i]
        if ch in " \t\r":
            i += 1
            continue
        if ch == "\n":
            line += 1
            i += 1
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            nl = text.find("\n", i)
            if nl == -1:
                break
            i = nl + 1
            line += 1
            continue
        if ch in "{}[]():,=+-":
            tokens.append(_Token(ch, ch, line))
            i += 1
            continue
        if ch == "#":
            j = i + 1
            while j < n and text[j].isdigit():
                j += 1
            if j == i + 1:
                raise ValueError(f"L{line}: expected handle number after '#'")
            tokens.append(_Token("HANDLE", int(text[i + 1 : j]), line))
            i = j
            continue
        if ch == '"':
            j = i + 1
            while j < n and text[j] != '"':
                if text[j] == "\\":
                    j += 2
                else:
                    if text[j] == "\n":
                        line += 1
                    j += 1
            if j >= n:
                raise ValueError(f"L{line}: unterminated string")
            bs = _unescape_string_bytes(text[i + 1 : j])
            tokens.append(_Token("STR", bs, line))
            i = j + 1
            continue
        if ch == "'":
            j = i + 1
            if j < n and text[j] == "\\":
                j += 2
                if j < n and text[j - 1] == "x":
                    j += 2
            else:
                j += 1
            if j >= n or text[j] != "'":
                raise ValueError(
                    f"L{line}: bad char literal near {text[i:i+10]!r}"
                )
            bs = _unescape_string_bytes(text[i + 1 : j])
            if len(bs) != 1:
                raise ValueError(f"L{line}: char literal not 1 byte: {bs!r}")
            tokens.append(_Token("CHAR", bs[0], line))
            i = j + 1
            continue
        if ch.isdigit():
            j = i
            if text[i : i + 2] in ("0x", "0X"):
                j += 2
                while j < n and (text[j] in "0123456789abcdefABCDEF_"):
                    j += 1
                tokens.append(
                    _Token("INT", int(text[i:j].replace("_", ""), 16), line)
                )
            elif text[i : i + 2] in ("0b", "0B"):
                j += 2
                while j < n and text[j] in "01_":
                    j += 1
                tokens.append(
                    _Token("INT", int(text[i:j].replace("_", ""), 2), line)
                )
            elif text[i : i + 2] in ("0o", "0O"):
                j += 2
                while j < n and text[j] in "01234567_":
                    j += 1
                tokens.append(
                    _Token("INT", int(text[i:j].replace("_", ""), 8), line)
                )
            else:
                is_float = False
                while j < n and (text[j].isdigit() or text[j] == "_"):
                    j += 1
                if j < n and text[j] == ".":
                    is_float = True
                    j += 1
                    while j < n and (text[j].isdigit() or text[j] == "_"):
                        j += 1
                if j < n and text[j] in "eE":
                    is_float = True
                    j += 1
                    if j < n and text[j] in "+-":
                        j += 1
                    while j < n and text[j].isdigit():
                        j += 1
                raw_num = text[i:j].replace("_", "")
                if is_float:
                    tokens.append(_Token("FLOAT", raw_num, line))
                else:
                    tokens.append(_Token("INT", int(raw_num, 10), line))
            i = j
            continue
        if ch.isalpha() or ch == "_":
            j = i
            while j < n and (text[j].isalnum() or text[j] == "_"):
                j += 1
            tokens.append(_Token("IDENT", text[i:j], line))
            i = j
            continue
        raise ValueError(f"L{line}: unexpected char {ch!r}")
    tokens.append(_Token("EOF", None, line))
    return tokens


# =============================================================================
# Parser
# =============================================================================


class _Parser:
    def __init__(self, tokens: Sequence[_Token], filename: str):
        self.tokens = tokens
        self.pos = 0
        self.filename = filename

    def peek(self, offset: int = 0) -> _Token:
        idx = min(self.pos + offset, len(self.tokens) - 1)
        return self.tokens[idx]

    def consume(self, expected_kind: str | None = None) -> _Token:
        tok = self.tokens[self.pos]
        if expected_kind is not None and tok.kind != expected_kind:
            raise ValueError(
                f"{self.filename}:L{tok.line}: expected {expected_kind}, got {tok}"
            )
        self.pos += 1
        return tok

    def match(self, kind: str) -> bool:
        if self.peek().kind == kind:
            self.pos += 1
            return True
        return False

    def parse_file(self) -> list[dict[str, Any]]:
        blocks = []
        while self.peek().kind != "EOF":
            blocks.append(self.parse_block())
        return blocks

    def parse_block(self) -> dict[str, Any]:
        kind_tok = self.consume("IDENT")
        kind = kind_tok.val
        if kind not in (
            "success",
            "encode_success",
            "decode_success",
            "encode_failure",
            "decode_failure",
        ):
            raise ValueError(
                f"{self.filename}:L{kind_tok.line}: unknown block {kind!r}"
            )
        self.consume("(")
        name_bytes = self.consume("STR").val
        name = name_bytes.decode("utf-8")
        self.consume(")")
        self.consume("{")
        body: dict[str, Any] = {
            "file": self.filename,
            "kind": kind,
            "name": name,
        }
        while self.peek().kind != "}":
            field = self.consume("IDENT").val
            self.consume("=")
            if field in (
                "bindings_allowlist",
                "bindings_denylist",
                "bindings_skip",
            ):
                body[field] = self.parse_ident_list()
            elif field == "type":
                body[field] = self.consume("IDENT").val
            elif field == "err":
                body[field] = self.consume("IDENT").val
            elif field == "handle_defs":
                body[field] = self.parse_handle_defs()
            elif field == "bytes":
                body[field] = self.parse_bytes_map()
            elif field == "handles":
                body[field] = self.parse_handles_map()
            elif field == "handle_dispositions":
                body[field] = self.parse_handle_dispositions_map()
            elif field == "value":
                body[field] = self.parse_value()
            else:
                raise ValueError(
                    f"{self.filename}:L{self.peek().line}: unknown block field {field!r}"
                )
            self.match(",")
        self.consume("}")
        return body

    def parse_ident_list(self) -> list[str]:
        self.consume("[")
        items = []
        while self.peek().kind != "]":
            items.append(self.consume("IDENT").val)
            self.match(",")
        self.consume("]")
        return items

    def parse_rights_expr(self) -> int:
        val = self._parse_rights_term()
        while self.peek().kind in ("+", "-"):
            op = self.consume().kind
            rhs = self._parse_rights_term()
            if op == "+":
                val |= rhs
            else:
                val &= ~rhs
        return val

    def _parse_rights_term(self) -> int:
        tok = self.consume("IDENT")
        if tok.val not in _RIGHTS_BITS:
            raise ValueError(
                f"{self.filename}:L{tok.line}: unknown rights {tok.val!r}"
            )
        return _RIGHTS_BITS[tok.val]

    def parse_handle_defs(self) -> dict[int, tuple[int, int]]:
        self.consume("{")
        defs: dict[int, tuple[int, int]] = {}
        while self.peek().kind != "}":
            hid = self.consume("HANDLE").val
            self.consume("=")
            htype_name = self.consume("IDENT").val
            if htype_name not in _OBJ_TYPES:
                raise ValueError(
                    f"{self.filename}:L{self.peek().line}: unknown handle type {htype_name!r}"
                )
            obj_type = _OBJ_TYPES[htype_name]
            rights = _DEFAULT_RIGHTS_FOR_TYPE[htype_name]
            self.consume("(")
            while self.peek().kind != ")":
                key = self.consume("IDENT").val
                self.consume(":")
                if key == "rights":
                    rights = self.parse_rights_expr()
                else:
                    raise ValueError(
                        f"{self.filename}:L{self.peek().line}: unknown handle_def arg {key!r}"
                    )
                self.match(",")
            self.consume(")")
            defs[hid] = (obj_type, rights)
            self.match(",")
        self.consume("}")
        return defs

    def parse_bytes_map(self) -> dict[str, bytes]:
        self.consume("{")
        res: dict[str, bytes] = {}
        while self.peek().kind != "}":
            fmt = self.consume("IDENT").val
            self.consume("=")
            res[fmt] = self.parse_byte_list()
            self.match(",")
        self.consume("}")
        return res

    def parse_byte_list(self) -> bytes:
        self.consume("[")
        out = bytearray()
        while self.peek().kind != "]":
            tok = self.peek()
            if tok.kind == "INT":
                self.consume()
                if not (0 <= tok.val <= 255):
                    raise ValueError(
                        f"{self.filename}:L{tok.line}: byte out of range {tok.val}"
                    )
                out.append(tok.val)
            elif tok.kind == "CHAR":
                self.consume()
                out.append(tok.val)
            elif tok.kind == "STR":
                self.consume()
                out.extend(tok.val)
            elif tok.kind == "IDENT" and tok.val == "padding":
                self.consume()
                self.consume(":")
                cnt = self.consume("INT").val
                out.extend(bytes(cnt))
            elif tok.kind == "IDENT" and tok.val == "repeat":
                self.consume()
                self.consume("(")
                bval = self.consume("INT").val
                self.consume(")")
                self.consume(":")
                cnt = self.consume("INT").val
                out.extend(bytes([bval]) * cnt)
            elif tok.kind == "IDENT" and tok.val == "num":
                self.consume()
                self.consume("(")
                neg = self.match("-")
                ival = self.consume("INT").val
                if neg:
                    ival = -ival
                self.consume(")")
                self.consume(":")
                width = self.consume("INT").val
                if width < 1 or width > 16:
                    raise ValueError(
                        f"{self.filename}:L{tok.line}: bad num width {width}"
                    )
                mask = (1 << (8 * width)) - 1
                out.extend((ival & mask).to_bytes(width, "little"))
            else:
                raise ValueError(
                    f"{self.filename}:L{tok.line}: unexpected token in bytes: {tok}"
                )
            self.match(",")
        self.consume("]")
        return bytes(out)

    def parse_handles_map(self) -> dict[str, list[int]]:
        self.consume("{")
        res: dict[str, list[int]] = {}
        while self.peek().kind != "}":
            fmt = self.consume("IDENT").val
            self.consume("=")
            res[fmt] = self.parse_handle_list()
            self.match(",")
        self.consume("}")
        return res

    def parse_handle_list(self) -> list[int]:
        self.consume("[")
        hs = []
        while self.peek().kind != "]":
            hs.append(self.consume("HANDLE").val)
            self.match(",")
        self.consume("]")
        return hs

    def parse_handle_dispositions_map(self) -> dict[str, list[dict[str, Any]]]:
        self.consume("{")
        res: dict[str, list[dict[str, Any]]] = {}
        while self.peek().kind != "}":
            fmt = self.consume("IDENT").val
            self.consume("=")
            self.consume("[")
            disps: list[dict[str, Any]] = []
            while self.peek().kind != "]":
                self.consume("{")
                hid = self.consume("HANDLE").val
                d: dict[str, Any] = {"handle": hid}
                while self.match(","):
                    if self.peek().kind == "}":
                        break
                    key = self.consume("IDENT").val
                    self.consume(":")
                    if key == "type":
                        tname = self.consume("IDENT").val
                        d["obj_type"] = _OBJ_TYPES[tname]
                    elif key == "rights":
                        d["rights"] = self.parse_rights_expr()
                    else:
                        raise ValueError(
                            f"{self.filename}:L{self.peek().line}: bad disposition key {key!r}"
                        )
                self.consume("}")
                disps.append(d)
                self.match(",")
            self.consume("]")
            res[fmt] = disps
            self.match(",")
        self.consume("}")
        return res

    def parse_value(self) -> Any:
        tok = self.peek()
        if tok.kind == "STR":
            self.consume()
            return ("str", tok.val)
        if tok.kind == "HANDLE":
            self.consume()
            return ("handle", tok.val)
        if tok.kind == "-":
            self.consume()
            nxt = self.peek()
            if nxt.kind == "INT":
                self.consume()
                return ("int", -nxt.val)
            if nxt.kind == "FLOAT":
                self.consume()
                return ("float_str", "-" + nxt.val)
            if nxt.kind == "IDENT" and nxt.val in ("Infinity", "NaN"):
                self.consume()
                return ("float_str", "-" + nxt.val)
            raise ValueError(
                f"{self.filename}:L{nxt.line}: unexpected after '-': {nxt}"
            )
        if tok.kind == "INT":
            self.consume()
            return ("int", tok.val)
        if tok.kind == "FLOAT":
            self.consume()
            return ("float_str", tok.val)
        if tok.kind == "[":
            self.consume()
            elems: list[Any] = []
            while self.peek().kind != "]":
                if (
                    self.peek().kind == "IDENT"
                    and self.peek().val == "repeat"
                    and self.peek(1).kind == "("
                ):
                    self.consume("IDENT")
                    self.consume("(")
                    item = self.parse_value()
                    self.consume(")")
                    self.consume(":")
                    cnt = self.consume("INT").val
                    elems.extend([item] * cnt)
                else:
                    elems.append(self.parse_value())
                self.match(",")
            self.consume("]")
            return ("list", elems)
        if tok.kind == "IDENT":
            name = tok.val
            if name == "true":
                self.consume()
                return ("bool", True)
            if name == "false":
                self.consume()
                return ("bool", False)
            if name == "null":
                self.consume()
                return ("null", None)
            if name in ("NaN", "Infinity"):
                self.consume()
                return ("float_str", name)
            if name == "raw_float":
                self.consume()
                self.consume("(")
                bits = self.consume("INT").val
                self.consume(")")
                return ("raw_float", bits)
            if name == "restrict":
                self.consume()
                self.consume("(")
                hid = self.consume("HANDLE").val
                r_obj_type: int | None = None
                r_rights: int | None = None
                while self.match(","):
                    if self.peek().kind == ")":
                        break
                    key = self.consume("IDENT").val
                    self.consume(":")
                    if key == "type":
                        r_obj_type = _OBJ_TYPES[self.consume("IDENT").val]
                    elif key == "rights":
                        r_rights = self.parse_rights_expr()
                    else:
                        raise ValueError(
                            f"{self.filename}:L{self.peek().line}: bad restrict arg {key!r}"
                        )
                self.consume(")")
                return ("restrict", hid, r_obj_type, r_rights)
            if name == "decode":
                self.consume()
                self.consume("(")
                self.consume("{")
                dbody: dict[str, Any] = {}
                while self.peek().kind != "}":
                    k = self.consume("IDENT").val
                    self.consume("=")
                    if k == "type":
                        dbody[k] = self.consume("IDENT").val
                    elif k == "bytes":
                        dbody[k] = self.parse_bytes_map()
                    elif k == "handles":
                        dbody[k] = self.parse_handles_map()
                    else:
                        raise ValueError(
                            f"{self.filename}:L{self.peek().line}: bad decode arg {k!r}"
                        )
                    self.match(",")
                self.consume("}")
                self.consume(")")
                return ("decode", dbody)
            # Record: TypeName { field: val, ... }
            self.consume()
            self.consume("{")
            fields: list[tuple[Any, Any]] = []
            while self.peek().kind != "}":
                ftok = self.peek()
                if ftok.kind == "IDENT":
                    fname: Any = self.consume().val
                elif ftok.kind == "INT":
                    fname = self.consume().val
                else:
                    raise ValueError(
                        f"{self.filename}:L{ftok.line}: expected field name/ordinal, got {ftok}"
                    )
                self.consume(":")
                if isinstance(fname, int) and self.peek().kind == "{":
                    fval = self.parse_unknown_data()
                else:
                    fval = self.parse_value()
                fields.append((fname, fval))
                self.match(",")
            self.consume("}")
            return ("record", name, fields)
        raise ValueError(
            f"{self.filename}:L{tok.line}: unexpected token in value: {tok}"
        )

    def parse_unknown_data(self) -> tuple[str, bytes, list[int]]:
        self.consume("{")
        bs = b""
        hs: list[int] = []
        while self.peek().kind != "}":
            k = self.consume("IDENT").val
            self.consume("=")
            if k == "bytes":
                bs = self.parse_byte_list()
            elif k == "handles":
                hs = self.parse_handle_list()
            else:
                raise ValueError(
                    f"{self.filename}:L{self.peek().line}: bad unknown data key {k!r}"
                )
            self.match(",")
        self.consume("}")
        return ("unknown_data", bs, hs)


# =============================================================================
# IR-guided Value Lowering to Lean FidlValue JSON
# =============================================================================


class _IrIndex:
    def __init__(self, ir: Mapping[str, Any]):
        self.structs: dict[str, dict[str, Any]] = {}
        self.tables: dict[str, dict[str, Any]] = {}
        self.unions: dict[str, dict[str, Any]] = {}
        self.enums: dict[str, dict[str, Any]] = {}
        self.bits: dict[str, dict[str, Any]] = {}
        self.protocols: set[str] = set()
        self.nonzero_types: set[str] = set()

        for d in ir.get("struct_declarations", []):
            self.structs[d["name"]] = d
        for d in ir.get("table_declarations", []):
            self.tables[d["name"]] = d
        for d in ir.get("union_declarations", []):
            self.unions[d["name"]] = d
        for d in ir.get("enum_declarations", []):
            self.enums[d["name"]] = d
        for d in ir.get("bits_declarations", []):
            self.bits[d["name"]] = d
        for d in ir.get("protocol_declarations", []):
            self.protocols.add(d["name"])

        # Identify `nonzero.test.fidl` declarations (experimental `:nonzero` constraint).
        for name, d in self.structs.items():
            loc = d.get("location", {}).get("filename", "")
            if loc.endswith("nonzero.test.fidl"):
                self.nonzero_types.add(name.split("/")[-1])

    def fq(self, short: str) -> str:
        return short if "/" in short else f"test.conformance/{short}"

    def decl_kind(self, fq: str) -> str:
        if fq in self.structs:
            return "struct"
        if fq in self.tables:
            return "table"
        if fq in self.unions:
            return "union"
        if fq in self.enums:
            return "enum"
        if fq in self.bits:
            return "bits"
        if fq in self.protocols:
            return "protocol"
        raise KeyError(f"unknown IR declaration: {fq}")

    def is_empty_struct(self, short: str) -> bool:
        fq = self.fq(short)
        return (
            fq in self.structs and len(self.structs[fq].get("members", [])) == 0
        )

    def type_has_float(
        self, ir_ty: dict[str, Any], seen: set[str] | None = None
    ) -> bool:
        if seen is None:
            seen = set()
        k = ir_ty["kind_v2"]
        if k == "primitive":
            return ir_ty["subtype"] in ("float32", "float64")
        if k in ("vector", "array"):
            return self.type_has_float(ir_ty["element_type"], seen)
        if k == "identifier":
            ident = ir_ty["identifier"]
            if ident in seen:
                return False
            seen.add(ident)
            dk = self.decl_kind(ident)
            if dk == "struct":
                return any(
                    self.type_has_float(m["type"], seen)
                    for m in self.structs[ident]["members"]
                )
            if dk == "table":
                return any(
                    self.type_has_float(m["type"], seen)
                    for m in self.tables[ident]["members"]
                )
            if dk == "union":
                return any(
                    self.type_has_float(m["type"], seen)
                    for m in self.unions[ident]["members"]
                )
        return False


def _handle_tuple(
    hid: int, handle_defs: Mapping[int, tuple[int, int]]
) -> list[int]:
    if hid not in handle_defs:
        raise KeyError(f"undefined handle #{hid}")
    obj_type, rights = handle_defs[hid]
    # Deterministic non-zero raw handle number: 0x100 + hid
    return [0x100 + hid, obj_type, rights]


def _default_value_for_type(
    ir: _IrIndex, ir_ty: Mapping[str, Any], meta: dict[str, Any]
) -> dict[str, Any]:
    """Zero / null default for omitted GIDL struct fields."""
    k = ir_ty["kind_v2"]
    if k == "primitive":
        sub = ir_ty["subtype"]
        if sub == "bool":
            return {"k": "bool", "v": False}
        if sub in ("float32", "float64"):
            meta["has_float"] = True
            return {"k": sub, "v": 0}
        return {"k": sub, "v": 0}
    if k == "string":
        if ir_ty.get("nullable", False):
            return {"k": "string", "v": None}
        return {"k": "string", "v": ""}
    if k == "vector":
        if ir_ty.get("nullable", False):
            return {"k": "vector", "v": None}
        return {"k": "vector", "v": []}
    if k == "array":
        cnt = ir_ty["element_count"]
        return {
            "k": "array",
            "v": [
                _default_value_for_type(ir, ir_ty["element_type"], meta)
                for _ in range(cnt)
            ],
        }
    if k in ("handle", "endpoint"):
        return {"k": "handle", "v": None}
    if k == "identifier":
        ident = ir_ty["identifier"]
        nullable = ir_ty.get("nullable", False)
        dk = ir.decl_kind(ident)
        if dk == "struct":
            if nullable:
                return {"k": "boxAbsent"}
            st = ir.structs[ident]
            return {
                "k": "struct",
                "v": [
                    _default_value_for_type(ir, m["type"], meta)
                    for m in st["members"]
                ],
            }
        if dk == "table":
            return {"k": "table", "v": []}
        if dk == "union":
            if nullable:
                return {"k": "unionAbsent"}
            raise ValueError(
                f"cannot synthesize default for non-optional union {ident}"
            )
        if dk == "enum":
            return {"k": ir.enums[ident]["type"], "v": 0}
        if dk == "bits":
            return {"k": ir.bits[ident]["type"]["subtype"], "v": 0}
        if dk == "protocol":
            return {"k": "handle", "v": None}
    raise ValueError(f"unsupported default IR type: {ir_ty}")


def _int_to_unsigned(val: int, subtype: str) -> int:
    widths = {
        "int8": 8,
        "uint8": 8,
        "int16": 16,
        "uint16": 16,
        "int32": 32,
        "uint32": 32,
        "int64": 64,
        "uint64": 64,
    }
    w = widths[subtype]
    return val & ((1 << w) - 1)


def _float_to_bits(ast: Any, subtype: str) -> int:
    kind, val = ast[0], ast[1]
    if kind == "raw_float":
        return int(val)
    if kind == "int":
        fval = float(val)
    elif kind == "float_str":
        if val == "NaN":
            fval = float("nan")
        elif val == "-NaN":
            fval = -float("nan")
        elif val == "Infinity":
            fval = float("inf")
        elif val == "-Infinity":
            fval = float("-inf")
        else:
            fval = float(val)
    else:
        raise ValueError(f"expected float literal, got {ast}")
    if subtype == "float32":
        return int(struct.unpack("<I", struct.pack("<f", fval))[0])
    return int(struct.unpack("<Q", struct.pack("<d", fval))[0])


def _lower_value(
    ir: _IrIndex,
    ir_ty: Mapping[str, Any],
    ast: Any,
    handle_defs: Mapping[int, tuple[int, int]],
    meta: dict[str, Any],
) -> dict[str, Any]:
    """Lower a parsed GIDL value AST into Lean `GidlUpstreamRunner.lean` FidlValue JSON."""
    if ast[0] == "decode":
        meta["has_decode_expr"] = True
        dbody = ast[1]
        return {
            "k": "decode_expr",
            "type": dbody["type"],
            "bytes": dbody.get("bytes", {}).get("v2", b"").hex(),
            "handles": [
                _handle_tuple(h, handle_defs)
                for h in dbody.get("handles", {}).get("v2", [])
            ],
        }

    k = ir_ty["kind_v2"]
    if k == "primitive":
        sub = ir_ty["subtype"]
        if sub == "bool":
            if ast[0] != "bool":
                raise ValueError(f"expected bool, got {ast}")
            return {"k": "bool", "v": ast[1]}
        if sub in ("float32", "float64"):
            meta["has_float"] = True
            return {"k": sub, "v": _float_to_bits(ast, sub)}
        if ast[0] != "int":
            raise ValueError(f"expected int for {sub}, got {ast}")
        return {"k": sub, "v": _int_to_unsigned(ast[1], sub)}

    if k == "string":
        if ast[0] == "null":
            return {"k": "string", "v": None}
        if ast[0] == "str":
            return {"k": "string", "v": ast[1].hex()}
        raise ValueError(f"expected string/null, got {ast}")

    if k in ("handle", "endpoint"):
        spec_obj_type = (
            _OBJ_TYPES["channel"]
            if k == "endpoint"
            else int(ir_ty.get("obj_type", 0))
        )
        spec_rights = (
            _RIGHTS_BITS["channel_default"]
            if k == "endpoint"
            else int(ir_ty.get("rights", _RIGHTS_BITS["same_rights"]))
        )
        if ast[0] == "null":
            return {"k": "handle", "v": None}
        if ast[0] == "handle":
            tup = _handle_tuple(ast[1], handle_defs)
            meta.setdefault("_schema_encode_disps", []).append(
                [tup[0], spec_obj_type, spec_rights]
            )
            return {"k": "handle", "v": tup}
        if ast[0] == "restrict":
            meta["has_restrict"] = True
            _, hid, r_type, r_rights = ast
            hval, def_type, def_rights = _handle_tuple(hid, handle_defs)
            obj_type = r_type if r_type is not None else def_type
            rights = r_rights if r_rights is not None else def_rights
            if (def_rights & ~rights) != 0:
                meta["needs_rights_attenuation"] = True
                meta.setdefault("expected_attenuated_handles", []).append(
                    [hval, rights]
                )
            meta.setdefault("_schema_encode_disps", []).append(
                [hval, spec_obj_type, spec_rights]
            )
            return {"k": "handle", "v": [hval, obj_type, rights]}
        raise ValueError(f"expected handle/null/restrict, got {ast}")

    if k == "vector":
        if ast[0] == "null":
            return {"k": "vector", "v": None}
        if ast[0] == "list":
            elem_ty = ir_ty["element_type"]
            return {
                "k": "vector",
                "v": [
                    _lower_value(ir, elem_ty, e, handle_defs, meta)
                    for e in ast[1]
                ],
            }
        raise ValueError(f"expected list/null for vector, got {ast}")

    if k == "array":
        if ast[0] == "list":
            elem_ty = ir_ty["element_type"]
            return {
                "k": "array",
                "v": [
                    _lower_value(ir, elem_ty, e, handle_defs, meta)
                    for e in ast[1]
                ],
            }
        raise ValueError(f"expected list for array, got {ast}")

    if k == "identifier":
        ident = ir_ty["identifier"]
        nullable = ir_ty.get("nullable", False)
        dk = ir.decl_kind(ident)

        if dk == "protocol":
            return _lower_value(
                ir, {"kind_v2": "endpoint"}, ast, handle_defs, meta
            )

        if dk == "enum":
            sub = ir.enums[ident]["type"]
            if ast[0] != "int":
                raise ValueError(f"expected int for enum {ident}, got {ast}")
            return {"k": sub, "v": _int_to_unsigned(ast[1], sub)}

        if dk == "bits":
            sub = ir.bits[ident]["type"]["subtype"]
            if ast[0] != "int":
                raise ValueError(f"expected int for bits {ident}, got {ast}")
            return {"k": sub, "v": _int_to_unsigned(ast[1], sub)}

        if dk == "struct":
            if nullable:
                if ast[0] == "null":
                    return {"k": "boxAbsent"}
                inner = _lower_value(
                    ir, {**ir_ty, "nullable": False}, ast, handle_defs, meta
                )
                return {"k": "boxPresent", "v": inner}
            if ast[0] == "null":
                # Non-nullable struct given null (e.g. encode_failure)
                return {"k": "boxAbsent"}
            if ast[0] != "record":
                raise ValueError(
                    f"expected struct record for {ident}, got {ast}"
                )
            _, _rec_name, rec_fields = ast
            fmap = {fn: fv for fn, fv in rec_fields}
            st = ir.structs[ident]
            out_fields = []
            for m in st["members"]:
                mname = m["name"]
                if mname in fmap:
                    out_fields.append(
                        _lower_value(
                            ir, m["type"], fmap[mname], handle_defs, meta
                        )
                    )
                else:
                    out_fields.append(
                        _default_value_for_type(ir, m["type"], meta)
                    )
            return {"k": "struct", "v": out_fields}

        if dk == "table":
            if ast[0] != "record":
                raise ValueError(
                    f"expected table record for {ident}, got {ast}"
                )
            _, _rec_name, rec_fields = ast
            tb = ir.tables[ident]
            by_name = {m["name"]: m for m in tb["members"]}
            entries: list[dict[str, Any]] = []
            for fname, fval in rec_fields:
                if isinstance(fname, int):
                    meta["has_unknown_data_in_value"] = True
                    _, ubytes, uhandles = fval
                    hs = [_handle_tuple(h, handle_defs) for h in uhandles]
                    if len(ubytes) <= 4:
                        padded = ubytes + bytes(4 - len(ubytes))
                        entries.append(
                            {
                                "ord": fname,
                                "known": False,
                                "inline": True,
                                "data": int.from_bytes(padded, "little"),
                                "handles": hs,
                            }
                        )
                    else:
                        entries.append(
                            {
                                "ord": fname,
                                "known": False,
                                "inline": False,
                                "bytes": ubytes.hex(),
                                "handles": hs,
                            }
                        )
                else:
                    if fname not in by_name:
                        raise ValueError(
                            f"unknown table field {fname} on {ident}"
                        )
                    m = by_name[fname]
                    # Omitted / null field in table record is unset in GIDL
                    if fval[0] == "null" and not _is_nullable_ir_type(
                        m["type"]
                    ):
                        continue
                    entries.append(
                        {
                            "ord": m["ordinal"],
                            "known": True,
                            "v": _lower_value(
                                ir, m["type"], fval, handle_defs, meta
                            ),
                        }
                    )
            entries.sort(key=lambda e: e["ord"])
            return {"k": "table", "v": entries}

        if dk == "union":
            if ast[0] == "null":
                return {"k": "unionAbsent"}
            if ast[0] != "record":
                raise ValueError(
                    f"expected union record for {ident}, got {ast}"
                )
            _, _rec_name, rec_fields = ast
            if len(rec_fields) == 0:
                return {"k": "unionAbsent"}
            if len(rec_fields) != 1:
                raise ValueError(
                    f"union record {ident} has {len(rec_fields)} fields"
                )
            fname, fval = rec_fields[0]
            un = ir.unions[ident]
            if isinstance(fname, int):
                if fval[0] == "null":
                    meta["has_dropped_unknown_union"] = True
                    return {"k": "unionUnknownDropped", "ord": fname}
                meta["has_unknown_data_in_value"] = True
                _, ubytes, uhandles = fval
                hs = [_handle_tuple(h, handle_defs) for h in uhandles]
                if len(ubytes) <= 4:
                    padded = ubytes + bytes(4 - len(ubytes))
                    return {
                        "k": "unionUnknown",
                        "ord": fname,
                        "inline": True,
                        "data": int.from_bytes(padded, "little"),
                        "handles": hs,
                    }
                return {
                    "k": "unionUnknown",
                    "ord": fname,
                    "inline": False,
                    "bytes": ubytes.hex(),
                    "handles": hs,
                }
            by_name = {m["name"]: m for m in un["members"]}
            if fname not in by_name:
                raise ValueError(f"unknown union variant {fname} on {ident}")
            m = by_name[fname]
            return {
                "k": "union",
                "ord": m["ordinal"],
                "v": _lower_value(ir, m["type"], fval, handle_defs, meta),
            }

    raise ValueError(f"unsupported IR type {ir_ty} for AST {ast}")


def _is_nullable_ir_type(ir_ty: dict[str, Any]) -> bool:
    return bool(ir_ty.get("nullable", False))


def _top_type_name(block: dict[str, Any]) -> str:
    if "type" in block:
        return str(block["type"])
    val = block.get("value")
    if val is not None:
        if val[0] == "record":
            return str(val[1])
        if val[0] == "decode":
            return str(val[1]["type"])
    raise ValueError(
        f"cannot determine top-level type for {block['file']}::{block['name']}"
    )


def _parse_all_gidl(
    gidl_dir: str | None,
    ir_path: str,
    explicit_files: Sequence[str] | None = None,
) -> list[dict[str, Any]]:
    with open(ir_path) as f:
        ir_raw = json.load(f)
    ir = _IrIndex(ir_raw)

    if explicit_files:
        gidl_paths = sorted(explicit_files, key=lambda p: os.path.basename(p))
    elif gidl_dir is not None:
        gidl_paths = sorted(glob.glob(os.path.join(gidl_dir, "*.gidl")))
    else:
        raise RuntimeError("either --gidl-dir or --gidl-files is required")
    if len(gidl_paths) != 29:
        raise RuntimeError(f"expected 29 .gidl files, found {len(gidl_paths)}")

    vectors: list[dict[str, Any]] = []
    seen_ids: dict[str, int] = {}

    for p in gidl_paths:
        fname = os.path.basename(p)
        stem = fname[:-5]  # strip .gidl
        with open(p) as f:
            text = f.read()
        toks = _tokenize(text)
        blocks = _Parser(toks, fname).parse_file()

        for b in blocks:
            kind = b["kind"]
            name = b["name"]
            base_id = f"{stem}::{kind}::{name}"
            cnt = seen_ids.get(base_id, 0) + 1
            seen_ids[base_id] = cnt
            vid = base_id if cnt == 1 else f"{base_id}#{cnt}"

            top_ty = _top_type_name(b)
            fq_ty = ir.fq(top_ty)
            is_empty = ir.is_empty_struct(top_ty)
            handle_defs: dict[int, tuple[int, int]] = b.get("handle_defs", {})

            wire_bytes = b.get("bytes", {}).get("v2", b"")
            wire_handles_ids = b.get("handles", {}).get("v2", [])
            wire_handles = [
                _handle_tuple(h, handle_defs) for h in wire_handles_ids
            ]

            disp_raw = b.get("handle_dispositions", {}).get("v2")
            handle_dispositions = None
            if disp_raw is not None:
                handle_dispositions = []
                for d in disp_raw:
                    hval, def_type, def_rights = _handle_tuple(
                        d["handle"], handle_defs
                    )
                    handle_dispositions.append(
                        [
                            hval,
                            d.get("obj_type", def_type),
                            d.get("rights", def_rights),
                        ]
                    )
                if not wire_handles:
                    wire_handles = list(handle_dispositions)

            meta: dict[str, Any] = {
                "has_float": ir.type_has_float(
                    {
                        "kind_v2": "identifier",
                        "identifier": fq_ty,
                        "nullable": False,
                    }
                ),
                "has_restrict": False,
                "needs_rights_attenuation": False,
                "expected_attenuated_handles": [],
                "has_handle_dispositions": handle_dispositions is not None,
                "has_decode_expr": False,
                "has_unknown_data_in_value": False,
                "is_nonzero_type": top_ty in ir.nonzero_types,
            }

            val_json = None
            if "value" in b:
                root_ir_ty = {
                    "kind_v2": "identifier",
                    "identifier": fq_ty,
                    "nullable": False,
                }
                val_json = _lower_value(
                    ir, root_ir_ty, b["value"], handle_defs, meta
                )
            schema_encode_disps = meta.pop("_schema_encode_disps", [])
            expected_encode_dispositions = (
                handle_dispositions
                if handle_dispositions is not None
                else schema_encode_disps
            )

            # Determine Rust coding-table validator method name & ordinal.
            # Empty structs are validated via `GidlWrap<EmptyStruct>` (identical 1B + 7B pad).
            rust_ty = f"GidlWrap{top_ty}" if is_empty else top_ty
            rust_ordinal = _method_ordinal(rust_ty)
            rust_validate_fn = (
                f"validate_conformance_check_{_camel_to_snake(rust_ty)}_request"
            )

            gidl_err = b.get("err")
            schema_errs: list[str] = []
            if kind in ("decode_failure", "encode_failure"):
                if not gidl_err:
                    raise ValueError(f"{vid}: {kind} missing 'err' field")
                if gidl_err not in _GIDL_TO_SCHEMA_ERRS:
                    raise ValueError(
                        f"{vid}: unmapped GIDL error code {gidl_err!r}"
                    )
                schema_errs = list(_GIDL_TO_SCHEMA_ERRS[gidl_err])
            elif gidl_err is not None:
                if gidl_err not in _GIDL_TO_SCHEMA_ERRS:
                    raise ValueError(
                        f"{vid}: unmapped GIDL error code {gidl_err!r}"
                    )
                schema_errs = list(_GIDL_TO_SCHEMA_ERRS[gidl_err])

            vec: dict[str, Any] = {
                "id": vid,
                "file": fname,
                "name": name,
                "kind": kind,
                "type": top_ty,
                "is_empty_struct": is_empty,
                "rust_type": rust_ty,
                "ordinal": rust_ordinal,
                "rust_validate_fn": rust_validate_fn,
                "bytes": wire_bytes.hex(),
                "handles": wire_handles,
                "handle_dispositions": handle_dispositions,
                "expected_encode_dispositions": expected_encode_dispositions,
                "value": val_json,
                "gidl_err": gidl_err,
                "schema_errs": schema_errs,
                "bindings_allowlist": b.get("bindings_allowlist"),
                "bindings_denylist": b.get("bindings_denylist"),
                "bindings_skip": b.get("bindings_skip"),
                "meta": meta,
            }
            vectors.append(vec)

    return vectors


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--gidl-dir", default=None)
    ap.add_argument("--gidl-files", nargs="*", default=[])
    ap.add_argument("--ir", required=True)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    explicit = tuple(tok for raw in args.gidl_files for tok in raw.split())
    vectors = _parse_all_gidl(
        args.gidl_dir, args.ir, explicit if explicit else None
    )
    with open(args.out, "w") as f:
        json.dump(vectors, f, separators=(",", ":"))
    print(f"Parsed {len(vectors)} vectors from 29 .gidl files -> {args.out}")


if __name__ == "__main__":
    main()
