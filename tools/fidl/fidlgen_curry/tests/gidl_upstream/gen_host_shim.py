#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Generate `#![no_std]` C ABI host FFI shim for `//tools/fidl/fidlgen_curry/tests/gidl_upstream`.

Wraps:
  1. `fidl_gidl_upstream_ct` (`--facets coding_table`, all conformance methods & events):
     - `gidl_upstream_validate_request` (library ordinal dispatcher)
     - `gidl_upstream_validate_by_ordinal` (per-method `validate_conformance_check_*_request`)
  2. `fidl_gidl_upstream_bindings` (`--facets types,coding_table,server,async_client`):
     - `gidl_upstream_decode_binding` & `gidl_upstream_decode_and_verify_binding`
       (calls generated `decode_conformance_request` across ALL conformance types AND verifies
        decoded Rust struct/table/union/enum/bits/primitive/float/string/array/vector/handle
        values field-by-field against GIDL's expected `v["value"]`, preventing spurious `Drop`
        closes on decoded owned handles)
     - `gidl_upstream_decode_event_by_ordinal` & `gidl_upstream_decode_and_verify_event`
       (calls generated `ConformanceAsyncProxy::decode_on_*_event` across ALL conformance types,
        verifying decoded field values wherever typed and exact attenuated handle rights)
     - `gidl_upstream_encode_handle_disp_probe` & `gidl_upstream_encode_binding`
       (calls generated `ConformanceAsyncProxy` / `persist_into` for RFC-0028 dispositions)
  3. `fidl_gidl_upstream_persist` (`--facets persist`):
     - `gidl_upstream_unpersist_by_type_ord` & `gidl_upstream_unpersist_and_verify`
       (calls generated `unpersist_<snake_ty>` across all persistable non-resource conformance
        types and verifies decoded field values, including flexible/strict enums and bits)
  4. `vx_fidl_wire::check_header_with_flags` (exercises RFC-0138 `dynamic_flags` for `BUG-R5`).
  5. Capturing Zircon syscall stubs (`zx_handle_replace`, `zx_handle_close`,
     `zx_channel_write`, `zx_channel_write_etc`) with `REPLACE_LOG` FFI getters
     (`gidl_upstream_replace_entry_handle`, `gidl_upstream_replace_entry_rights`) so exact
     attenuated `(handle, rights)` pairs and handle dispositions are verified directly.
"""

import argparse
import hashlib
import json
import re
import struct
from collections.abc import Mapping, Sequence
from typing import Any

# Representative types covered by the handwritten Rust encode-disposition harness (`encode_binding`).
# The decode lane (`gidl_upstream_decode_and_verify_binding`) runs over ALL conformance types!
_ENCODE_HARNESS_TYPES = frozenset(
    {
        "EmptyValueTableThenHandle",
        "EventWithDefaultRights",
        "EventWithReducedRights",
        "FlexibleValueUnionSandwich",
        "FlexibleValueUnionThenResourceHandle",
        "GoldenHandleBasicRightsStruct",
        "GoldenTableStruct",
        "MultipleHandleSubtypes",
        "SingleHandle",
        "SingleOptionalHandle",
        "StructOfEmptyFlexibleUnion",
        "StructOfEndpoints",
        "StructOfInlineOnlyFlexibleUnion",
        "StructOfSimpleTable",
        "StructOfTableWith64Ordinals",
        "TestFlexibleUnionInStruct",
        "TestOptionalFlexibleUnionInStruct",
        "TestStrictUnionInStruct",
        "TestUnionInTable",
        "ValueTableThenResourceTable",
    }
)

_RUST_KEYWORDS = frozenset(
    {
        "as",
        "async",
        "await",
        "break",
        "const",
        "continue",
        "dyn",
        "else",
        "enum",
        "extern",
        "false",
        "fn",
        "for",
        "if",
        "impl",
        "in",
        "let",
        "loop",
        "match",
        "mod",
        "move",
        "mut",
        "pub",
        "ref",
        "return",
        "static",
        "struct",
        "trait",
        "true",
        "type",
        "unsafe",
        "use",
        "where",
        "while",
        "abstract",
        "become",
        "box",
        "do",
        "final",
        "macro",
        "override",
        "priv",
        "typeof",
        "unsized",
        "virtual",
        "yield",
        "try",
        "gen",
    }
)

_NON_RAW_RUST_KEYWORDS = frozenset({"self", "Self", "super", "crate", "_"})

_UNSIGNED_RUST_TY = {
    "int8": "u8",
    "uint8": "u8",
    "int16": "u16",
    "uint16": "u16",
    "int32": "u32",
    "uint32": "u32",
    "int64": "u64",
    "uint64": "u64",
}

_PRIM_VIEW_FN = {
    "int8": "u8_at",
    "uint8": "u8_at",
    "int16": "u16_at",
    "uint16": "u16_at",
    "int32": "u32_at",
    "uint32": "u32_at",
    "int64": "u64_at",
    "uint64": "u64_at",
}


# =============================================================================
# Exact Mirror of `FidlgenCurry.Codegen.Rust.Names`
# =============================================================================


def _short_name(qualified: str) -> str:
    return qualified.rsplit("/", 1)[-1]


def _split_words(s: str) -> list[str]:
    words: list[str] = []
    cur: list[str] = []
    prev = "sep"
    n = len(s)
    for i, c in enumerate(s):
        if c.isupper():
            next_is_lower = (i + 1 < n) and s[i + 1].islower()
            need_split = (prev == "lower_or_digit") or (
                prev == "upper" and next_is_lower
            )
            if need_split:
                if cur:
                    words.append("".join(cur))
                cur = [c.lower()]
            else:
                cur.append(c.lower())
            prev = "upper"
        elif c.isalnum():
            cur.append(c)
            prev = "lower_or_digit"
        else:
            if cur:
                words.append("".join(cur))
                cur = []
            prev = "sep"
    if cur:
        words.append("".join(cur))
    return words


def _to_snake_case(s: str) -> str:
    return "_".join(_split_words(s))


def _to_pascal_case(s: str) -> str:
    return "".join(w[0].upper() + w[1:] for w in _split_words(s) if w)


def _escape_ident(
    s: str,
    reserved: Sequence[str] = (),
    fallback: str = "ident",
    digit_prefix: str = "f_",
) -> str:
    base = _to_snake_case(s) or fallback
    if base[0].isdigit():
        base = digit_prefix + base
    if base in _NON_RAW_RUST_KEYWORDS or base in reserved:
        return base + "_"
    if base in _RUST_KEYWORDS:
        return "r#" + base
    return base


def _field_ident(name: str) -> str:
    return _escape_ident(name, (), "field")


def _server_field_ident(name: str) -> str:
    return _escape_ident(name, ("txid", "responder"), "field")


def _type_ident(name: str, fallback: str = "T") -> str:
    p = _to_pascal_case(_short_name(name)) or fallback
    if p[0].isdigit():
        p = "T" + p
    if p in _NON_RAW_RUST_KEYWORDS:
        return p + "_"
    if p in _RUST_KEYWORDS:
        return "r#" + p
    return p


def _variant_ident(name: str) -> str:
    p = _to_pascal_case(name) or "Variant"
    if p[0].isdigit():
        p = "V" + p
    if p in _NON_RAW_RUST_KEYWORDS:
        return p + "_"
    if p in _RUST_KEYWORDS:
        return "r#" + p
    return p


# =============================================================================
# Lightweight Parser of Generated `upstream_bindings/fidl.rs` Type Signatures
# =============================================================================


def _split_top_level_commas(text: str) -> list[str]:
    parts: list[str] = []
    cur: list[str] = []
    d_angle = 0
    d_paren = 0
    d_brace = 0
    d_bracket = 0
    for ch in text:
        if ch == "<":
            d_angle += 1
        elif ch == ">" and d_angle > 0:
            d_angle -= 1
        elif ch == "(":
            d_paren += 1
        elif ch == ")" and d_paren > 0:
            d_paren -= 1
        elif ch == "{":
            d_brace += 1
        elif ch == "}" and d_brace > 0:
            d_brace -= 1
        elif ch == "[":
            d_bracket += 1
        elif ch == "]" and d_bracket > 0:
            d_bracket -= 1
        if (
            ch == ","
            and d_angle == 0
            and d_paren == 0
            and d_brace == 0
            and d_bracket == 0
        ):
            tok = "".join(cur).strip()
            if tok:
                parts.append(tok)
            cur = []
        else:
            cur.append(ch)
    tail = "".join(cur).strip()
    if tail:
        parts.append(tail)
    return parts


def _parse_named_field_map(body: str) -> dict[str, str]:
    fmap: dict[str, str] = {}
    for entry in _split_top_level_commas(body):
        if ":" not in entry:
            continue
        lhs, rhs = entry.split(":", 1)
        lhs_s = lhs.strip()
        if lhs_s.startswith("pub(crate) "):
            lhs_s = lhs_s[len("pub(crate) ") :].strip()
        elif lhs_s.startswith("pub "):
            lhs_s = lhs_s[len("pub ") :].strip()
        fmap[lhs_s] = " ".join(rhs.split())
    return fmap


def _unwrap_rust_option(rust_ty: str) -> str | None:
    s = rust_ty.strip()
    for pfx in ("Option<", "core::option::Option<"):
        if s.startswith(pfx) and s.endswith(">"):
            return s[len(pfx) : -1].strip()
    return None


def _find_matching(src: str, start: int, open_ch: str, close_ch: str) -> int:
    d = 1
    i = start + 1
    n = len(src)
    while i < n and d > 0:
        if src[i] == open_ch:
            d += 1
        elif src[i] == close_ch:
            d -= 1
        i += 1
    return i - 1


def _is_encoded_view_rust_ty(rust_ty: str | None) -> bool:
    if not rust_ty:
        return False
    s = rust_ty.strip()
    return s.startswith("EncodedView<") or "::EncodedView<" in s


def _is_encoded_response_ty(ok_rust_ty: str) -> bool:
    s = ok_rust_ty.strip()
    return s.startswith("EncodedResponse") or "::EncodedResponse" in s


def _is_unit_status_result_ty(rust_ty: str) -> bool:
    compact = rust_ty.replace(" ", "")
    return compact in ("Result<(),Status>", "Result<(),vx_zx::Status>")


def _scan_async_event_decoders(
    bindings_rs: str,
) -> dict[str, tuple[bool, str]]:
    """Return `fn_name -> (takes_handles, ok_rust_ty)` for `pub fn decode_on_*_event`."""
    cleaned = "\n".join(
        ln
        for ln in bindings_rs.splitlines()
        if not ln.lstrip().startswith("//") and not ln.lstrip().startswith("#")
    )
    fn_re = re.compile(
        r"pub\s+fn\s+(decode_on_[a-z0-9_]+_event)\s*(?:<[^>]*>)?\s*\(([^)]*)\)\s*->\s*Result<",
        re.DOTALL,
    )
    decoders: dict[str, tuple[bool, str]] = {}
    for m in fn_re.finditer(cleaned):
        fn_name = m.group(1)
        params_str = " ".join(m.group(2).split())
        takes_handles = "handles:" in params_str or "handles :" in params_str
        angle_open = m.end() - 1
        angle_close = _find_matching(cleaned, angle_open, "<", ">")
        result_inner = cleaned[angle_open + 1 : angle_close]
        result_args = _split_top_level_commas(result_inner)
        assert (
            len(result_args) == 2
        ), f"unexpected Result args on {fn_name}: {result_inner!r}"
        ok_rust_ty = " ".join(result_args[0].split())
        decoders[fn_name] = (takes_handles, ok_rust_ty)
    return decoders


# =============================================================================
# IR-Driven Expectation Contract (Zero Dependence on Scanning `fidl.rs`)
# =============================================================================


def _al8(n: int) -> int:
    return (n + 7) & ~7


def _ir_type_refs(t: Mapping[str, Any]) -> list[str]:
    k = t["kind_v2"]
    if k == "identifier":
        return [t["identifier"]]
    if k in ("vector", "array"):
        return _ir_type_refs(t["element_type"])
    return []


def _ir_envelope_decode_refs(t: Mapping[str, Any]) -> list[str]:
    k = t["kind_v2"]
    if k == "identifier":
        return [t["identifier"]]
    if k == "array":
        return _ir_type_refs(t["element_type"])
    if k == "vector" and bool(t.get("nullable", False)):
        return _ir_type_refs(t["element_type"])
    return []


class _IrContract:
    """Expected Rust bindings, server, async-event, and persist surface derived strictly from IR.

    Mirrors `IrAnalysis`, `Types/Classify`, `Server/Plan`, `AsyncClient/Plan`, and `Persist`
    without reading generated `fidl.rs`, so any generator regression that drops typed output,
    downgrades a field to `EncodedView`, or omits an `unpersist_*` function fails loudly.
    """

    def __init__(self, ir: Mapping[str, Any]):
        self.ir = ir
        self.structs_ir: dict[str, Mapping[str, Any]] = {
            d["name"]: d for d in ir.get("struct_declarations", [])
        }
        self.tables_ir: dict[str, Mapping[str, Any]] = {
            d["name"]: d for d in ir.get("table_declarations", [])
        }
        self.unions_ir: dict[str, Mapping[str, Any]] = {
            d["name"]: d for d in ir.get("union_declarations", [])
        }
        self.enums_ir: dict[str, Mapping[str, Any]] = {
            d["name"]: d for d in ir.get("enum_declarations", [])
        }
        self.bits_ir: dict[str, Mapping[str, Any]] = {
            d["name"]: d for d in ir.get("bits_declarations", [])
        }
        self.protocols_ir: dict[str, Mapping[str, Any]] = {
            d["name"]: d for d in ir.get("protocol_declarations", [])
        }
        self.payload_wrappers: set[str] = self._compute_payload_wrappers()
        self.cyclic_decls: set[str] = self._compute_cyclic_decls()

    def fq(self, short_or_fq: str) -> str:
        return (
            short_or_fq
            if "/" in short_or_fq
            else f"test.conformance/{short_or_fq}"
        )

    def decl_kind(self, fq_name: str) -> str:
        if fq_name in self.structs_ir:
            return "struct"
        if fq_name in self.tables_ir:
            return "table"
        if fq_name in self.unions_ir:
            return "union"
        if fq_name in self.enums_ir:
            return "enum"
        if fq_name in self.bits_ir:
            return "bits"
        if fq_name in self.protocols_ir:
            return "protocol"
        raise KeyError(f"unknown IR declaration {fq_name!r}")

    def _struct_has_table_member(self, s: Mapping[str, Any]) -> bool:
        for m in s.get("members", []):
            mt = m["type"]
            if (
                mt["kind_v2"] == "identifier"
                and mt["identifier"] in self.tables_ir
            ):
                return True
        return False

    def _compute_payload_wrappers(self) -> set[str]:
        from_methods: set[str] = set()
        for p in self.protocols_ir.values():
            for m in p.get("methods", []):
                for k in ("maybe_request_payload", "maybe_response_payload"):
                    pl = m.get(k)
                    if pl and pl.get("kind_v2") == "identifier":
                        from_methods.add(pl["identifier"])
        from_results: set[str] = set()
        for u in self.unions_ir.values():
            if not u.get("is_result", False):
                continue
            for m in u.get("members", []):
                if not m.get("reserved", False) and int(m["ordinal"]) == 1:
                    mt = m["type"]
                    if mt.get("kind_v2") == "identifier":
                        from_results.add(mt["identifier"])
        nested_refs: set[str] = set()
        for name, s in self.structs_ir.items():
            for m in s.get("members", []):
                for r in _ir_type_refs(m["type"]):
                    if r != name:
                        nested_refs.add(r)
        for name, tb in self.tables_ir.items():
            for m in tb.get("members", []):
                if m.get("reserved", False):
                    continue
                for r in _ir_type_refs(m["type"]):
                    if r != name:
                        nested_refs.add(r)
        for name, u in self.unions_ir.items():
            is_res = bool(u.get("is_result", False))
            for m in u.get("members", []):
                if m.get("reserved", False):
                    continue
                if is_res and int(m["ordinal"]) == 1:
                    mt = m["type"]
                    if mt.get("kind_v2") != "identifier":
                        for r in _ir_type_refs(mt):
                            if r != name:
                                nested_refs.add(r)
                else:
                    for r in _ir_type_refs(m["type"]):
                        if r != name:
                            nested_refs.add(r)
        wrappers: set[str] = set()
        for n in from_methods | from_results:
            if n in self.structs_ir:
                s = self.structs_ir[n]
                if (
                    bool(s.get("is_anonymous", False))
                    or n not in nested_refs
                    or (n in from_results and self._struct_has_table_member(s))
                ):
                    wrappers.add(n)
            elif n in self.unions_ir:
                if bool(self.unions_ir[n].get("is_result", False)):
                    wrappers.add(n)
            elif (
                n not in self.tables_ir
                and n not in self.enums_ir
                and n not in self.bits_ir
                and n not in self.protocols_ir
            ):
                if n not in nested_refs:
                    wrappers.add(n)
        return wrappers

    def _is_size_cyclic(self, target: str) -> bool:
        def step_once(names: Sequence[str]) -> list[str]:
            out: list[str] = []
            for n in names:
                if n in self.structs_ir:
                    for m in self.structs_ir[n].get("members", []):
                        out.extend(_ir_type_refs(m["type"]))
                elif n in self.tables_ir:
                    for m in self.tables_ir[n].get("members", []):
                        if not m.get("reserved", False):
                            out.extend(_ir_envelope_decode_refs(m["type"]))
                elif n in self.unions_ir:
                    for m in self.unions_ir[n].get("members", []):
                        if not m.get("reserved", False):
                            out.extend(_ir_envelope_decode_refs(m["type"]))
            return out

        init = step_once([target])
        if target in init:
            return True
        visited: set[str] = set(init)
        frontier = list(visited)
        while frontier:
            nexts = [n for n in step_once(frontier) if n not in visited]
            if target in nexts:
                return True
            visited.update(nexts)
            frontier = list(dict.fromkeys(nexts))
        return False

    def _compute_cyclic_decls(self) -> set[str]:
        all_names = (
            list(self.structs_ir.keys())
            + list(self.tables_ir.keys())
            + list(self.unions_ir.keys())
        )
        return {n for n in all_names if self._is_size_cyclic(n)}

    def is_emittable_struct(self, fq_name: str) -> bool:
        s = self.structs_ir.get(fq_name)
        if s is None:
            return False
        return (
            not bool(s.get("is_anonymous", False))
            and not bool(s.get("is_empty_success_struct", False))
            and fq_name not in self.payload_wrappers
            and fq_name not in self.cyclic_decls
        )

    def is_emittable_table(self, fq_name: str) -> bool:
        return fq_name in self.tables_ir and fq_name not in self.cyclic_decls

    def is_emittable_union(self, fq_name: str) -> bool:
        u = self.unions_ir.get(fq_name)
        if u is None:
            return False
        members = [
            m for m in u.get("members", []) if not m.get("reserved", False)
        ]
        return (
            not bool(u.get("is_result", False))
            and (bool(members) or not bool(u.get("strict", False)))
            and fq_name not in self.cyclic_decls
        )

    def is_emittable_enum(self, fq_name: str) -> bool:
        en = self.enums_ir.get(fq_name)
        return en is not None and bool(en.get("members", []))

    def is_emittable_bits(self, fq_name: str) -> bool:
        return fq_name in self.bits_ir

    def is_handle_array_elem(self, ir_ty: Mapping[str, Any]) -> bool:
        if ir_ty["kind_v2"] != "array":
            return False
        cnt = int(ir_ty["element_count"])
        if not (1 <= cnt <= 16):
            return False
        inner = ir_ty["element_type"]
        ik = inner["kind_v2"]
        if ik in ("handle", "endpoint"):
            return True
        if ik == "identifier":
            return inner["identifier"] in self.protocols_ir
        return False

    def expects_encoded_view(self, ir_ty: Mapping[str, Any]) -> bool:
        """True iff `Types` / `Server` classifies `ir_ty` as opaque `EncodedView<'a>`."""
        k = ir_ty["kind_v2"]
        nullable = bool(ir_ty.get("nullable", False))
        if k == "primitive":
            return False
        if k == "internal":
            return bool(ir_ty["subtype"] != "framework_error")
        if k in ("string", "handle", "endpoint"):
            return False
        if k == "array":
            elem = ir_ty["element_type"]
            if elem["kind_v2"] == "primitive" and elem["subtype"] == "uint8":
                return False
            return bool(
                int(ir_ty["element_count"]) > 16
                or self.expects_encoded_view(elem)
            )
        if k == "vector":
            elem = ir_ty["element_type"]
            ek = elem["kind_v2"]
            en = bool(elem.get("nullable", False))
            if ek in ("primitive", "string", "handle", "endpoint"):
                return False
            if ek == "array":
                return not self.is_handle_array_elem(elem)
            if ek == "identifier":
                ident = elem["identifier"]
                if ident in self.protocols_ir:
                    return False
                if ident in self.enums_ir:
                    return bool(en or not self.is_emittable_enum(ident))
                if ident in self.bits_ir:
                    return bool(en)
                if ident in self.structs_ir:
                    return not self.is_emittable_struct(ident)
                if ident in self.tables_ir:
                    return bool(en or not self.is_emittable_table(ident))
                if ident in self.unions_ir:
                    return not self.is_emittable_union(ident)
                return True
            return True
        if k == "identifier":
            ident = ir_ty["identifier"]
            if ident in self.protocols_ir:
                return False
            if ident in self.enums_ir:
                return bool(nullable or not self.is_emittable_enum(ident))
            if ident in self.bits_ir:
                return bool(nullable)
            if ident in self.structs_ir:
                return not self.is_emittable_struct(ident)
            if ident in self.tables_ir:
                return bool(nullable or not self.is_emittable_table(ident))
            if ident in self.unions_ir:
                return not self.is_emittable_union(ident)
            return True
        return True

    def ir_type_has_ool(self, ir_ty: Mapping[str, Any], fuel: int = 32) -> bool:
        if fuel <= 0:
            return True
        if int(ir_ty["type_shape_v2"]["max_out_of_line"]) > 0:
            return True
        k = ir_ty["kind_v2"]
        if k in ("string", "vector"):
            return True
        if k in ("primitive", "handle", "endpoint", "internal"):
            return False
        if k == "array":
            return self.ir_type_has_ool(ir_ty["element_type"], fuel - 1)
        if k == "identifier":
            if bool(ir_ty.get("nullable", False)):
                return True
            ident = ir_ty["identifier"]
            if ident in self.tables_ir or ident in self.unions_ir:
                return True
            if ident in self.structs_ir:
                return any(
                    self.ir_type_has_ool(m["type"], fuel - 1)
                    for m in self.structs_ir[ident].get("members", [])
                )
        return False

    def _raw_has_ool(self, ir_ty: Mapping[str, Any]) -> bool:
        """Exact `hasOol` attached to `ServerType.raw` in `Server/Plan.lean`."""
        k = ir_ty["kind_v2"]
        sh = ir_ty["type_shape_v2"]
        if k == "vector":
            return True
        if k == "array":
            return int(sh["max_out_of_line"]) > 0
        if k == "identifier":
            ident = ir_ty["identifier"]
            if ident in self.enums_ir or ident in self.bits_ir:
                return False
            if ident in self.tables_ir or ident in self.unions_ir:
                return True
            return (
                bool(ir_ty.get("nullable", False))
                or int(sh["max_out_of_line"]) > 0
            )
        if k == "internal":
            return False
        return int(sh["max_out_of_line"]) > 0

    def server_field_is_opaque_ool(
        self, ir_ty: Mapping[str, Any], fuel: int = 32
    ) -> bool:
        if fuel <= 0:
            return True
        if self.expects_encoded_view(ir_ty):
            return self._raw_has_ool(ir_ty)
        k = ir_ty["kind_v2"]
        if k == "array":
            elem = ir_ty["element_type"]
            if elem["kind_v2"] == "primitive" and elem["subtype"] == "uint8":
                return False
            return self.server_field_is_opaque_ool(elem, fuel - 1)
        if k == "vector":
            elem = ir_ty["element_type"]
            if (
                elem["kind_v2"] == "identifier"
                and elem["identifier"] in self.structs_ir
                and self.is_emittable_struct(elem["identifier"])
            ):
                return any(
                    self.server_field_is_opaque_ool(m["type"], fuel - 1)
                    for m in self.structs_ir[elem["identifier"]].get(
                        "members", []
                    )
                )
            return False
        if k == "identifier":
            ident = ir_ty["identifier"]
            if ident in self.structs_ir and self.is_emittable_struct(ident):
                return any(
                    self.server_field_is_opaque_ool(m["type"], fuel - 1)
                    for m in self.structs_ir[ident].get("members", [])
                )
        return False

    def server_field_consumes_ool(
        self, ir_ty: Mapping[str, Any], fuel: int = 32
    ) -> bool:
        if self.expects_encoded_view(ir_ty):
            return False
        k = ir_ty["kind_v2"]
        if k in ("primitive", "handle", "endpoint", "internal"):
            return False
        if k == "array":
            elem = ir_ty["element_type"]
            if elem["kind_v2"] == "primitive" and elem["subtype"] == "uint8":
                return False
            return self.server_field_consumes_ool(elem, fuel - 1)
        if k in ("string", "vector"):
            return True
        if k == "identifier":
            ident = ir_ty["identifier"]
            if (
                ident in self.enums_ir
                or ident in self.bits_ir
                or ident in self.protocols_ir
            ):
                return False
            if bool(ir_ty.get("nullable", False)):
                return True
            if ident in self.tables_ir or ident in self.unions_ir:
                return True
            if ident in self.structs_ir:
                return self.ir_type_has_ool(ir_ty, fuel)
        return True

    def server_req_field_expectations(
        self, method: Mapping[str, Any]
    ) -> list[tuple[str, Mapping[str, Any], bool]]:
        """Return `[(server_field_name, field_ir_ty, expect_encoded_view)]` mirroring `sanitizeOpaqueOol`."""
        pl = method.get("maybe_request_payload")
        if pl is None:
            return []
        raw_fields: list[tuple[str, Mapping[str, Any]]] = []
        if (
            pl["kind_v2"] == "identifier"
            and not bool(pl.get("nullable", False))
            and pl["identifier"] in self.structs_ir
        ):
            s = self.structs_ir[pl["identifier"]]
            for m in s.get("members", []):
                raw_fields.append((_server_field_ident(m["name"]), m["type"]))
        else:
            raw_fields.append(("payload", pl))

        out: list[tuple[str, Mapping[str, Any], bool]] = []
        demote_ool = False
        len(raw_fields)
        for i, (fn, fty) in enumerate(raw_fields):
            base_opaque = self.expects_encoded_view(fty)
            consumes = self.server_field_consumes_ool(fty)
            is_op_ool = self.server_field_is_opaque_ool(fty)
            rest_consumes = any(
                self.server_field_consumes_ool(rty)
                for _, rty in raw_fields[i + 1 :]
            )
            if demote_ool:
                out.append((fn, fty, base_opaque or consumes))
            elif is_op_ool and (consumes or rest_consumes):
                out.append((fn, fty, base_opaque or consumes))
                demote_ool = True
            else:
                out.append((fn, fty, base_opaque))
        return out

    def is_persistable_slice_owned(
        self, ir_ty: Mapping[str, Any], fuel: int = 32
    ) -> bool:
        """Exact IR mirror of `Persist.isPersistableTypeWith false lib [] wrappers`."""
        if fuel <= 0:
            return False
        k = ir_ty["kind_v2"]
        nullable = bool(ir_ty.get("nullable", False))
        if k == "primitive":
            return True
        if k == "string":
            return True
        if k == "vector":
            ek = ir_ty["element_type"]["kind_v2"]
            return ek in ("primitive", "string")
        if k == "identifier":
            ident = ir_ty["identifier"]
            if ident in self.enums_ir:
                return not nullable and self.is_emittable_enum(ident)
            if ident in self.bits_ir:
                return not nullable
            if ident in self.structs_ir:
                s = self.structs_ir[ident]
                return (
                    not bool(s.get("resource", False))
                    and not bool(s.get("is_anonymous", False))
                    and not bool(s.get("is_empty_success_struct", False))
                    and ident not in self.payload_wrappers
                    and ident not in self.cyclic_decls
                    and int(s["type_shape_v2"]["max_handles"]) == 0
                    and all(
                        self.is_persistable_slice_owned(m["type"], fuel - 1)
                        for m in s.get("members", [])
                    )
                )
            if ident in self.tables_ir:
                tb = self.tables_ir[ident]
                return (
                    not nullable
                    and not bool(tb.get("resource", False))
                    and ident not in self.cyclic_decls
                    and int(tb["type_shape_v2"]["max_handles"]) == 0
                    and all(
                        self.is_persistable_slice_owned(m["type"], fuel - 1)
                        for m in tb.get("members", [])
                        if not m.get("reserved", False)
                    )
                )
            if ident in self.unions_ir:
                u = self.unions_ir[ident]
                members = [
                    m
                    for m in u.get("members", [])
                    if not m.get("reserved", False)
                ]
                return (
                    not bool(u.get("resource", False))
                    and not bool(u.get("is_result", False))
                    and (bool(members) or not bool(u.get("strict", False)))
                    and ident not in self.cyclic_decls
                    and int(u["type_shape_v2"]["max_handles"]) == 0
                    and all(
                        self.is_persistable_slice_owned(m["type"], fuel - 1)
                        for m in members
                    )
                )
        return False

    def expected_persist_decls(self) -> set[str]:
        """All local struct/table/union FQ names expected to emit `unpersist_*` in `sliceOwned` mode."""
        out: set[str] = set()
        seen_rs: set[str] = set()
        for decls in (
            self.ir.get("struct_declarations", []),
            self.ir.get("table_declarations", []),
            self.ir.get("union_declarations", []),
        ):
            for d in decls:
                name = d["name"]
                rs = _type_ident(name)
                if rs in seen_rs:
                    continue
                pseudo_ty = {
                    "kind_v2": "identifier",
                    "identifier": name,
                    "nullable": False,
                    "type_shape_v2": d["type_shape_v2"],
                }
                if self.is_persistable_slice_owned(pseudo_ty):
                    seen_rs.add(rs)
                    out.add(name)
        return out

    def _is_async_decodable(self, ir_ty: Mapping[str, Any]) -> bool:
        """Exact mirror of `AsyncClient.Plan.AsyncTy.decodable`."""
        k = ir_ty["kind_v2"]
        nullable = bool(ir_ty.get("nullable", False))
        if k in ("primitive", "string", "handle", "endpoint"):
            return True
        if k == "internal":
            return bool(ir_ty["subtype"] == "framework_error")
        if k == "vector":
            elem = ir_ty["element_type"]
            ek = elem["kind_v2"]
            if ek == "primitive":
                return elem["subtype"] in ("uint8", "bool")
            return bool(ek == "string")
        if k == "identifier":
            ident = ir_ty["identifier"]
            if ident in self.protocols_ir:
                return True
            if ident in self.enums_ir:
                return not nullable and self.is_emittable_enum(ident)
            if ident in self.bits_ir:
                return not nullable
        return False

    def expected_typed_event_decoders(self) -> set[str]:
        """Exact set of `decode_on_*_event` fns expected to return typed values (not `EncodedResponse`)."""
        proto = self.protocols_ir.get("test.conformance/Conformance")
        if proto is None:
            return set()
        typed: set[str] = set()
        for m in proto.get("methods", []):
            if m.get("has_request") or not m.get("has_response"):
                continue
            pl = m.get("maybe_response_payload")
            if (
                pl is None
                or pl["kind_v2"] != "identifier"
                or pl.get("nullable")
            ):
                continue
            ident = pl["identifier"]
            fn_name = f"decode_{_to_snake_case(m['name'])}_event"
            if ident in self.structs_ir:
                ms = self.structs_ir[ident].get("members", [])
                if not ms or all(
                    self._is_async_decodable(mem["type"]) for mem in ms
                ):
                    typed.add(fn_name)
            elif ident in self.tables_ir:
                ms = [
                    mem
                    for mem in self.tables_ir[ident].get("members", [])
                    if not mem.get("reserved", False)
                ]
                if ms and self.is_emittable_table(ident):
                    typed.add(fn_name)
            elif ident in self.unions_ir:
                if self.is_emittable_union(ident):
                    typed.add(fn_name)
        return typed

    def verify_bindings_against_ir(
        self,
        b_idx: "_BindingsIndex",
        event_decoders: Mapping[str, tuple[bool, str]],
    ) -> None:
        """Fail-closed check that `upstream_bindings/fidl.rs` emitted every IR-expected typed decl/field/event."""
        errors: list[str] = []

        # 1. Struct declarations and every field's typed-vs-EncodedView classification.
        for fq_name, s in self.structs_ir.items():
            rs = _type_ident(fq_name)
            if self.is_emittable_struct(fq_name):
                if rs not in b_idx.struct_kinds:
                    errors.append(
                        f"missing expected pub struct {rs} ({fq_name})"
                    )
                    continue
                fmap = b_idx.struct_fields.get(rs, {})
                for m in s.get("members", []):
                    fn = _field_ident(m["name"])
                    got_ty = fmap.get(fn)
                    if got_ty is None:
                        errors.append(f"missing field {rs}.{fn}")
                        continue
                    want_ev = self.expects_encoded_view(m["type"])
                    got_ev = _is_encoded_view_rust_ty(got_ty)
                    if got_ev != want_ev:
                        errors.append(
                            f"struct field {rs}.{fn}: got EncodedView={got_ev} ({got_ty}), IR expects {want_ev}"
                        )

        # 2. Table declarations and every field's typed-vs-EncodedView classification.
        for fq_name, tb in self.tables_ir.items():
            rs = _type_ident(fq_name)
            if self.is_emittable_table(fq_name):
                if rs not in b_idx.struct_kinds:
                    errors.append(
                        f"missing expected pub struct {rs} (table {fq_name})"
                    )
                    continue
                fmap = b_idx.struct_fields.get(rs, {})
                for m in tb.get("members", []):
                    if m.get("reserved", False):
                        continue
                    fn = _field_ident(m["name"])
                    got_opt_ty = fmap.get(fn)
                    if got_opt_ty is None:
                        errors.append(f"missing table field {rs}.{fn}")
                        continue
                    inner_ty = _unwrap_rust_option(got_opt_ty)
                    want_ev = self.expects_encoded_view(m["type"])
                    got_ev = _is_encoded_view_rust_ty(inner_ty)
                    if got_ev != want_ev:
                        errors.append(
                            f"table field {rs}.{fn}: got EncodedView={got_ev} ({got_opt_ty}), IR expects {want_ev}"
                        )

        # 3. Union declarations and every variant's typed-vs-EncodedView classification.
        for fq_name, u in self.unions_ir.items():
            rs = _type_ident(fq_name)
            if self.is_emittable_union(fq_name):
                if (
                    rs not in b_idx.enum_tuple_variants
                    and rs not in b_idx.enum_named_variants
                ):
                    errors.append(
                        f"missing expected pub enum {rs} (union {fq_name})"
                    )
                    continue
                tv = b_idx.enum_tuple_variants.get(rs, {})
                for m in u.get("members", []):
                    if m.get("reserved", False):
                        continue
                    vn = _variant_ident(m["name"])
                    got_ty = tv.get(vn)
                    if got_ty is None:
                        errors.append(f"missing union variant {rs}::{vn}")
                        continue
                    want_ev = self.expects_encoded_view(m["type"])
                    got_ev = _is_encoded_view_rust_ty(got_ty)
                    if got_ev != want_ev:
                        errors.append(
                            f"union variant {rs}::{vn}: got EncodedView={got_ev} ({got_ty}), IR expects {want_ev}"
                        )

        # 4. Enums and bits declarations.
        for fq_name in self.enums_ir:
            if self.is_emittable_enum(fq_name):
                rs = _type_ident(fq_name)
                if (
                    rs not in b_idx.struct_kinds
                    and rs not in b_idx.enum_unit_variants
                ):
                    errors.append(f"missing expected enum {rs} ({fq_name})")
        for fq_name in self.bits_ir:
            rs = _type_ident(fq_name)
            if rs not in b_idx.struct_kinds:
                errors.append(f"missing expected bits {rs} ({fq_name})")

        # 5. Every `ConformanceRequest` variant & field matches IR `sanitizeOpaqueOol`.
        req_variants = b_idx.enum_named_variants.get("ConformanceRequest", {})
        proto = self.protocols_ir["test.conformance/Conformance"]
        for m in proto.get("methods", []):
            if not m.get("has_request"):
                continue
            vname = _variant_ident(m["name"])
            if vname not in req_variants:
                errors.append(f"missing ConformanceRequest::{vname}")
                continue
            got_fields = req_variants[vname]
            for fn, _fty, want_ev in self.server_req_field_expectations(m):
                got_ty = got_fields.get(fn)
                if got_ty is None:
                    errors.append(f"missing ConformanceRequest::{vname}.{fn}")
                    continue
                got_ev = _is_encoded_view_rust_ty(got_ty)
                if got_ev != want_ev:
                    errors.append(
                        f"ConformanceRequest::{vname}.{fn}: got EncodedView={got_ev} ({got_ty}), IR expects {want_ev}"
                    )

        # 6. Every `ConformanceAsyncProxy::decode_on_*_event` typed-vs-EncodedResponse parity.
        want_typed_events = self.expected_typed_event_decoders()
        got_typed_events = {
            fn
            for fn, (_takes_h, ok_ty) in event_decoders.items()
            if not _is_encoded_response_ty(ok_ty)
        }
        missing_typed = sorted(want_typed_events - got_typed_events)
        extra_typed = sorted(got_typed_events - want_typed_events)
        if missing_typed:
            errors.append(
                f"async event decoders downgraded to EncodedResponse (expected typed by IR): {missing_typed[:15]}"
            )
        if extra_typed:
            errors.append(
                f"unexpected typed async event decoders not in IR contract: {extra_typed[:15]}"
            )

        if errors:
            raise AssertionError(
                f"bindings_rs violated IR-derived contract ({len(errors)} mismatch(es)):\n"
                + "\n".join("  - " + e for e in errors[:30])
            )


class _BindingsIndex:
    """Ground-truth index of emitted `pub struct` / `pub enum` items in generated `fidl.rs`."""

    def __init__(self, bindings_rs: str, ir: Mapping[str, Any]):
        self.structs_ir: dict[str, Mapping[str, Any]] = {
            d["name"]: d for d in ir.get("struct_declarations", [])
        }
        self.tables_ir: dict[str, Mapping[str, Any]] = {
            d["name"]: d for d in ir.get("table_declarations", [])
        }
        self.unions_ir: dict[str, Mapping[str, Any]] = {
            d["name"]: d for d in ir.get("union_declarations", [])
        }
        self.enums_ir: dict[str, Mapping[str, Any]] = {
            d["name"]: d for d in ir.get("enum_declarations", [])
        }
        self.bits_ir: dict[str, Mapping[str, Any]] = {
            d["name"]: d for d in ir.get("bits_declarations", [])
        }
        self.protocols_ir: set[str] = {
            d["name"] for d in ir.get("protocol_declarations", [])
        }

        self.struct_kinds: dict[str, str] = {}
        self.struct_fields: dict[str, dict[str, str]] = {}
        self.enum_tuple_variants: dict[str, dict[str, str]] = {}
        self.enum_named_variants: dict[str, dict[str, dict[str, str]]] = {}
        self.enum_unit_variants: dict[str, set[str]] = {}

        cleaned_lines = [
            ln
            for ln in bindings_rs.splitlines()
            if not ln.lstrip().startswith("//")
            and not ln.lstrip().startswith("#")
        ]
        cleaned = "\n".join(cleaned_lines)
        self._scan_pub_types(cleaned)

    def _scan_pub_types(self, src: str) -> None:
        decl_re = re.compile(
            r"^pub\s+(struct|enum)\s+((?:r#)?[A-Za-z_][A-Za-z0-9_]*)",
            re.MULTILINE,
        )
        n = len(src)
        for m in decl_re.finditer(src):
            kind = m.group(1)
            name = m.group(2)
            pos = m.end()
            # Skip optional `<...>` generics on declaration header.
            while pos < n and src[pos].isspace():
                pos += 1
            if pos < n and src[pos] == "<":
                d = 1
                pos += 1
                while pos < n and d > 0:
                    if src[pos] == "<":
                        d += 1
                    elif src[pos] == ">":
                        d -= 1
                    pos += 1
            while pos < n and src[pos].isspace():
                pos += 1
            if kind == "struct":
                if pos < n and src[pos] == ";":
                    self.struct_kinds[name] = "unit"
                    self.struct_fields[name] = {}
                elif pos < n and src[pos] == "(":
                    self.struct_kinds[name] = "tuple"
                    self.struct_fields[name] = {}
                elif pos < n and src[pos] == "{":
                    end = _find_matching(src, pos, "{", "}")
                    body = src[pos + 1 : end]
                    self.struct_kinds[name] = "named"
                    self.struct_fields[name] = _parse_named_field_map(body)
            else:
                if pos < n and src[pos] == "{":
                    end = _find_matching(src, pos, "{", "}")
                    body = src[pos + 1 : end]
                    tv: dict[str, str] = {}
                    nv: dict[str, dict[str, str]] = {}
                    uv: set[str] = set()
                    for ventry in _split_top_level_commas(body):
                        if "{" in ventry:
                            vhead, vrest = ventry.split("{", 1)
                            vname = vhead.strip()
                            vbody = vrest.rsplit("}", 1)[0]
                            nv[vname] = _parse_named_field_map(vbody)
                        elif "(" in ventry and ventry.endswith(")"):
                            vhead, vrest = ventry.split("(", 1)
                            tv[vhead.strip()] = " ".join(vrest[:-1].split())
                        else:
                            vname = ventry.split("=", 1)[0].strip()
                            if vname:
                                uv.add(vname)
                    self.enum_tuple_variants[name] = tv
                    self.enum_named_variants[name] = nv
                    self.enum_unit_variants[name] = uv

    def fq(self, short_or_fq: str) -> str:
        return (
            short_or_fq
            if "/" in short_or_fq
            else f"test.conformance/{short_or_fq}"
        )

    def decl_kind(self, fq_name: str) -> str:
        if fq_name in self.structs_ir:
            return "struct"
        if fq_name in self.tables_ir:
            return "table"
        if fq_name in self.unions_ir:
            return "union"
        if fq_name in self.enums_ir:
            return "enum"
        if fq_name in self.bits_ir:
            return "bits"
        if fq_name in self.protocols_ir:
            return "protocol"
        raise KeyError(f"unknown IR declaration {fq_name!r}")


# =============================================================================
# Decoded Rust Value Verification Code Generator
# =============================================================================


class _VerifyEmitter:
    def __init__(
        self,
        idx: _BindingsIndex,
        contract: _IrContract,
        crate_alias: str = "b_fidl",
        prefer_view_types: bool = False,
    ):
        self.idx = idx
        self.contract = contract
        self.crate_alias = crate_alias
        self.prefer_view_types = prefer_view_types
        self._counter = 0
        self.lines: list[str] = []

    def fresh(self, prefix: str = "v") -> str:
        self._counter += 1
        return f"{prefix}_{self._counter}"

    def emit(self, line: str):
        self.lines.append(line)

    def _resolve_struct_rs_name(self, rs_name: str) -> str:
        if self.prefer_view_types:
            view_name = f"{rs_name}View"
            if view_name in self.idx.struct_kinds:
                return view_name
        return rs_name

    def _resolve_union_rs_name(self, rs_name: str) -> str:
        if self.prefer_view_types:
            view_name = f"{rs_name}View"
            if (
                view_name in self.idx.enum_tuple_variants
                or view_name in self.idx.enum_named_variants
            ):
                return view_name
        return rs_name

    def emit_status_result_i32_check(
        self, var: str, val_json: Mapping[str, Any]
    ):
        raw_v = self.fresh("raw_st")
        self.emit(
            f"let {raw_v}: i32 = match {var} {{ Ok(()) => 0i32, Err(s) => s.into_raw() }};"
        )
        self.emit(
            f"if ({raw_v} as u32) != {int(val_json['v'])}u32 {{ return 0; }}"
        )

    @staticmethod
    def _add_off(base: str, delta: int) -> str:
        if delta == 0:
            return base
        return f"{base} + {delta}usize"

    def emit_wire_value_check(
        self,
        msg_var: str,
        off_expr: str,
        ool_var: str,
        ir_ty: Mapping[str, Any],
        val_json: Mapping[str, Any],
    ) -> None:
        """Deeply verify `val_json` directly against FIDL v2 wire bytes at `(msg_var, off_expr, ool_var)`.

        Used for the narrow IR-determined `EncodedView` shapes (cyclic types, nested vectors,
        `>16` non-u8 arrays, empty enums) so EVERY field, element, box, table envelope, and
        union variant is value-checked rather than header-only.
        """
        k = ir_ty["kind_v2"]
        nullable = bool(ir_ty.get("nullable", False))

        if k == "primitive":
            sub = ir_ty["subtype"]
            if sub == "bool":
                b_lit = "true" if val_json["v"] else "false"
                self.emit(
                    f"if vx_fidl_codec::view::bool_at({msg_var}, {off_expr}) != Some({b_lit}) {{ return 0; }}"
                )
            elif sub == "float32":
                self.emit(
                    f"if vx_fidl_codec::view::u32_at({msg_var}, {off_expr}) != Some({int(val_json['v'])}u32) {{ return 0; }}"
                )
            elif sub == "float64":
                self.emit(
                    f"if vx_fidl_codec::view::u64_at({msg_var}, {off_expr}) != Some({int(val_json['v'])}u64) {{ return 0; }}"
                )
            else:
                uty = _UNSIGNED_RUST_TY[sub]
                vfn = _PRIM_VIEW_FN[sub]
                self.emit(
                    f"if vx_fidl_codec::view::{vfn}({msg_var}, {off_expr}) != Some({int(val_json['v'])}{uty}) {{ return 0; }}"
                )
            return

        if k == "internal":
            if ir_ty["subtype"] == "framework_error":
                self.emit(
                    f"if vx_fidl_codec::view::u32_at({msg_var}, {off_expr}) != Some({int(val_json['v'])}u32) {{ return 0; }}"
                )
            return

        if k == "string":
            if nullable and (val_json["v"] is None or val_json["k"] == "null"):
                self.emit(
                    f"if vx_fidl_codec::view::u64_at({msg_var}, {off_expr}) != Some(0u64)"
                    f" || vx_fidl_codec::view::u64_at({msg_var}, {self._add_off(off_expr, 8)}) != Some(0u64) {{ return 0; }}"
                )
                return
            sv = self.fresh("ws")
            raw_b = bytes.fromhex(val_json["v"])
            self.emit(
                f"let Some({sv}) = vx_fidl_codec::view::take_str_present({msg_var}, {off_expr}, &mut {ool_var}, usize::MAX) else {{ return 0; }};"
            )
            if len(raw_b) > 32 and len(set(raw_b)) == 1:
                self.emit(
                    f"if {sv}.len() != {len(raw_b)}usize || !{sv}.as_bytes().iter().all(|&b| b == 0x{raw_b[0]:02x}u8) {{ return 0; }}"
                )
            else:
                exp_v = self.fresh("exp_ws")
                self.emit(f"let {exp_v}: &[u8] = {_rust_bytes_array(raw_b)};")
                self.emit(f"if {sv}.as_bytes() != {exp_v} {{ return 0; }}")
            return

        if k in ("handle", "endpoint"):
            want_tag = "0u32" if val_json["v"] is None else "u32::MAX"
            self.emit(
                f"if vx_fidl_codec::view::u32_at({msg_var}, {off_expr}) != Some({want_tag}) {{ return 0; }}"
            )
            return

        if k == "array":
            elem_ty = ir_ty["element_type"]
            cnt = int(ir_ty["element_count"])
            elems = val_json["v"]
            assert (
                len(elems) == cnt
            ), f"wire array count mismatch: {len(elems)} != {cnt}"
            if (
                elem_ty["kind_v2"] == "primitive"
                and elem_ty["subtype"] == "uint8"
            ):
                raw_b = bytes(int(e["v"]) for e in elems)
                bv = self.fresh("warr")
                self.emit(
                    f"let Some({bv}) = vx_fidl_codec::view::bytes_at({msg_var}, {off_expr}, {cnt}usize) else {{ return 0; }};"
                )
                if len(raw_b) > 32 and len(set(raw_b)) == 1:
                    self.emit(
                        f"if !{bv}.iter().all(|&b| b == 0x{raw_b[0]:02x}u8) {{ return 0; }}"
                    )
                else:
                    exp_v = self.fresh("exp_warr")
                    self.emit(
                        f"let {exp_v}: &[u8] = {_rust_bytes_array(raw_b)};"
                    )
                    self.emit(f"if {bv} != {exp_v} {{ return 0; }}")
                return
            elem_sz = int(elem_ty["type_shape_v2"]["inline_size"])
            for i, ej in enumerate(elems):
                eoff = self._add_off(off_expr, i * elem_sz)
                self.emit_wire_value_check(msg_var, eoff, ool_var, elem_ty, ej)
            return

        if k == "vector":
            if nullable and (val_json["v"] is None or val_json["k"] == "null"):
                self.emit(
                    f"if vx_fidl_codec::view::u64_at({msg_var}, {off_expr}) != Some(0u64)"
                    f" || vx_fidl_codec::view::u64_at({msg_var}, {self._add_off(off_expr, 8)}) != Some(0u64) {{ return 0; }}"
                )
                return
            elems = val_json["v"]
            cnt = len(elems)
            elem_ty = ir_ty["element_type"]
            self.emit(
                f"if vx_fidl_codec::view::u64_at({msg_var}, {off_expr}) != Some({cnt}u64)"
                f" || vx_fidl_codec::view::u64_at({msg_var}, {self._add_off(off_expr, 8)}) != Some(u64::MAX) {{ return 0; }}"
            )
            if (
                elem_ty["kind_v2"] == "primitive"
                and elem_ty["subtype"] == "uint8"
            ):
                raw_b = bytes(int(e["v"]) for e in elems)
                bv = self.fresh("wvb")
                self.emit(
                    f"let Some({bv}) = vx_fidl_codec::view::vec_bytes_present({msg_var}, {off_expr}, &mut {ool_var}, 1usize, usize::MAX) else {{ return 0; }};"
                )
                if len(raw_b) > 32 and len(set(raw_b)) == 1:
                    self.emit(
                        f"if {bv}.len() != {len(raw_b)}usize || !{bv}.iter().all(|&b| b == 0x{raw_b[0]:02x}u8) {{ return 0; }}"
                    )
                else:
                    exp_v = self.fresh("exp_wvb")
                    self.emit(
                        f"let {exp_v}: &[u8] = {_rust_bytes_array(raw_b)};"
                    )
                    self.emit(f"if {bv} != {exp_v} {{ return 0; }}")
                return
            elem_sz = int(elem_ty["type_shape_v2"]["inline_size"])
            vs = self.fresh("wvs")
            vv = self.fresh("wvv")
            self.emit(f"let {vs} = {ool_var};")
            self.emit(
                f"let Some({vv}) = vx_fidl_codec::view::vec_view({msg_var}, {off_expr}, &mut {ool_var}, {elem_sz}usize, usize::MAX) else {{ return 0; }};"
            )
            self.emit(f"if {vv}.len() != {cnt}usize {{ return 0; }}")
            for i, ej in enumerate(elems):
                eoff = self._add_off(vs, i * elem_sz)
                self.emit_wire_value_check(msg_var, eoff, ool_var, elem_ty, ej)
            return

        if k == "identifier":
            ident = ir_ty["identifier"]
            dk = self.contract.decl_kind(ident)
            if dk == "protocol":
                want_tag = "0u32" if val_json["v"] is None else "u32::MAX"
                self.emit(
                    f"if vx_fidl_codec::view::u32_at({msg_var}, {off_expr}) != Some({want_tag}) {{ return 0; }}"
                )
                return
            if dk == "enum":
                sub = self.contract.enums_ir[ident]["type"]
                uty = _UNSIGNED_RUST_TY[sub]
                vfn = _PRIM_VIEW_FN[sub]
                self.emit(
                    f"if vx_fidl_codec::view::{vfn}({msg_var}, {off_expr}) != Some({int(val_json['v'])}{uty}) {{ return 0; }}"
                )
                return
            if dk == "bits":
                sub = self.contract.bits_ir[ident]["type"]["subtype"]
                uty = _UNSIGNED_RUST_TY[sub]
                vfn = _PRIM_VIEW_FN[sub]
                self.emit(
                    f"if vx_fidl_codec::view::{vfn}({msg_var}, {off_expr}) != Some({int(val_json['v'])}{uty}) {{ return 0; }}"
                )
                return
            if dk == "struct":
                st = self.contract.structs_ir[ident]
                members = st.get("members", [])
                inl_sz = int(st["type_shape_v2"]["inline_size"])
                if nullable:
                    if val_json["k"] in ("boxAbsent", "null"):
                        self.emit(
                            f"if vx_fidl_codec::view::u64_at({msg_var}, {off_expr}) != Some(0u64) {{ return 0; }}"
                        )
                        return
                    self.emit(
                        f"if vx_fidl_codec::view::u64_at({msg_var}, {off_expr}) != Some(u64::MAX) {{ return 0; }}"
                    )
                    bo = self.fresh("wbo")
                    al_sz = _al8(inl_sz)
                    self.emit(f"let {bo} = {ool_var};")
                    self.emit(
                        f"{ool_var} = match {ool_var}.checked_add({al_sz}usize) {{ Some(n) if n <= {msg_var}.len() => n, _ => return 0 }};"
                    )
                    base_expr = bo
                    inner_val = val_json["v"]
                else:
                    base_expr = off_expr
                    inner_val = val_json
                if not members:
                    self.emit(
                        f"if vx_fidl_codec::view::u8_at({msg_var}, {base_expr}) != Some(0u8) {{ return 0; }}"
                    )
                    return
                for m, fval in zip(members, inner_val["v"]):
                    moff = int(m["field_shape_v2"]["offset"])
                    foff = self._add_off(base_expr, moff)
                    self.emit_wire_value_check(
                        msg_var, foff, ool_var, m["type"], fval
                    )
                return
            if dk == "table":
                tb = self.contract.tables_ir[ident]
                members_by_ord = {
                    int(m["ordinal"]): m
                    for m in tb.get("members", [])
                    if not m.get("reserved", False)
                }
                known_by_ord = {
                    int(e["ord"]): e["v"]
                    for e in val_json["v"]
                    if e.get("known", False)
                }
                min_max_ord = max(known_by_ord.keys(), default=0)
                t_max = self.fresh("wt_max")
                t_envs = self.fresh("wt_envs")
                t_eb = self.fresh("wt_eb")
                self.emit(
                    f"if vx_fidl_codec::view::u64_at({msg_var}, {self._add_off(off_expr, 8)}) != Some(u64::MAX) {{ return 0; }}"
                )
                self.emit(f"let {t_envs} = {ool_var};")
                self.emit(
                    f"let Some({t_eb}) = vx_fidl_codec::view::vec_bytes_present({msg_var}, {off_expr}, &mut {ool_var}, 8usize, usize::MAX) else {{ return 0; }};"
                )
                self.emit(f"let {t_max} = {t_eb}.len() / 8usize;")
                if min_max_ord > 0:
                    self.emit(
                        f"if {t_max} < {min_max_ord}usize {{ return 0; }}"
                    )
                ord_v = self.fresh("wt_ord")
                eo_v = self.fresh("wt_eo")
                env_v = self.fresh("wt_env")
                self.emit(f"let mut {ord_v}: usize = 1usize;")
                self.emit(f"while {ord_v} <= {t_max} {{")
                self.emit(
                    f"    let {eo_v} = {t_envs} + ({ord_v} - 1usize) * 8usize;"
                )
                self.emit(
                    f"    let Some({env_v}) = vx_fidl_codec::view::table_envelope({msg_var}, {eo_v}) else {{ return 0; }};"
                )
                self.emit(f"    match {ord_v} {{")
                for ord_, m in sorted(members_by_ord.items()):
                    if ord_ not in known_by_ord:
                        self.emit(
                            f"        {ord_}usize => {{ if !{env_v}.is_zero() {{ return 0; }} }}"
                        )
                    else:
                        msz = int(m["type"]["type_shape_v2"]["inline_size"])
                        sub = _VerifyEmitter(
                            self.idx,
                            self.contract,
                            self.crate_alias,
                            self.prefer_view_types,
                        )
                        sub._counter = self._counter
                        if msz <= 4:
                            sub.emit(f"if !{env_v}.is_inline() {{ return 0; }}")
                            sub.emit_wire_value_check(
                                msg_var,
                                eo_v,
                                ool_var,
                                m["type"],
                                known_by_ord[ord_],
                            )
                        else:
                            vo = sub.fresh("wt_vo")
                            al_m = _al8(msz)
                            sub.emit(
                                f"if !{env_v}.is_out_of_line() {{ return 0; }}"
                            )
                            sub.emit(f"let {vo} = {ool_var};")
                            sub.emit(
                                f"{ool_var} = match {ool_var}.checked_add({al_m}usize) {{ Some(n) if n <= {msg_var}.len() => n, _ => return 0 }};"
                            )
                            sub.emit_wire_value_check(
                                msg_var,
                                vo,
                                ool_var,
                                m["type"],
                                known_by_ord[ord_],
                            )
                        self._counter = sub._counter
                        self.emit(f"        {ord_}usize => {{")
                        for ln in sub.lines:
                            self.emit(f"            {ln}")
                        self.emit("        }")
                self.emit("        _ => {")
                self.emit(f"            if {env_v}.is_out_of_line() {{")
                self.emit(
                    f"                {ool_var} = match {ool_var}.checked_add({env_v}.bytes_or_inline as usize) {{ Some(n) if n <= {msg_var}.len() => n, _ => return 0 }};"
                )
                self.emit("            }")
                self.emit("        }")
                self.emit("    }")
                self.emit(f"    {ord_v} += 1usize;")
                self.emit("}")
                return
            if dk == "union":
                if val_json["k"] in ("unionAbsent", "null"):
                    self.emit(
                        f"if vx_fidl_codec::view::u64_at({msg_var}, {off_expr}) != Some(0u64)"
                        f" || vx_fidl_codec::view::u64_at({msg_var}, {self._add_off(off_expr, 8)}) != Some(0u64) {{ return 0; }}"
                    )
                    return
                want_ord = int(val_json["ord"])
                self.emit(
                    f"if vx_fidl_codec::view::u64_at({msg_var}, {off_expr}) != Some({want_ord}u64) {{ return 0; }}"
                )
                env_v = self.fresh("wu_env")
                self.emit(
                    f"let Some({env_v}) = vx_fidl_codec::view::table_envelope({msg_var}, {self._add_off(off_expr, 8)}) else {{ return 0; }};"
                )
                if val_json["k"] == "union":
                    u_decl = self.contract.unions_ir[ident]
                    matched = [
                        m
                        for m in u_decl.get("members", [])
                        if not m.get("reserved", False)
                        and int(m["ordinal"]) == want_ord
                    ]
                    assert (
                        len(matched) == 1
                    ), f"missing union ordinal {want_ord} on {ident}"
                    m = matched[0]
                    msz = int(m["type"]["type_shape_v2"]["inline_size"])
                    if msz <= 4:
                        self.emit(f"if !{env_v}.is_inline() {{ return 0; }}")
                        self.emit_wire_value_check(
                            msg_var,
                            self._add_off(off_expr, 8),
                            ool_var,
                            m["type"],
                            val_json["v"],
                        )
                    else:
                        vo = self.fresh("wu_vo")
                        al_m = _al8(msz)
                        self.emit(
                            f"if !{env_v}.is_out_of_line() {{ return 0; }}"
                        )
                        self.emit(f"let {vo} = {ool_var};")
                        self.emit(
                            f"{ool_var} = match {ool_var}.checked_add({al_m}usize) {{ Some(n) if n <= {msg_var}.len() => n, _ => return 0 }};"
                        )
                        self.emit_wire_value_check(
                            msg_var, vo, ool_var, m["type"], val_json["v"]
                        )
                elif val_json["k"] in ("unionUnknown", "unionUnknownDropped"):
                    self.emit(f"if {env_v}.is_zero() {{ return 0; }}")
                    self.emit(f"if {env_v}.is_out_of_line() {{")
                    self.emit(
                        f"    {ool_var} = match {ool_var}.checked_add({env_v}.bytes_or_inline as usize) {{ Some(n) if n <= {msg_var}.len() => n, _ => return 0 }};"
                    )
                    self.emit("}")
                else:
                    raise ValueError(
                        f"unexpected wire union value kind {val_json['k']!r} on {ident}"
                    )
                return

        raise ValueError(f"unsupported wire IR type {ir_ty!r}")

    def emit_encoded_view_check(
        self,
        var: str,
        ir_ty: Mapping[str, Any],
        val_json: Mapping[str, Any],
        ool_var: str | None = None,
        ool_start_expr: str | None = None,
        expected_off: int | None = None,
    ) -> None:
        ev_msg = self.fresh("ev_msg")
        ev_off = self.fresh("ev_off")
        inl_sz = int(ir_ty["type_shape_v2"]["inline_size"])
        self.emit(f"let {ev_msg} = {var}.msg();")
        self.emit(f"let {ev_off} = {var}.offset();")
        if expected_off is not None:
            self.emit(f"if {ev_off} != {expected_off}usize {{ return 0; }}")
        self.emit(
            f"if {ev_off}.checked_add({inl_sz}usize).is_none_or(|end| end > {ev_msg}.len()) {{ return 0; }}"
        )
        if ool_var is not None:
            use_ool = ool_var
        else:
            use_ool = self.fresh("ev_ool")
            if ool_start_expr is not None:
                self.emit(f"let mut {use_ool}: usize = {ool_start_expr};")
            elif not self.contract.ir_type_has_ool(ir_ty):
                self.emit(f"let mut {use_ool}: usize = {ev_msg}.len();")
            else:
                self.emit(
                    f"let mut {use_ool}: usize = {ev_off} + {_al8(inl_sz)}usize;"
                )
        self.emit_wire_value_check(ev_msg, ev_off, use_ool, ir_ty, val_json)
        if ool_var is None:
            self.emit(f"if {use_ool} > {ev_msg}.len() {{ return 0; }}")

    def emit_handle_check(
        self, var: str, rust_ty: str | None, val_json: Mapping[str, Any]
    ) -> None:
        is_opt_wrapper = (
            rust_ty is not None and _unwrap_rust_option(rust_ty) is not None
        )
        if is_opt_wrapper:
            if val_json["v"] is None:
                h_unexp = self.fresh("h_unexp")
                self.emit(
                    f"if let Some({h_unexp}) = {var} {{ core::mem::forget({h_unexp}); return 0; }}"
                )
            else:
                raw_h = int(val_json["v"][0])
                hv = self.fresh("h")
                self.emit(f"let Some({hv}) = {var} else {{ return 0; }};")
                self.emit(
                    f"if vx_zx::AsHandleRef::raw_handle(&{hv}) != {raw_h}u32 {{ core::mem::forget({hv}); return 0; }}"
                )
                self.emit(f"core::mem::forget({hv});")
        else:
            want_raw = 0 if val_json["v"] is None else int(val_json["v"][0])
            self.emit(
                f"if vx_zx::AsHandleRef::raw_handle(&{var}) != {want_raw}u32 {{ core::mem::forget({var}); return 0; }}"
            )
            self.emit(f"core::mem::forget({var});")

    def emit_check(
        self,
        var: str,
        ir_ty: Mapping[str, Any],
        val_json: Mapping[str, Any],
        rust_ty: str | None = None,
        expect_opaque: bool | None = None,
        ool_var: str | None = None,
        ool_start_expr: str | None = None,
        expected_off: int | None = None,
    ):
        opaque = (
            self.contract.expects_encoded_view(ir_ty)
            if expect_opaque is None
            else expect_opaque
        )
        if rust_ty is not None:
            got_opaque = _is_encoded_view_rust_ty(rust_ty)
            assert (
                got_opaque == opaque
            ), f"IR/Rust EncodedView mismatch on {ir_ty!r}: rust_ty={rust_ty!r}, ir_opaque={opaque}"
        if opaque:
            self.emit_encoded_view_check(
                var,
                ir_ty,
                val_json,
                ool_var=ool_var,
                ool_start_expr=ool_start_expr,
                expected_off=expected_off,
            )
            return

        k = ir_ty["kind_v2"]
        nullable = bool(ir_ty.get("nullable", False))

        if k == "primitive":
            sub = ir_ty["subtype"]
            if sub == "bool":
                b_lit = "true" if val_json["v"] else "false"
                self.emit(f"if {var} != {b_lit} {{ return 0; }}")
            elif sub == "float32":
                self.emit(
                    f"if {var}.to_bits() != {int(val_json['v'])}u32 {{ return 0; }}"
                )
            elif sub == "float64":
                self.emit(
                    f"if {var}.to_bits() != {int(val_json['v'])}u64 {{ return 0; }}"
                )
            else:
                uty = _UNSIGNED_RUST_TY[sub]
                self.emit(
                    f"if ({var} as {uty}) != {int(val_json['v'])}{uty} {{ return 0; }}"
                )
            return

        if k == "internal":
            assert ir_ty["subtype"] == "framework_error"
            self.emit(
                f"if ({var} as u32) != {int(val_json['v'])}u32 {{ return 0; }}"
            )
            return

        if k == "string":
            if nullable:
                if val_json["v"] is None or val_json["k"] == "null":
                    self.emit(f"if {var}.is_some() {{ return 0; }}")
                else:
                    sv = self.fresh("s")
                    exp_b = _rust_bytes_array(bytes.fromhex(val_json["v"]))
                    exp_v = self.fresh("exp_s")
                    self.emit(f"let Some({sv}) = {var} else {{ return 0; }};")
                    self.emit(f"let {exp_v}: &[u8] = {exp_b};")
                    self.emit(f"if {sv}.as_bytes() != {exp_v} {{ return 0; }}")
            else:
                exp_b = _rust_bytes_array(bytes.fromhex(val_json["v"]))
                exp_v = self.fresh("exp_s")
                self.emit(f"let {exp_v}: &[u8] = {exp_b};")
                self.emit(f"if {var}.as_bytes() != {exp_v} {{ return 0; }}")
            return

        if k in ("handle", "endpoint"):
            if rust_ty is None:
                is_generic = (
                    k == "handle"
                    and ir_ty.get("subtype", "handle")
                    not in (
                        "channel",
                        "event",
                        "eventpair",
                        "vmo",
                        "port",
                        "stream",
                        "iob",
                    )
                    and int(ir_ty.get("obj_type", 0))
                    not in (3, 4, 5, 6, 16, 31, 33)
                )
                inferred_rt = (
                    ("NullableHandle" if is_generic else "Option<Handle>")
                    if nullable
                    else "Handle"
                )
            else:
                inferred_rt = rust_ty
            self.emit_handle_check(var, inferred_rt, val_json)
            return

        if k == "array":
            elem_ty = ir_ty["element_type"]
            cnt = int(ir_ty["element_count"])
            elems = val_json["v"]
            assert (
                len(elems) == cnt
            ), f"array count mismatch: {len(elems)} != {cnt}"
            if (
                elem_ty["kind_v2"] == "primitive"
                and elem_ty["subtype"] == "uint8"
            ):
                exp_b = _rust_bytes_array(bytes(int(e["v"]) for e in elems))
                exp_v = self.fresh("exp_arr")
                self.emit(f"let {exp_v}: &[u8] = {exp_b};")
                self.emit(f"if &{var}[..] != {exp_v} {{ return 0; }}")
                return
            assert cnt <= 16 and not self.contract.expects_encoded_view(elem_ty)
            evars = [self.fresh("ae") for _ in range(cnt)]
            pat = ", ".join(f"mut {ev}" for ev in evars)
            self.emit(f"let [{pat}] = {var};")
            for ev, ej in zip(evars, elems):
                self.emit_check(ev, elem_ty, ej)
            return

        if k == "vector":
            elem_ty = ir_ty["element_type"]
            if nullable:
                if val_json["v"] is None or val_json["k"] == "null":
                    self.emit(f"if {var}.is_some() {{ return 0; }}")
                    return
                vv = self.fresh("vec")
                self.emit(f"let Some(mut {vv}) = {var} else {{ return 0; }};")
            else:
                vv = var
            elems = val_json["v"]
            if (
                elem_ty["kind_v2"] == "primitive"
                and elem_ty["subtype"] == "uint8"
            ):
                exp_b = _rust_bytes_array(bytes(int(e["v"]) for e in elems))
                exp_v = self.fresh("exp_vec")
                self.emit(f"let {exp_v}: &[u8] = {exp_b};")
                self.emit(f"if {vv} != {exp_v} {{ return 0; }}")
                return
            self.emit(f"if {vv}.len() != {len(elems)}usize {{ return 0; }}")
            # Compact loop for long handle vectors (e.g., 64-handle `ChannelMaxHandles`).
            if (
                len(elems) > 8
                and elem_ty["kind_v2"] in ("handle", "endpoint")
                and not elem_ty.get("nullable", False)
            ):
                raw_list = ", ".join(f"{int(e['v'][0])}u32" for e in elems)
                exp_h = self.fresh("exp_hs")
                it_h = self.fresh("it_h")
                self.emit(f"for &{exp_h} in &[{raw_list}] {{")
                self.emit(
                    f"    let Some({it_h}) = {vv}.next() else {{ return 0; }};"
                )
                self.emit(
                    f"    if vx_zx::AsHandleRef::raw_handle(&{it_h}) != {exp_h} {{ core::mem::forget({it_h}); return 0; }}"
                )
                self.emit(f"    core::mem::forget({it_h});")
                self.emit("}")
                self.emit(f"if {vv}.next().is_some() {{ return 0; }}")
                return
            for ej in elems:
                iv = self.fresh("vi")
                self.emit(
                    f"let Some(mut {iv}) = {vv}.next() else {{ return 0; }};"
                )
                self.emit_check(iv, elem_ty, ej)
            self.emit(f"if {vv}.next().is_some() {{ return 0; }}")
            return

        if k == "identifier":
            ident = ir_ty["identifier"]
            dk = self.contract.decl_kind(ident)
            rs_name = _type_ident(ident)

            if dk == "protocol":
                inferred_rt = (
                    rust_ty
                    if rust_ty is not None
                    else ("Option<Channel>" if nullable else "Channel")
                )
                self.emit_handle_check(var, inferred_rt, val_json)
                return

            if dk == "enum":
                assert (
                    rs_name in self.idx.struct_kinds
                    or rs_name in self.idx.enum_unit_variants
                ), f"IR-expected enum {rs_name} missing from generated fidl.rs"
                sub = self.contract.enums_ir[ident]["type"]
                uty = _UNSIGNED_RUST_TY[sub]
                self.emit(
                    f"if ({var}.into_raw() as {uty}) != {int(val_json['v'])}{uty} {{ return 0; }}"
                )
                return

            if dk == "bits":
                assert (
                    rs_name in self.idx.struct_kinds
                ), f"IR-expected bits {rs_name} missing from generated fidl.rs"
                sub = self.contract.bits_ir[ident]["type"]["subtype"]
                uty = _UNSIGNED_RUST_TY[sub]
                self.emit(
                    f"if ({var}.bits() as {uty}) != {int(val_json['v'])}{uty} {{ return 0; }}"
                )
                return

            if dk == "struct":
                eff_rs = self._resolve_struct_rs_name(rs_name)
                assert (
                    eff_rs in self.idx.struct_kinds
                ), f"IR-expected struct {eff_rs} ({ident}) missing from generated fidl.rs"
                if nullable:
                    if val_json["k"] in ("boxAbsent", "null"):
                        unexp = self.fresh("unexp_box")
                        self.emit(
                            f"if let Some({unexp}) = {var} {{ core::mem::forget({unexp}); return 0; }}"
                        )
                        return
                    sv = self.fresh("box_s")
                    self.emit(
                        f"let Some(mut {sv}) = {var} else {{ return 0; }};"
                    )
                    inner_val = val_json["v"]
                else:
                    sv = var
                    inner_val = val_json
                st_decl = self.contract.structs_ir[ident]
                members = st_decl.get("members", [])
                if not members:
                    self.emit(f"let _: {self.crate_alias}::{eff_rs} = {sv};")
                    return
                fmap_rs = self.idx.struct_fields.get(eff_rs, {})
                fvars = [self.fresh("sf") for _ in members]
                pat_parts = [
                    f"{_field_ident(m['name'])}: mut {fv}"
                    for m, fv in zip(members, fvars)
                ]
                self.emit(
                    f"let {self.crate_alias}::{eff_rs} {{ {', '.join(pat_parts)} }} = {sv};"
                )
                for m, fv, fval in zip(members, fvars, inner_val["v"]):
                    fn_rs = _field_ident(m["name"])
                    self.emit_check(fv, m["type"], fval, fmap_rs.get(fn_rs))
                return

            if dk == "table":
                eff_rs = self._resolve_struct_rs_name(rs_name)
                assert (
                    eff_rs in self.idx.struct_kinds
                ), f"IR-expected table {eff_rs} ({ident}) missing from generated fidl.rs"
                tb_decl = self.contract.tables_ir[ident]
                members = sorted(
                    (
                        m
                        for m in tb_decl.get("members", [])
                        if not m.get("reserved", False)
                    ),
                    key=lambda m: int(m["ordinal"]),
                )
                if not members:
                    self.emit(f"let _: {self.crate_alias}::{eff_rs} = {var};")
                    return
                fmap_rs = self.idx.struct_fields.get(eff_rs, {})
                fvars = [self.fresh("tf") for _ in members]
                pat_parts = [
                    f"{_field_ident(m['name'])}: mut {fv}"
                    for m, fv in zip(members, fvars)
                ]
                self.emit(
                    f"let {self.crate_alias}::{eff_rs} {{ {', '.join(pat_parts)} }} = {var};"
                )
                known_by_ord = {
                    int(e["ord"]): e["v"]
                    for e in val_json["v"]
                    if e.get("known", False)
                }
                for m, fv in zip(members, fvars):
                    ord_ = int(m["ordinal"])
                    fn_rs = _field_ident(m["name"])
                    inner_rt = _unwrap_rust_option(fmap_rs.get(fn_rs, ""))
                    if ord_ not in known_by_ord:
                        unexp = self.fresh("unexp_tf")
                        self.emit(
                            f"if let Some({unexp}) = {fv} {{ core::mem::forget({unexp}); return 0; }}"
                        )
                    else:
                        iv = self.fresh("tv")
                        self.emit(
                            f"let Some(mut {iv}) = {fv} else {{ return 0; }};"
                        )
                        self.emit_check(
                            iv, m["type"], known_by_ord[ord_], inner_rt
                        )
                return

            if dk == "union":
                eff_rs = self._resolve_union_rs_name(rs_name)
                has_emitted_union = (
                    eff_rs in self.idx.enum_tuple_variants
                    or eff_rs in self.idx.enum_named_variants
                )
                assert (
                    has_emitted_union
                ), f"IR-expected union {eff_rs} ({ident}) missing from generated fidl.rs"
                if nullable:
                    if val_json["k"] in ("unionAbsent", "null"):
                        unexp = self.fresh("unexp_u")
                        self.emit(
                            f"if let Some({unexp}) = {var} {{ core::mem::forget({unexp}); return 0; }}"
                        )
                        return
                    uv_outer = self.fresh("opt_u")
                    self.emit(
                        f"let Some({uv_outer}) = {var} else {{ return 0; }};"
                    )
                else:
                    uv_outer = var
                u_decl = self.contract.unions_ir[ident]
                members = [
                    m
                    for m in u_decl.get("members", [])
                    if not m.get("reserved", False)
                ]
                if val_json["k"] == "union":
                    want_ord = int(val_json["ord"])
                    matched = [
                        m for m in members if int(m["ordinal"]) == want_ord
                    ]
                    assert (
                        len(matched) == 1
                    ), f"missing union ordinal {want_ord} on {ident}"
                    m = matched[0]
                    v_rs = _variant_ident(m["name"])
                    v_rt = self.idx.enum_tuple_variants.get(eff_rs, {}).get(
                        v_rs
                    )
                    iv = self.fresh("uv")
                    other_v = self.fresh("other_u")
                    self.emit(f"let mut {iv} = match {uv_outer} {{")
                    self.emit(
                        f"    {self.crate_alias}::{eff_rs}::{v_rs}(inner) => inner,"
                    )
                    self.emit(
                        f"    {other_v} => {{ core::mem::forget({other_v}); return 0; }}"
                    )
                    self.emit("};")
                    self.emit_check(iv, m["type"], val_json["v"], v_rt)
                    return
                if val_json["k"] in ("unionUnknown", "unionUnknownDropped"):
                    named_vars = self.idx.enum_named_variants.get(eff_rs, {})
                    unk_name = (
                        "UnknownOrdinal"
                        if "UnknownOrdinal" in named_vars
                        else "Unknown"
                    )
                    ord_v = self.fresh("u_ord")
                    other_v = self.fresh("other_u")
                    self.emit(f"let {ord_v} = match {uv_outer} {{")
                    self.emit(
                        f"    {self.crate_alias}::{eff_rs}::{unk_name} {{ ordinal }} => ordinal,"
                    )
                    self.emit(
                        f"    {other_v} => {{ core::mem::forget({other_v}); return 0; }}"
                    )
                    self.emit("};")
                    self.emit(
                        f"if {ord_v} != {int(val_json['ord'])}u64 {{ return 0; }}"
                    )
                    return
                raise ValueError(
                    f"unexpected union value kind {val_json['k']!r} on {ident}"
                )

        raise ValueError(f"unsupported IR type {ir_ty!r}")


def _emit_verify_fn(
    vec_idx: int,
    v: Mapping[str, Any],
    b_idx: _BindingsIndex,
    contract: _IrContract,
    methods_by_name: Mapping[str, Mapping[str, Any]],
) -> list[str] | None:
    """Emit `fn verify_vec_<idx>(req: b_fidl::ConformanceRequest<'_>) -> u32` for `v`."""
    rust_ty = v["rust_type"]
    method_name = f"Check{rust_ty}"
    method = methods_by_name.get(method_name)
    if method is None:
        # Excluded from Conformance protocol by IR (`LargeArrays`).
        return None
    variant_name = _variant_ident(method_name)
    req_variants = b_idx.enum_named_variants.get("ConformanceRequest", {})
    assert (
        variant_name in req_variants
    ), f"IR-expected variant ConformanceRequest::{variant_name} missing from bindings_rs"

    req_field_types = req_variants[variant_name]
    field_exps = contract.server_req_field_expectations(method)
    emitter = _VerifyEmitter(b_idx, contract)
    val_json = v["value"]
    assert val_json is not None, f"missing value on {v['id']}"

    if v["is_empty_struct"]:
        fq_inner = contract.fq(v["type"])
        inner_ir_ty = {
            "kind_v2": "identifier",
            "identifier": fq_inner,
            "nullable": False,
            "type_shape_v2": contract.structs_ir[fq_inner]["type_shape_v2"],
        }
        fv = emitter.fresh("inner")
        emitter.emit_check(
            fv,
            inner_ir_ty,
            val_json,
            req_field_types.get("inner"),
            expect_opaque=field_exps[0][2],
        )
        pat_fields = f"txid: _, inner: mut {fv}"
    else:
        fq_top = contract.fq(v["type"])
        dk = contract.decl_kind(fq_top)
        if dk == "struct":
            st_decl = contract.structs_ir[fq_top]
            members = st_decl.get("members", [])
            top_inl_sz = int(st_decl["type_shape_v2"]["inline_size"])
            fvars = [emitter.fresh("rf") for _ in members]
            pat_items = ["txid: _"] + [
                f"{_server_field_ident(m['name'])}: mut {fv}"
                for m, fv in zip(members, fvars)
            ]
            pat_fields = ", ".join(pat_items)
            opaque_indices = [
                i
                for i, (_fn, _fty, want_ev) in enumerate(field_exps)
                if want_ev
            ]
            shared_ool_var: str | None = None
            shared_msg_var: str | None = None
            if opaque_indices and any(
                contract.ir_type_has_ool(field_exps[i][1])
                for i in opaque_indices
            ):
                shared_msg_var = emitter.fresh("top_msg")
                shared_ool_var = emitter.fresh("top_ool")
                first_ev_fv = fvars[opaque_indices[0]]
                emitter.emit(f"let {shared_msg_var} = {first_ev_fv}.msg();")
                emitter.emit(
                    f"let mut {shared_ool_var}: usize = {16 + _al8(top_inl_sz)}usize;"
                )
            last_opaque = opaque_indices[-1] if opaque_indices else -1
            for i, (m, fv, fval, (sfn, _fty, want_ev)) in enumerate(
                zip(members, fvars, val_json["v"], field_exps)
            ):
                field_off = 16 + int(m["field_shape_v2"]["offset"])
                if want_ev:
                    emitter.emit_check(
                        fv,
                        m["type"],
                        fval,
                        req_field_types.get(sfn),
                        expect_opaque=True,
                        ool_var=shared_ool_var,
                        expected_off=field_off,
                    )
                else:
                    emitter.emit_check(
                        fv,
                        m["type"],
                        fval,
                        req_field_types.get(sfn),
                        expect_opaque=False,
                    )
                    if (
                        shared_ool_var is not None
                        and shared_msg_var is not None
                        and i < last_opaque
                        and contract.ir_type_has_ool(m["type"])
                    ):
                        emitter.emit_wire_value_check(
                            shared_msg_var,
                            f"{field_off}usize",
                            shared_ool_var,
                            m["type"],
                            fval,
                        )
            if shared_ool_var is not None and shared_msg_var is not None:
                emitter.emit(
                    f"if {shared_ool_var} > {shared_msg_var}.len() {{ return 0; }}"
                )
        else:
            decl = (
                contract.tables_ir[fq_top]
                if dk == "table"
                else contract.unions_ir[fq_top]
            )
            top_inl_sz = int(decl["type_shape_v2"]["inline_size"])
            payload_ir_ty = {
                "kind_v2": "identifier",
                "identifier": fq_top,
                "nullable": False,
                "type_shape_v2": decl["type_shape_v2"],
            }
            fv = emitter.fresh("payload")
            pat_fields = f"txid: _, payload: mut {fv}"
            want_ev = field_exps[0][2]
            emitter.emit_check(
                fv,
                payload_ir_ty,
                val_json,
                req_field_types.get("payload"),
                expect_opaque=want_ev,
                ool_start_expr=(
                    f"{16 + _al8(top_inl_sz)}usize" if want_ev else None
                ),
                expected_off=16 if want_ev else None,
            )

    out = [
        "#[inline(never)]",
        f"fn verify_vec_{vec_idx}(req: b_fidl::ConformanceRequest<'_>) -> u32 {{",
        "    match req {",
        f"        b_fidl::ConformanceRequest::{variant_name} {{ {pat_fields} }} => {{",
    ]
    for ln in emitter.lines:
        out.append(f"            {ln}")
    out += [
        "            1",
        "        }",
        "        other => {",
        "            core::mem::forget(other);",
        "            0",
        "        }",
        "    }",
        "}",
    ]
    return out


def _emit_persist_verify_fn(
    vec_idx: int,
    v: Mapping[str, Any],
    p_idx: _BindingsIndex,
    p_contract: _IrContract,
    unpersist_fn: str,
) -> list[str]:
    """Emit `fn verify_persist_vec_<idx>(b: &[u8]) -> u32` over `p_fidl::unpersist_*`."""
    emitter = _VerifyEmitter(
        p_idx, p_contract, crate_alias="p_fidl", prefer_view_types=True
    )
    val_json = v["value"]
    assert val_json is not None, f"missing value on {v['id']}"
    fq_top = p_contract.fq(v["type"])
    dk = p_contract.decl_kind(fq_top)
    if dk == "struct":
        decl = p_contract.structs_ir[fq_top]
    elif dk == "table":
        decl = p_contract.tables_ir[fq_top]
    elif dk == "union":
        decl = p_contract.unions_ir[fq_top]
    else:
        raise ValueError(f"unexpected top-level persist kind {dk} on {fq_top}")
    top_ir_ty = {
        "kind_v2": "identifier",
        "identifier": fq_top,
        "nullable": False,
        "type_shape_v2": decl["type_shape_v2"],
    }
    emitter.emit_check("val", top_ir_ty, val_json, expect_opaque=False)
    out = [
        "#[inline(never)]",
        f"fn verify_persist_vec_{vec_idx}(b: &[u8]) -> u32 {{",
        f"    let Ok(mut val) = p_fidl::{unpersist_fn}(b) else {{",
        "        return 0;",
        "    };",
        "    let ok: u32 = (|| -> u32 {",
    ]
    for ln in emitter.lines:
        out.append(f"        {ln}")
    out += [
        "        1",
        "    })();",
        "    if ok == 0 {",
        "        unsafe { LAST_VERIFY_MISMATCH = 1; }",
        "    }",
        "    ok",
        "}",
    ]
    return out


def _emit_event_verify_fn(
    vec_idx: int,
    v: Mapping[str, Any],
    b_idx: _BindingsIndex,
    contract: _IrContract,
    event_decoders: Mapping[str, tuple[bool, str]],
    expected_typed_events: set[str],
) -> list[str] | None:
    """Emit `fn verify_event_vec_<idx><'a>(b: &'a [u8], h: &'a mut [HandleInfo]) -> u32`."""
    rust_ty = v["rust_type"]
    fn_name = f"decode_on_{_to_snake_case(rust_ty)}_event"
    if fn_name not in event_decoders:
        return None
    takes_handles, ok_rust_ty = event_decoders[fn_name]
    call_expr = (
        f"b_fidl::ConformanceAsyncProxy::{fn_name}(b, h)"
        if takes_handles
        else f"b_fidl::ConformanceAsyncProxy::{fn_name}(b)"
    )
    want_typed = fn_name in expected_typed_events
    assert (
        not _is_encoded_response_ty(ok_rust_ty)
    ) == want_typed, f"event {fn_name}: ok_rust_ty={ok_rust_ty!r} disagrees with IR want_typed={want_typed}"
    if not want_typed:
        return [
            "#[inline(never)]",
            f"fn verify_event_vec_{vec_idx}<'a>(b: &'a [u8], h: &'a mut [HandleInfo]) -> u32 {{",
            "    unsafe { LAST_EVENT_TYPED = 0; }",
            f"    let Ok(enc_resp) = {call_expr} else {{",
            "        return 0;",
            "    };",
            "    if enc_resp.bytes != b {",
            "        unsafe { LAST_VERIFY_MISMATCH = 1; }",
            "        return 0;",
            "    }",
            "    1",
            "}",
        ]

    emitter = _VerifyEmitter(
        b_idx, contract, crate_alias="b_fidl", prefer_view_types=False
    )
    val_json = v["value"]
    assert val_json is not None, f"missing value on {v['id']}"
    fq_top = contract.fq(rust_ty)
    dk = contract.decl_kind(fq_top)

    if ok_rust_ty == "()":
        emitter.emit("let () = val;")
    elif dk == "struct":
        members = contract.structs_ir[fq_top].get("members", [])
        if len(members) == 1:
            m = members[0]
            fval = val_json["v"][0]
            if _is_unit_status_result_ty(ok_rust_ty):
                emitter.emit_status_result_i32_check("val", fval)
            else:
                emitter.emit_check("val", m["type"], fval, ok_rust_ty)
        else:
            assert ok_rust_ty.startswith("(") and ok_rust_ty.endswith(
                ")"
            ), f"expected tuple ok_rust_ty for {fn_name}, got {ok_rust_ty!r}"
            elem_tys = _split_top_level_commas(ok_rust_ty[1:-1])
            assert len(elem_tys) == len(
                members
            ), f"tuple arity mismatch on {fn_name}: {len(elem_tys)} != {len(members)}"
            fvars = [emitter.fresh("ef") for _ in members]
            emitter.emit(
                f"let ({', '.join(f'mut {fv}' for fv in fvars)}) = val;"
            )
            for m, fv, fval, ert in zip(
                members, fvars, val_json["v"], elem_tys
            ):
                if _is_unit_status_result_ty(ert):
                    emitter.emit_status_result_i32_check(fv, fval)
                else:
                    emitter.emit_check(fv, m["type"], fval, ert)
    elif dk in ("table", "union"):
        decl = (
            contract.tables_ir[fq_top]
            if dk == "table"
            else contract.unions_ir[fq_top]
        )
        payload_ir_ty = {
            "kind_v2": "identifier",
            "identifier": fq_top,
            "nullable": False,
            "type_shape_v2": decl["type_shape_v2"],
        }
        emitter.emit_check("val", payload_ir_ty, val_json, ok_rust_ty)
    else:
        raise ValueError(f"unexpected event payload kind {dk} on {fq_top}")

    out = [
        "#[inline(never)]",
        f"fn verify_event_vec_{vec_idx}<'a>(b: &'a [u8], h: &'a mut [HandleInfo]) -> u32 {{",
        "    unsafe { LAST_EVENT_TYPED = 1; }",
        f"    let Ok(mut val) = {call_expr} else {{",
        "        return 0;",
        "    };",
        "    let ok: u32 = (|| -> u32 {",
    ]
    for ln in emitter.lines:
        out.append(f"        {ln}")
    out += [
        "        1",
        "    })();",
        "    if ok == 0 {",
        "        unsafe { LAST_VERIFY_MISMATCH = 1; }",
        "    }",
        "    ok",
        "}",
    ]
    return out


# =============================================================================
# Encode-Lane Helpers (Preserving All 30 Handwritten Encode-Disposition Arms)
# =============================================================================


def _is_rust_allowed(v: Mapping[str, Any]) -> bool:
    allow = v.get("bindings_allowlist")
    deny = v.get("bindings_denylist") or []
    return bool((allow is None or "rust" in allow) and ("rust" not in deny))


def _method_ordinal(type_short_name: str) -> int:
    h = hashlib.sha256(
        f"test.conformance/Conformance.Check{type_short_name}".encode()
    ).digest()
    val = int.from_bytes(h[:8], "little") & 0x7FFF_FFFF_FFFF_FFFF
    return val if val != 0 else 1


def _event_ordinal(type_short_name: str) -> int:
    h = hashlib.sha256(
        f"test.conformance/Conformance.On{type_short_name}".encode()
    ).digest()
    val = int.from_bytes(h[:8], "little") & 0x7FFF_FFFF_FFFF_FFFF
    return val if val != 0 else 1


def _to_i64(u: int) -> int:
    return u - (1 << 64) if u >= (1 << 63) else u


def _to_i16(u: int) -> int:
    return u - (1 << 16) if u >= (1 << 15) else u


def _rust_str_lit(hex_str: str) -> str:
    s = bytes.fromhex(hex_str).decode("utf-8")
    return json.dumps(s)


def _rust_bytes_array(data: bytes) -> str:
    return "&[" + ", ".join(f"0x{b:02x}u8" for b in data) + "]"


def _rust_handle_infos_array(handles: Sequence[Sequence[int]]) -> str:
    items = []
    for h, obj_type, rights in handles:
        items.append(
            f"HandleInfo::from_raw(vx_types::ZxHandleInfo {{ handle: {h}u32, ty: {obj_type}u32, rights: {rights}u32, unused: 0 }})"
        )
    return "[" + ", ".join(items) + "]"


def _raw_handle_of(val: dict[str, Any]) -> int:
    assert val["k"] == "handle", f"expected handle value, got {val}"
    if val["v"] is None:
        return 0
    return int(val["v"][0])


def _rust_sample_union(val: dict[str, Any], crate_alias: str) -> str:
    k = val["k"]
    if k == "union":
        ord_ = val["ord"]
        inner = val["v"]
        if ord_ == 1:
            return f"{crate_alias}::SampleUnion::U({inner['v']}u32)"
        if ord_ == 3:
            return f"{crate_alias}::SampleUnion::St({_rust_simple_table(inner, crate_alias)})"
        raise ValueError(f"unsupported SampleUnion ordinal {ord_}")
    if k in ("unionUnknown", "unionUnknownDropped"):
        return f"{crate_alias}::SampleUnion::Unknown {{ ordinal: {val['ord']}u64 }}"
    raise ValueError(f"unsupported SampleUnion value {val}")


def _rust_sample_strict_union(val: dict[str, Any], crate_alias: str) -> str:
    assert val["k"] == "union", f"expected union value, got {val}"
    ord_ = val["ord"]
    inner = val["v"]
    if ord_ == 1:
        return f"{crate_alias}::SampleStrictUnion::U({inner['v']}u32)"
    if ord_ == 3:
        return f"{crate_alias}::SampleStrictUnion::St({_rust_simple_table(inner, crate_alias)})"
    raise ValueError(f"unsupported SampleStrictUnion ordinal {ord_}")


def _rust_simple_table(val: dict[str, Any], crate_alias: str) -> str:
    assert val["k"] == "table", f"expected table value, got {val}"
    x_expr = "None"
    y_expr = "None"
    for entry in val["v"]:
        if not entry["known"]:
            raise ValueError(
                f"unexpected unknown table entry in Rust direct encode: {entry}"
            )
        if entry["ord"] == 1:
            x_expr = f"Some({_to_i64(entry['v']['v'])}i64)"
        elif entry["ord"] == 5:
            y_expr = f"Some({_to_i64(entry['v']['v'])}i64)"
        else:
            raise ValueError(f"unexpected SimpleTable ordinal {entry['ord']}")
    return f"{crate_alias}::SimpleTable {{ x: {x_expr}, y: {y_expr} }}"


def _emit_decode_preamble(de: Mapping[str, Any], top_type: str) -> list[str]:
    ordinal = _method_ordinal(top_type)
    hdr = struct.pack("<IBBBBQ", 0, 0x02, 0x00, 0x00, 0x01, ordinal)
    msg = hdr + bytes.fromhex(de["bytes"])
    dec_words = max(128, (len(msg) + 7) // 8)
    handles = de["handles"]
    return [
        f"let dec_raw = {_rust_bytes_array(msg)};",
        f"let mut dec_storage: [u64; {dec_words}] = [0u64; {dec_words}];",
        "let dec_msg: &[u8] = unsafe {",
        "    let p = dec_storage.as_mut_ptr() as *mut u8;",
        "    core::ptr::copy_nonoverlapping(dec_raw.as_ptr(), p, dec_raw.len());",
        "    core::slice::from_raw_parts(p, dec_raw.len())",
        "};",
        f"let mut dec_hs: [HandleInfo; {len(handles)}] = {_rust_handle_infos_array(handles)};",
        "let dec_chan = unsafe { vx_zx::HandleRef::from_raw_handle(0x10) };",
        "let Some(dec_req) = b_fidl::decode_conformance_request(dec_chan, dec_msg, &mut dec_hs) else { return 0; };",
    ]


def _emit_encode_arm_body(v: Mapping[str, Any]) -> list[str]:
    ty = v["type"]
    val = v["value"]
    assert val is not None, f"missing value for encode vector {v['id']}"

    if ty == "SingleHandle":
        raw_h = _raw_handle_of(val["v"][0])
        return [
            f"let Some(h) = (unsafe {{ vx_zx::Handle::from_raw({raw_h}u32) }}) else {{ return 0; }};",
            "match b_fidl::ConformanceAsyncProxy::encode_check_single_handle_request_into(h, req_buf, &mut disp_buf) {",
            f"    Ok((nb, nh)) => finish_tx_encode(req_buf, nb, {v['ordinal']}u64, &mut disp_buf, nh, out_buf, out_cap, out_len, out_disps, out_disp_cap, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "SingleOptionalHandle":
        raw_h = _raw_handle_of(val["v"][0])
        return [
            f"let h = unsafe {{ vx_zx::NullableHandle::from_raw({raw_h}u32) }};",
            "match b_fidl::ConformanceAsyncProxy::encode_check_single_optional_handle_request_into(h, req_buf, &mut disp_buf) {",
            f"    Ok((nb, nh)) => finish_tx_encode(req_buf, nb, {v['ordinal']}u64, &mut disp_buf, nh, out_buf, out_cap, out_len, out_disps, out_disp_cap, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "MultipleHandleSubtypes":
        h0 = _raw_handle_of(val["v"][0])
        h1 = _raw_handle_of(val["v"][1])
        h2 = _raw_handle_of(val["v"][2])
        return [
            f"let Some(u) = (unsafe {{ vx_zx::Handle::from_raw({h0}u32) }}) else {{ return 0; }};",
            f"let e = unsafe {{ vx_zx::Event::from_raw({h1}u32) }};",
            f"let c = unsafe {{ vx_zx::Channel::from_raw({h2}u32) }};",
            "match b_fidl::ConformanceAsyncProxy::encode_check_multiple_handle_subtypes_request_into(u, e, c, req_buf, &mut disp_buf) {",
            f"    Ok((nb, nh)) => finish_tx_encode(req_buf, nb, {v['ordinal']}u64, &mut disp_buf, nh, out_buf, out_cap, out_len, out_disps, out_disp_cap, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "EventWithDefaultRights":
        raw_h = _raw_handle_of(val["v"][0])
        return [
            f"let h = unsafe {{ vx_zx::NullableHandle::from_raw({raw_h}u32) }}.into();",
            "match b_fidl::ConformanceAsyncProxy::encode_check_event_with_default_rights_request_into(h, req_buf, &mut disp_buf) {",
            f"    Ok((nb, nh)) => finish_tx_encode(req_buf, nb, {v['ordinal']}u64, &mut disp_buf, nh, out_buf, out_cap, out_len, out_disps, out_disp_cap, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "EventWithReducedRights":
        raw_h = _raw_handle_of(val["v"][0])
        return [
            f"let h = unsafe {{ vx_zx::NullableHandle::from_raw({raw_h}u32) }}.into();",
            "match b_fidl::ConformanceAsyncProxy::encode_check_event_with_reduced_rights_request_into(h, req_buf, &mut disp_buf) {",
            f"    Ok((nb, nh)) => finish_tx_encode(req_buf, nb, {v['ordinal']}u64, &mut disp_buf, nh, out_buf, out_cap, out_len, out_disps, out_disp_cap, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "GoldenHandleBasicRightsStruct":
        if val["k"] == "decode_expr":
            return _emit_decode_preamble(val, ty) + [
                "let b_fidl::ConformanceRequest::CheckGoldenHandleBasicRightsStruct { v: ev, .. } = dec_req else { core::mem::forget(dec_req); return 0; };",
                "match b_fidl::ConformanceAsyncProxy::encode_check_golden_handle_basic_rights_struct_request_into(ev, req_buf, &mut disp_buf) {",
                f"    Ok((nb, nh)) => finish_tx_encode(req_buf, nb, {v['ordinal']}u64, &mut disp_buf, nh, out_buf, out_cap, out_len, out_disps, out_disp_cap, out_disp_len),",
                "    Err(_) => 0,",
                "}",
            ]
        raw_h = _raw_handle_of(val["v"][0])
        return [
            f"let ev = unsafe {{ vx_zx::NullableHandle::from_raw({raw_h}u32) }}.into();",
            "match b_fidl::ConformanceAsyncProxy::encode_check_golden_handle_basic_rights_struct_request_into(ev, req_buf, &mut disp_buf) {",
            f"    Ok((nb, nh)) => finish_tx_encode(req_buf, nb, {v['ordinal']}u64, &mut disp_buf, nh, out_buf, out_cap, out_len, out_disps, out_disp_cap, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "StructOfEndpoints":
        h0 = _raw_handle_of(val["v"][0])
        h1 = _raw_handle_of(val["v"][1])
        h2 = _raw_handle_of(val["v"][2])
        h3 = _raw_handle_of(val["v"][3])
        c1 = (
            f"Some(vx_fidl::ClientEnd::new(unsafe {{ vx_zx::Channel::from_raw({h1}u32) }}))"
            if h1 != 0
            else "None"
        )
        s3 = (
            f"Some(vx_fidl::ServerEnd::new(unsafe {{ vx_zx::Channel::from_raw({h3}u32) }}))"
            if h3 != 0
            else "None"
        )
        return [
            f"let c0 = vx_fidl::ClientEnd::new(unsafe {{ vx_zx::Channel::from_raw({h0}u32) }});",
            f"let c1 = {c1};",
            f"let s2 = vx_fidl::ServerEnd::new(unsafe {{ vx_zx::Channel::from_raw({h2}u32) }});",
            f"let s3 = {s3};",
            "match b_fidl::ConformanceAsyncProxy::encode_check_struct_of_endpoints_request_into(c0, c1, s2, s3, req_buf, &mut disp_buf) {",
            f"    Ok((nb, nh)) => finish_tx_encode(req_buf, nb, {v['ordinal']}u64, &mut disp_buf, nh, out_buf, out_cap, out_len, out_disps, out_disp_cap, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "TestStrictUnionInStruct":
        xu_expr = _rust_sample_strict_union(val["v"][0], "b_fidl")
        return [
            f"let xu = {xu_expr};",
            "match b_fidl::ConformanceAsyncProxy::encode_check_test_strict_union_in_struct_request_into(xu, req_buf) {",
            f"    Ok(nb) => finish_tx_encode(req_buf, nb, {v['ordinal']}u64, &mut disp_buf, 0, out_buf, out_cap, out_len, out_disps, out_disp_cap, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "TestFlexibleUnionInStruct":
        de = (
            val
            if val["k"] == "decode_expr"
            else (val["v"][0] if val["v"][0]["k"] == "decode_expr" else None)
        )
        if de is not None:
            return _emit_decode_preamble(de, ty) + [
                "let b_fidl::ConformanceRequest::CheckTestFlexibleUnionInStruct { xu, .. } = dec_req else { core::mem::forget(dec_req); return 0; };",
                "match b_fidl::ConformanceAsyncProxy::encode_check_test_flexible_union_in_struct_request_into(xu, req_buf) {",
                f"    Ok(nb) => finish_tx_encode(req_buf, nb, {v['ordinal']}u64, &mut disp_buf, 0, out_buf, out_cap, out_len, out_disps, out_disp_cap, out_disp_len),",
                "    Err(_) => 0,",
                "}",
            ]
        f0 = val["v"][0]
        xu_expr = _rust_sample_union(f0, "b_fidl")
        return [
            f"let xu = {xu_expr};",
            "match b_fidl::ConformanceAsyncProxy::encode_check_test_flexible_union_in_struct_request_into(xu, req_buf) {",
            f"    Ok(nb) => finish_tx_encode(req_buf, nb, {v['ordinal']}u64, &mut disp_buf, 0, out_buf, out_cap, out_len, out_disps, out_disp_cap, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "TestOptionalFlexibleUnionInStruct":
        de = (
            val
            if val["k"] == "decode_expr"
            else (val["v"][0] if val["v"][0]["k"] == "decode_expr" else None)
        )
        if de is not None:
            return _emit_decode_preamble(de, ty) + [
                "let b_fidl::ConformanceRequest::CheckTestOptionalFlexibleUnionInStruct { xu, .. } = dec_req else { core::mem::forget(dec_req); return 0; };",
                "match xu {",
                "    Some(u) => match b_fidl::ConformanceAsyncProxy::encode_check_test_flexible_union_in_struct_request_into(u, req_buf) {",
                f"        Ok(nb) => finish_tx_encode(req_buf, nb, {_method_ordinal('TestFlexibleUnionInStruct')}u64, &mut disp_buf, 0, out_buf, out_cap, out_len, out_disps, out_disp_cap, out_disp_len),",
                "        Err(_) => 0,",
                "    },",
                "    None => {",
                "        let val = p_fidl::TestOptionalFlexibleUnionInStruct { xu: None };",
                "        match val.persist_into(req_buf) {",
                "            Ok(nb) => finish_persist_encode(req_buf, nb, out_buf, out_cap, out_len, out_disp_len),",
                "            Err(_) => 0,",
                "        }",
                "    }",
                "}",
            ]
        f0 = val["v"][0]
        if f0["k"] == "unionAbsent":
            xu_expr = "None"
        else:
            xu_expr = f"Some({_rust_sample_union(f0, 'p_fidl')})"
        return [
            f"let val = p_fidl::TestOptionalFlexibleUnionInStruct {{ xu: {xu_expr} }};",
            "match val.persist_into(req_buf) {",
            "    Ok(nb) => finish_persist_encode(req_buf, nb, out_buf, out_cap, out_len, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "GoldenTableStruct":
        tbl = val["v"][0]
        v_expr = "None"
        for entry in tbl["v"]:
            if entry["ord"] == 1:
                v_expr = f"Some({_to_i16(entry['v']['v'])}i16)"
        return [
            f"let val = p_fidl::GoldenTableStruct {{ v: p_fidl::GoldenTable {{ v: {v_expr} }} }};",
            "match val.persist_into(req_buf) {",
            "    Ok(nb) => finish_persist_encode(req_buf, nb, out_buf, out_cap, out_len, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "StructOfSimpleTable":
        de = (
            val
            if val["k"] == "decode_expr"
            else (val["v"][0] if val["v"][0]["k"] == "decode_expr" else None)
        )
        if de is not None:
            return _emit_decode_preamble(de, ty) + [
                "let b_fidl::ConformanceRequest::CheckStructOfSimpleTable { table, .. } = dec_req else { core::mem::forget(dec_req); return 0; };",
                "let val = p_fidl::StructOfSimpleTable { table: p_fidl::SimpleTable { x: table.x, y: table.y } };",
                "match val.persist_into(req_buf) {",
                "    Ok(nb) => finish_persist_encode(req_buf, nb, out_buf, out_cap, out_len, out_disp_len),",
                "    Err(_) => 0,",
                "}",
            ]
        f0 = val["v"][0]
        tbl_expr = _rust_simple_table(f0, "p_fidl")
        return [
            f"let val = p_fidl::StructOfSimpleTable {{ table: {tbl_expr} }};",
            "match val.persist_into(req_buf) {",
            "    Ok(nb) => finish_persist_encode(req_buf, nb, out_buf, out_cap, out_len, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "StructOfTableWith64Ordinals":
        tbl = val["v"][0]
        v63 = "None"
        v64 = "None"
        for entry in tbl["v"]:
            if entry["ord"] == 63:
                v63 = f"Some({entry['v']['v']}u8)"
            elif entry["ord"] == 64:
                v64 = f"Some({entry['v']['v']}u8)"
        return [
            f"let val = p_fidl::StructOfTableWith64Ordinals {{ t: p_fidl::TableWith64Ordinals {{ v63: {v63}, v64: {v64} }} }};",
            "match val.persist_into(req_buf) {",
            "    Ok(nb) => finish_persist_encode(req_buf, nb, out_buf, out_cap, out_len, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    if ty == "TestUnionInTable":
        tbl = val["v"][0]
        before = "None"
        xu = "None"
        after = "None"
        for entry in tbl["v"]:
            if entry["ord"] == 1:
                before = f"Some({_rust_str_lit(entry['v']['v'])})"
            elif entry["ord"] == 2:
                xu = f"Some({_rust_sample_union(entry['v'], 'p_fidl')})"
            elif entry["ord"] == 3:
                after = f"Some({_rust_str_lit(entry['v']['v'])})"
        return [
            f"let val = p_fidl::TestUnionInTable {{ value: p_fidl::UnionInTable {{ before: {before}, xu: {xu}, after: {after} }} }};",
            "match val.persist_into(req_buf) {",
            "    Ok(nb) => finish_persist_encode(req_buf, nb, out_buf, out_cap, out_len, out_disp_len),",
            "    Err(_) => 0,",
            "}",
        ]

    raise ValueError(
        f"unsupported _ENCODE_HARNESS_TYPES encode vector {v['id']} ({ty})"
    )


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--ir", required=True)
    ap.add_argument("--persist-ir", required=True)
    ap.add_argument("--vectors", required=True)
    ap.add_argument("--ct-fidl-rs", required=True)
    ap.add_argument("--bindings-fidl-rs", required=True)
    ap.add_argument("--persist-fidl-rs", required=True)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    with open(args.ir) as f:
        ir = json.load(f)
    with open(args.persist_ir) as f:
        persist_ir = json.load(f)
    with open(args.vectors) as f:
        vectors = json.load(f)
    with open(args.ct_fidl_rs) as f:
        ct_rs = f.read()
    with open(args.bindings_fidl_rs) as f:
        bindings_rs = f.read()
    with open(args.persist_fidl_rs) as f:
        persist_rs = f.read()

    b_contract = _IrContract(ir)
    p_contract = _IrContract(persist_ir)
    b_idx = _BindingsIndex(bindings_rs, ir)
    p_idx = _BindingsIndex(persist_rs, persist_ir)
    req_variants = b_idx.enum_named_variants.get("ConformanceRequest", {})
    conformance_proto = b_contract.protocols_ir["test.conformance/Conformance"]
    methods_by_name = {
        m["name"]: m
        for m in conformance_proto.get("methods", [])
        if m.get("has_request")
    }
    expected_method_count = len(methods_by_name)
    assert (
        len(req_variants) == expected_method_count
    ), f"expected all {expected_method_count} ConformanceRequest variants in bindings_rs, found {len(req_variants)}"

    event_decoders = _scan_async_event_decoders(bindings_rs)
    expected_event_count = sum(
        1
        for m in conformance_proto.get("methods", [])
        if not m.get("has_request") and m.get("has_response")
    )
    assert (
        len(event_decoders) == expected_event_count
    ), f"expected all {expected_event_count} decode_on_*_event fns in bindings_rs, found {len(event_decoders)}"

    # Fail-closed IR contract check: fail loudly if generator dropped ANY typed decl, field, or event.
    b_contract.verify_bindings_against_ir(b_idx, event_decoders)
    expected_typed_events = b_contract.expected_typed_event_decoders()

    # Fail-closed IR contract check for `persist_rs`: EXACT equality against IR-persistable decls.
    persist_fns = set(
        re.findall(r"pub\s+fn\s+(unpersist_[a-z0-9_]+)\b", persist_rs)
    )
    expected_persist_decls = p_contract.expected_persist_decls()
    expected_persist_fns = {
        f"unpersist_{_to_snake_case(_short_name(n))}"
        for n in expected_persist_decls
    }
    missing_persist = sorted(expected_persist_fns - persist_fns)
    extra_persist = sorted(persist_fns - expected_persist_fns)
    assert not missing_persist and not extra_persist, (
        f"persist_rs unpersist_* set disagrees with IR contract: "
        f"missing={missing_persist[:15]} extra={extra_persist[:15]}"
    )

    persist_ord_to_fn: dict[int, str] = {}
    for v in vectors:
        top_ty = v["type"]
        ufn = f"unpersist_{_to_snake_case(top_ty)}"
        if ufn in expected_persist_fns:
            persist_ord_to_fn[_method_ordinal(top_ty)] = ufn

    event_ord_to_fn: dict[int, tuple[str, bool]] = {}
    for v in vectors:
        rust_ty = v["rust_type"]
        efn = f"decode_on_{_to_snake_case(rust_ty)}_event"
        if efn in event_decoders:
            takes_h, _ok_ty = event_decoders[efn]
            event_ord_to_fn[_event_ordinal(rust_ty)] = (efn, takes_h)

    # Discover all emitted `validate_conformance_check_*_request` fns in `ct_rs`.
    ct_fns = set(
        re.findall(
            r"pub fn (validate_conformance_check_[a-z0-9_]+_request)\(", ct_rs
        )
    )
    ord_to_fn: dict[int, str] = {}
    for v in vectors:
        fn_name = v["rust_validate_fn"]
        if fn_name in ct_fns:
            ord_to_fn[v["ordinal"]] = fn_name

    has_send_event_default = (
        "pub fn check_event_with_default_rights(" in bindings_rs
        or "pub fn send_check_event_with_default_rights(" in bindings_rs
    )
    has_send_golden_basic = (
        "pub fn check_golden_handle_basic_rights_struct(" in bindings_rs
        or "pub fn send_check_golden_handle_basic_rights_struct(" in bindings_rs
    )

    verify_fn_blocks: list[str] = []
    verified_success_idxs: list[int] = []
    decode_failure_idxs: list[int] = []
    persist_verify_fn_blocks: list[str] = []
    persist_verified_success_idxs: list[int] = []
    persist_decode_failure_arms: list[tuple[int, str]] = []
    event_verify_fn_blocks: list[str] = []
    event_verified_arms: list[tuple[int, bool]] = []
    event_decode_failure_arms: list[tuple[int, str, bool]] = []
    event_missing_idxs: list[int] = []
    expected_typed_event_success_count = 0

    for idx, v in enumerate(vectors):
        ufn = f"unpersist_{_to_snake_case(v['type'])}"
        efn = f"decode_on_{_to_snake_case(v['rust_type'])}_event"
        if v["kind"] in ("success", "decode_success"):
            fn_lines = _emit_verify_fn(
                idx, v, b_idx, b_contract, methods_by_name
            )
            if fn_lines is not None:
                verify_fn_blocks.extend(fn_lines)
                verify_fn_blocks.append("")
                verified_success_idxs.append(idx)
            if len(v["handles"]) == 0 and ufn in expected_persist_fns:
                p_lines = _emit_persist_verify_fn(
                    idx, v, p_idx, p_contract, ufn
                )
                persist_verify_fn_blocks.extend(p_lines)
                persist_verify_fn_blocks.append("")
                persist_verified_success_idxs.append(idx)
            ev_lines = _emit_event_verify_fn(
                idx, v, b_idx, b_contract, event_decoders, expected_typed_events
            )
            if ev_lines is not None:
                takes_h, _ok_ty = event_decoders[efn]
                event_verify_fn_blocks.extend(ev_lines)
                event_verify_fn_blocks.append("")
                event_verified_arms.append((idx, takes_h))
                if efn in expected_typed_events and (
                    takes_h or len(v["handles"]) == 0
                ):
                    expected_typed_event_success_count += 1
            else:
                event_missing_idxs.append(idx)
        elif v["kind"] == "decode_failure":
            decode_failure_idxs.append(idx)
            if len(v["handles"]) == 0 and ufn in expected_persist_fns:
                persist_decode_failure_arms.append((idx, ufn))
            if efn in event_decoders:
                takes_h, _ok_ty = event_decoders[efn]
                event_decode_failure_arms.append((idx, efn, takes_h))
            else:
                event_missing_idxs.append(idx)

    expected_persist_vector_count = len(persist_verified_success_idxs) + len(
        persist_decode_failure_arms
    )

    lines: list[str] = [
        "#![allow(",
        "    dead_code,",
        "    forgetting_copy_types,",
        "    forgetting_references,",
        "    non_snake_case,",
        "    static_mut_refs,",
        "    unreachable_patterns,",
        "    unused_crate_dependencies,",
        "    unused_mut,",
        "    unused_unsafe,",
        "    unused_variables",
        ")]",
        "use fidl_gidl_upstream_bindings as b_fidl;",
        "use fidl_gidl_upstream_persist as p_fidl;",
        "use vx_fidl_persist::FIDL_PERSIST_HEADER_V2;",
        "use vx_fidl_wire::{",
        "    FIDL_DYNAMIC_FLAGS_FLEXIBLE, FIDL_DYNAMIC_FLAGS_STRICT, check_header_with_flags,",
        "};",
        "use vx_types::{ZxHandle, ZxHandleDisposition, ZxRights, ZxStatus, ZX_OK};",
        "use vx_zx::{HandleDisposition, HandleInfo, NullableHandle, ObjectType, Rights};",
        "",
        "const LOG_CAP: usize = 128;",
        "",
        "static mut REPLACE_COUNT: usize = 0;",
        "static mut REPLACE_HANDLES: [u32; LOG_CAP] = [0; LOG_CAP];",
        "static mut REPLACE_RIGHTS: [u32; LOG_CAP] = [0; LOG_CAP];",
        "",
        "static mut CLOSE_COUNT: usize = 0;",
        "static mut LAST_VERIFY_MISMATCH: u32 = 0;",
        "static mut LAST_EVENT_TYPED: u32 = 0;",
        "",
        "// 0 = none, 1 = zx_channel_write, 2 = zx_channel_write_etc",
        "static mut LAST_WRITE_KIND: u32 = 0;",
        "static mut WRITE_ETC_DISP_COUNT: usize = 0;",
        "static mut WRITE_ETC_HANDLES: [u32; LOG_CAP] = [0; LOG_CAP];",
        "static mut WRITE_ETC_TYPES: [u32; LOG_CAP] = [0; LOG_CAP];",
        "static mut WRITE_ETC_RIGHTS: [u32; LOG_CAP] = [0; LOG_CAP];",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_log_reset() {',
        "    unsafe {",
        "        REPLACE_COUNT = 0;",
        "        CLOSE_COUNT = 0;",
        "        LAST_VERIFY_MISMATCH = 0;",
        "        LAST_EVENT_TYPED = 0;",
        "        LAST_WRITE_KIND = 0;",
        "        WRITE_ETC_DISP_COUNT = 0;",
        "    }",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_last_verify_mismatch() -> u32 {',
        "    unsafe { LAST_VERIFY_MISMATCH }",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_last_event_was_typed() -> u32 {',
        "    unsafe { LAST_EVENT_TYPED }",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_expected_persist_count() -> u32 {',
        f"    {expected_persist_vector_count}u32",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_expected_typed_events_count() -> u32 {',
        f"    {expected_typed_event_success_count}u32",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_replace_count() -> u32 {',
        "    unsafe { REPLACE_COUNT as u32 }",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_replace_entry_handle(idx: u32) -> u32 {',
        "    unsafe {",
        "        let i = idx as usize;",
        "        if i < REPLACE_COUNT && i < LOG_CAP { REPLACE_HANDLES[i] } else { 0 }",
        "    }",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_replace_entry_rights(idx: u32) -> u32 {',
        "    unsafe {",
        "        let i = idx as usize;",
        "        if i < REPLACE_COUNT && i < LOG_CAP { REPLACE_RIGHTS[i] } else { 0 }",
        "    }",
        "}",
        "",
        "/// # Safety",
        "/// `out_handle` and `out_rights` must be valid, aligned, writable pointers.",
        "#[unsafe(no_mangle)]",
        'pub unsafe extern "C" fn gidl_upstream_replace_entry(',
        "    idx: u32,",
        "    out_handle: *mut u32,",
        "    out_rights: *mut u32,",
        ") -> u32 {",
        "    unsafe {",
        "        let i = idx as usize;",
        "        if i >= REPLACE_COUNT || i >= LOG_CAP {",
        "            return 0;",
        "        }",
        "        *out_handle = REPLACE_HANDLES[i];",
        "        *out_rights = REPLACE_RIGHTS[i];",
        "        1",
        "    }",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_close_count() -> u32 {',
        "    unsafe { CLOSE_COUNT as u32 }",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_write_kind() -> u32 {',
        "    unsafe { LAST_WRITE_KIND }",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_write_etc_disp_count() -> u32 {',
        "    unsafe { WRITE_ETC_DISP_COUNT as u32 }",
        "}",
        "",
        "/// # Safety",
        "/// `out_handle`, `out_type`, and `out_rights` must be valid, aligned, writable pointers.",
        "#[unsafe(no_mangle)]",
        'pub unsafe extern "C" fn gidl_upstream_write_etc_disp(',
        "    idx: u32,",
        "    out_handle: *mut u32,",
        "    out_type: *mut u32,",
        "    out_rights: *mut u32,",
        ") -> u32 {",
        "    unsafe {",
        "        let i = idx as usize;",
        "        if i >= WRITE_ETC_DISP_COUNT || i >= LOG_CAP {",
        "            return 0;",
        "        }",
        "        *out_handle = WRITE_ETC_HANDLES[i];",
        "        *out_type = WRITE_ETC_TYPES[i];",
        "        *out_rights = WRITE_ETC_RIGHTS[i];",
        "        1",
        "    }",
        "}",
        "",
        "// ---- Capturing Zircon syscall stubs ----",
        "/// # Safety",
        "/// `out` must be null or a valid, aligned, writable pointer.",
        "#[unsafe(no_mangle)]",
        'pub unsafe extern "C" fn zx_handle_replace(',
        "    handle: ZxHandle,",
        "    rights: ZxRights,",
        "    out: *mut ZxHandle,",
        ") -> ZxStatus {",
        "    unsafe {",
        "        if REPLACE_COUNT < LOG_CAP {",
        "            REPLACE_HANDLES[REPLACE_COUNT] = handle;",
        "            REPLACE_RIGHTS[REPLACE_COUNT] = rights;",
        "        }",
        "        REPLACE_COUNT += 1;",
        "        if !out.is_null() {",
        "            *out = handle;",
        "        }",
        "    }",
        "    ZX_OK",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn zx_handle_close(_h: ZxHandle) -> ZxStatus {',
        "    unsafe { CLOSE_COUNT += 1; }",
        "    ZX_OK",
        "}",
        "",
        "/// # Safety",
        "/// Caller must uphold the `zx_channel_write` FFI contract.",
        "#[unsafe(no_mangle)]",
        'pub unsafe extern "C" fn zx_channel_write(',
        "    _handle: ZxHandle,",
        "    _options: u32,",
        "    _bytes: *const u8,",
        "    _num_bytes: u32,",
        "    _handles: *const ZxHandle,",
        "    _num_handles: u32,",
        ") -> ZxStatus {",
        "    unsafe { LAST_WRITE_KIND = 1; }",
        "    ZX_OK",
        "}",
        "",
        "/// # Safety",
        "/// `handles` must point to at least `num_handles` readable `ZxHandleDisposition` values.",
        "#[unsafe(no_mangle)]",
        'pub unsafe extern "C" fn zx_channel_write_etc(',
        "    _handle: ZxHandle,",
        "    _options: u32,",
        "    _bytes: *const u8,",
        "    _num_bytes: u32,",
        "    handles: *mut ZxHandleDisposition,",
        "    num_handles: u32,",
        ") -> ZxStatus {",
        "    unsafe {",
        "        LAST_WRITE_KIND = 2;",
        "        WRITE_ETC_DISP_COUNT = 0;",
        "        let n = num_handles as usize;",
        "        let mut i = 0;",
        "        while i < n && i < LOG_CAP {",
        "            let d = &*handles.add(i);",
        "            WRITE_ETC_HANDLES[i] = d.handle;",
        "            WRITE_ETC_TYPES[i] = d.type_;",
        "            WRITE_ETC_RIGHTS[i] = d.rights;",
        "            WRITE_ETC_DISP_COUNT += 1;",
        "            i += 1;",
        "        }",
        "    }",
        "    ZX_OK",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn zx_channel_read() -> ZxStatus { -2 }',
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn zx_channel_read_etc() -> ZxStatus { -2 }',
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn zx_channel_call() -> ZxStatus { -2 }',
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn zx_object_wait_async() -> ZxStatus { -2 }',
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn zx_object_wait_one() -> ZxStatus { -2 }',
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn zx_port_wait() -> ZxStatus { -2 }',
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn zx_port_cancel() -> ZxStatus { -2 }',
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn zx_port_cancel_key() -> ZxStatus { -2 }',
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn zx_clock_get_monotonic() -> i64 { 0 }',
        "",
        "fn slice_bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {",
        "    if len == 0 { &[] } else { unsafe { core::slice::from_raw_parts(ptr, len) } }",
        "}",
        "",
        "fn slice_handles<'a>(ptr: *const HandleInfo, len: usize) -> &'a [HandleInfo] {",
        "    if len == 0 { &[] } else { unsafe { core::slice::from_raw_parts(ptr, len) } }",
        "}",
        "",
        "fn slice_handles_mut<'a>(ptr: *mut HandleInfo, len: usize) -> &'a mut [HandleInfo] {",
        "    if len == 0 { &mut [] } else { unsafe { core::slice::from_raw_parts_mut(ptr, len) } }",
        "}",
        "",
        "// ---- 1. Coding-table validator dispatcher (all 353 methods) ----",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_validate_request(',
        "    buf: *const u8,",
        "    len: usize,",
        "    handles: *const HandleInfo,",
        "    num_handles: usize,",
        ") -> u32 {",
        "    fidl_gidl_upstream_ct::validate_request(",
        "        slice_bytes(buf, len),",
        "        slice_handles(handles, num_handles),",
        "    ).is_some() as u32",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_validate_by_ordinal(',
        "    ordinal: u64,",
        "    buf: *const u8,",
        "    len: usize,",
        "    handles: *const HandleInfo,",
        "    num_handles: usize,",
        ") -> u32 {",
        "    let b = slice_bytes(buf, len);",
        "    let h = slice_handles(handles, num_handles);",
        "    match ordinal {",
    ]

    for ordinal, fn_name in sorted(ord_to_fn.items()):
        lines.append(
            f"        {ordinal}u64 => fidl_gidl_upstream_ct::{fn_name}(b, h).is_some() as u32,"
        )

    lines += [
        "        _ => 2u32,",
        "    }",
        "}",
        "",
        "// ---- 2. Generated Rust typed DecodeCursor bindings + field-by-field value verification ----",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_decode_binding(',
        "    buf: *const u8,",
        "    len: usize,",
        "    handles: *mut HandleInfo,",
        "    num_handles: usize,",
        ") -> u32 {",
        "    let b = slice_bytes(buf, len);",
        "    let h = slice_handles_mut(handles, num_handles);",
        "    let chan = unsafe { vx_zx::HandleRef::from_raw_handle(0x10) };",
        "    match fidl_gidl_upstream_bindings::decode_conformance_request(chan, b, h) {",
        "        Some(req) => {",
        "            core::mem::forget(req);",
        "            1",
        "        }",
        "        None => 0,",
        "    }",
        "}",
        "",
    ]

    lines.extend(verify_fn_blocks)

    lines += [
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_decode_and_verify_binding(',
        "    vec_idx: u32,",
        "    buf: *const u8,",
        "    len: usize,",
        "    handles: *mut HandleInfo,",
        "    num_handles: usize,",
        ") -> u32 {",
        "    let b = slice_bytes(buf, len);",
        "    let h = slice_handles_mut(handles, num_handles);",
        "    let chan = unsafe { vx_zx::HandleRef::from_raw_handle(0x10) };",
        "    let Some(req) = fidl_gidl_upstream_bindings::decode_conformance_request(chan, b, h) else {",
        "        return 0;",
        "    };",
        "    let ok = match vec_idx {",
    ]

    for idx in verified_success_idxs:
        lines.append(f"        {idx}u32 => verify_vec_{idx}(req),")

    if decode_failure_idxs:
        df_pat = " | ".join(f"{idx}u32" for idx in decode_failure_idxs)
        lines.append(f"        {df_pat} => {{ core::mem::forget(req); 1 }},")

    lines += [
        "        _ => { core::mem::forget(req); 0 }",
        "    };",
        "    if ok == 0 {",
        "        unsafe { LAST_VERIFY_MISMATCH = 1; }",
        "    }",
        "    ok",
        "}",
        "",
        "// ---- 2b. Generated RFC-0120 persistence decoders + field-by-field value verification ----",
    ]

    lines.extend(persist_verify_fn_blocks)

    lines += [
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_unpersist_by_type_ord(',
        "    ordinal: u64,",
        "    buf: *const u8,",
        "    len: usize,",
        ") -> u32 {",
        "    let b = slice_bytes(buf, len);",
        "    match ordinal {",
    ]

    for ordinal, ufn in sorted(persist_ord_to_fn.items()):
        lines.append(
            f"        {ordinal}u64 => p_fidl::{ufn}(b).is_ok() as u32,"
        )

    lines += [
        "        _ => 2u32,",
        "    }",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_unpersist_and_verify(',
        "    vec_idx: u32,",
        "    buf: *const u8,",
        "    len: usize,",
        ") -> u32 {",
        "    let b = slice_bytes(buf, len);",
        "    match vec_idx {",
    ]

    for idx in persist_verified_success_idxs:
        lines.append(f"        {idx}u32 => verify_persist_vec_{idx}(b),")

    for idx, ufn in persist_decode_failure_arms:
        lines.append(f"        {idx}u32 => p_fidl::{ufn}(b).is_ok() as u32,")

    lines += [
        "        _ => 2u32,",
        "    }",
        "}",
        "",
        "// ---- 2c. Generated ConformanceAsyncProxy event decoders + value verification ----",
    ]

    lines.extend(event_verify_fn_blocks)

    lines += [
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_decode_event_by_ordinal(',
        "    ordinal: u64,",
        "    buf: *const u8,",
        "    len: usize,",
        "    handles: *mut HandleInfo,",
        "    num_handles: usize,",
        ") -> u32 {",
        "    let b = slice_bytes(buf, len);",
        "    let h = slice_handles_mut(handles, num_handles);",
        "    match ordinal {",
    ]

    for ordinal, (efn, takes_h) in sorted(event_ord_to_fn.items()):
        if takes_h:
            lines.append(
                f"        {ordinal}u64 => match b_fidl::ConformanceAsyncProxy::{efn}(b, h) {{ Ok(v) => {{ core::mem::forget(v); 1 }} Err(_) => 0 }},"
            )
        else:
            lines.append(
                f"        {ordinal}u64 => if num_handles != 0 {{ 2u32 }} else {{ match b_fidl::ConformanceAsyncProxy::{efn}(b) {{ Ok(v) => {{ core::mem::forget(v); 1 }} Err(_) => 0 }} }},"
            )

    lines += [
        "        _ => 3u32,",
        "    }",
        "}",
        "",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_decode_and_verify_event(',
        "    vec_idx: u32,",
        "    buf: *const u8,",
        "    len: usize,",
        "    handles: *mut HandleInfo,",
        "    num_handles: usize,",
        ") -> u32 {",
        "    let b = slice_bytes(buf, len);",
        "    let h = slice_handles_mut(handles, num_handles);",
        "    match vec_idx {",
    ]

    for idx, takes_h in event_verified_arms:
        if takes_h:
            lines.append(f"        {idx}u32 => verify_event_vec_{idx}(b, h),")
        else:
            lines.append(
                f"        {idx}u32 => if num_handles != 0 {{ 2u32 }} else {{ verify_event_vec_{idx}(b, h) }},"
            )

    for idx, efn, takes_h in event_decode_failure_arms:
        if takes_h:
            lines.append(
                f"        {idx}u32 => match b_fidl::ConformanceAsyncProxy::{efn}(b, h) {{ Ok(v) => {{ core::mem::forget(v); 1 }} Err(_) => 0 }},"
            )
        else:
            lines.append(
                f"        {idx}u32 => if num_handles != 0 {{ 2u32 }} else {{ match b_fidl::ConformanceAsyncProxy::{efn}(b) {{ Ok(v) => {{ core::mem::forget(v); 1 }} Err(_) => 0 }} }},"
            )

    if event_missing_idxs:
        em_pat = " | ".join(f"{idx}u32" for idx in event_missing_idxs)
        lines.append(f"        {em_pat} => 3u32,")

    lines += [
        "        _ => 2u32,",
        "    }",
        "}",
        "",
        "// ---- 3. RFC-0138 dynamic_flags check on vx_fidl_wire (BUG-R5) ----",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_check_header_rfc0138(',
        "    buf: *const u8,",
        "    len: usize,",
        "    expected_ordinal: u64,",
        "    flexible: u32,",
        ") -> u32 {",
        "    let dyn_flags = if flexible != 0 {",
        "        FIDL_DYNAMIC_FLAGS_FLEXIBLE",
        "    } else {",
        "        FIDL_DYNAMIC_FLAGS_STRICT",
        "    };",
        "    check_header_with_flags(slice_bytes(buf, len), expected_ordinal, false, dyn_flags, 0)",
        "        .is_some() as u32",
        "}",
        "",
        "// ---- 4. Generated AsyncProxy handle-write probe (BUG-R6 write_etc) ----",
        "#[unsafe(no_mangle)]",
        'pub extern "C" fn gidl_upstream_encode_handle_disp_probe(kind: u32, raw_handle: u32) -> i32 {',
        "    gidl_upstream_log_reset();",
        "    let chan = unsafe { vx_zx::Channel::from_raw(0x10) };",
        "    let proxy = fidl_gidl_upstream_bindings::ConformanceAsyncProxy::new(chan);",
        "    let h = unsafe { vx_zx::NullableHandle::from_raw(raw_handle) };",
        "    let res = match kind {",
    ]

    if has_send_event_default:
        lines.append(
            "        0 => proxy.check_event_with_default_rights(h.into()),"
        )
    if has_send_golden_basic:
        lines.append(
            "        1 => proxy.check_golden_handle_basic_rights_struct(h.into()),"
        )

    lines += [
        "        _ => Err(vx_zx::Status::NOT_SUPPORTED),",
        "    };",
        "    // Avoid closing synthetic channel handle 0x10 inside probe stats.",
        "    let _ = core::mem::ManuallyDrop::new(proxy);",
        "    match res {",
        "        Ok(()) => 0,",
        "        Err(s) => s.into_raw(),",
        "    }",
        "}",
        "",
        "// ---- 5. Rust GIDL encode lane (all Rust-applicable _ENCODE_HARNESS_TYPES encode vectors) ----",
        "fn empty_disp() -> HandleDisposition<'static> {",
        "    HandleDisposition::move_handle(NullableHandle::invalid(), ObjectType::NONE, Rights::NONE)",
        "}",
        "",
        "unsafe fn finish_tx_encode(",
        "    req_buf: &[u8],",
        "    nbytes: usize,",
        "    expected_ordinal: u64,",
        "    disp_buf: &mut [HandleDisposition<'static>],",
        "    nhandles: usize,",
        "    out_buf: *mut u8,",
        "    out_cap: usize,",
        "    out_len: *mut usize,",
        "    out_disps: *mut u32,",
        "    out_disp_cap: usize,",
        "    out_disp_len: *mut usize,",
        ") -> u32 {",
        "    if nbytes < 16 {",
        "        return 0;",
        "    }",
        "    if check_header_with_flags(&req_buf[..16], expected_ordinal, false, FIDL_DYNAMIC_FLAGS_STRICT, 0).is_none() {",
        "        return 0;",
        "    }",
        "    let body_len = nbytes - 16;",
        "    if body_len > out_cap || nhandles > out_disp_cap {",
        "        return 0;",
        "    }",
        "    unsafe {",
        "        core::ptr::copy_nonoverlapping(req_buf.as_ptr().add(16), out_buf, body_len);",
        "        *out_len = body_len;",
        "        let mut i = 0;",
        "        while i < nhandles {",
        "            let d = &disp_buf[i];",
        "            *out_disps.add(3 * i + 0) = d.raw_handle();",
        "            *out_disps.add(3 * i + 1) = d.object_type().into_raw();",
        "            *out_disps.add(3 * i + 2) = d.rights().bits();",
        "            // Prevent Drop from closing synthetic raw handle IDs.",
        "            let taken = core::mem::replace(&mut disp_buf[i], empty_disp());",
        "            core::mem::forget(taken);",
        "            i += 1;",
        "        }",
        "        *out_disp_len = nhandles;",
        "    }",
        "    1",
        "}",
        "",
        "unsafe fn finish_persist_encode(",
        "    req_buf: &[u8],",
        "    nbytes: usize,",
        "    out_buf: *mut u8,",
        "    out_cap: usize,",
        "    out_len: *mut usize,",
        "    out_disp_len: *mut usize,",
        ") -> u32 {",
        "    if nbytes < 8 {",
        "        return 0;",
        "    }",
        "    let hdr = u64::from_le_bytes([",
        "        req_buf[0], req_buf[1], req_buf[2], req_buf[3],",
        "        req_buf[4], req_buf[5], req_buf[6], req_buf[7],",
        "    ]);",
        "    if hdr != FIDL_PERSIST_HEADER_V2 {",
        "        return 0;",
        "    }",
        "    let body_len = nbytes - 8;",
        "    if body_len > out_cap {",
        "        return 0;",
        "    }",
        "    unsafe {",
        "        core::ptr::copy_nonoverlapping(req_buf.as_ptr().add(8), out_buf, body_len);",
        "        *out_len = body_len;",
        "        *out_disp_len = 0;",
        "    }",
        "    1",
        "}",
        "",
        "/// # Safety",
        "/// `out_buf`, `out_len`, `out_disps`, and `out_disp_len` must be valid writable pointers for their capacities.",
        "#[unsafe(no_mangle)]",
        'pub unsafe extern "C" fn gidl_upstream_encode_binding(',
        "    vec_idx: u32,",
        "    out_buf: *mut u8,",
        "    out_cap: usize,",
        "    out_len: *mut usize,",
        "    out_disps: *mut u32,",
        "    out_disp_cap: usize,",
        "    out_disp_len: *mut usize,",
        ") -> u32 {",
        "    let mut req_storage: [u64; 512] = [0u64; 512];",
        "    let req_buf: &mut [u8] = unsafe {",
        "        core::slice::from_raw_parts_mut(req_storage.as_mut_ptr() as *mut u8, 512 * 8)",
        "    };",
        "    let mut disp_buf: [HandleDisposition<'static>; 16] = [",
        "        empty_disp(), empty_disp(), empty_disp(), empty_disp(),",
        "        empty_disp(), empty_disp(), empty_disp(), empty_disp(),",
        "        empty_disp(), empty_disp(), empty_disp(), empty_disp(),",
        "        empty_disp(), empty_disp(), empty_disp(), empty_disp(),",
        "    ];",
        "    unsafe {",
        "        *out_len = 0;",
        "        *out_disp_len = 0;",
        "    }",
        "    match vec_idx {",
    ]

    for idx, v in enumerate(vectors):
        if v["type"] not in _ENCODE_HARNESS_TYPES:
            continue
        if v["kind"] not in ("success", "encode_success", "encode_failure"):
            continue
        if not _is_rust_allowed(v):
            continue
        body_lines = _emit_encode_arm_body(v)
        lines.append(f"        {idx}u32 => unsafe {{")
        for bl in body_lines:
            lines.append(f"            {bl}")
        lines.append("        },")

    lines += [
        "        _ => 2u32,",
        "    }",
        "}",
        "",
    ]

    with open(args.out, "w") as f:
        f.write("\n".join(lines))


if __name__ == "__main__":
    main()
