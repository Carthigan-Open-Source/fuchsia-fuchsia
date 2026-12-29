#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Inject synthetic `test.conformance/Conformance` protocol into `conformance.fidl.json`.

Reads only the `fidlc` JSON IR (no `.gidl` parser or `vectors.json` dependency)
and adds deterministic strict one-way request methods (`Check<Type>`) and
strict server-to-client events (`On<Type>`) for every struct whose type graph
fits within `vx_fidl_walk`'s 16-bit inline-size coding-table header
(`< 65536` bytes), wrapping empty structs in 1-byte `GidlWrap<Type>` structs so
their exact 1-byte + 7-byte-padding wire encoding is validated. Also adds
`Check<Type>` one-way methods for non-cyclic, coding-table-eligible tables and
non-result unions so `decode(...)` expressions targeting tables or unions can
be decoded through `decode_conformance_request`.
"""

import argparse
import hashlib
import json
from typing import Any

_MAX_CODING_TABLE_INLINE_SIZE = 65535


def _ordinal(method_name: str) -> int:
    digest = hashlib.sha256(
        f"test.conformance/Conformance.{method_name}".encode()
    ).digest()
    val = int.from_bytes(digest[:8], "little") & 0x7FFF_FFFF_FFFF_FFFF
    return val if val != 0 else 1


def _has_oversized_inline(ir: dict[str, Any]) -> set[str]:
    """Return qualified decl names containing any node with `inline_size >= 65536`."""
    decls: dict[str, dict[str, Any]] = {}
    for key in (
        "struct_declarations",
        "table_declarations",
        "union_declarations",
    ):
        for d in ir.get(key, []):
            decls[d["name"]] = d

    def type_oversized(t: dict[str, Any], seen: set[str]) -> bool:
        shape = t.get("type_shape_v2", {})
        if int(shape.get("inline_size", 0)) > _MAX_CODING_TABLE_INLINE_SIZE:
            return True
        kind = t.get("kind_v2")
        if kind in ("array", "vector"):
            return type_oversized(t["element_type"], seen)
        if kind == "identifier":
            ident = t["identifier"]
            if ident in decls and ident not in seen:
                return decl_oversized(ident, seen | {ident})
        return False

    def decl_oversized(name: str, seen: set[str]) -> bool:
        d = decls[name]
        if (
            int(d.get("type_shape_v2", {}).get("inline_size", 0))
            > _MAX_CODING_TABLE_INLINE_SIZE
        ):
            return True
        for m in d.get("members", []):
            if not m.get("reserved", False) and "type" in m:
                if type_oversized(m["type"], seen):
                    return True
        return False

    return {name for name in decls if decl_oversized(name, {name})}


def _compute_cyclic_decls(ir: dict[str, Any]) -> set[str]:
    """Mirror `IrAnalysis.isSizeCyclic` so cyclic tables/unions are excluded."""
    decls: dict[str, tuple[str, dict[str, Any]]] = {}
    for kind, key in (
        ("struct", "struct_declarations"),
        ("table", "table_declarations"),
        ("union", "union_declarations"),
    ):
        for d in ir.get(key, []):
            decls[d["name"]] = (kind, d)

    def type_refs(t: dict[str, Any]) -> list[str]:
        k = t.get("kind_v2")
        if k == "identifier":
            return [t["identifier"]]
        if k in ("array", "vector"):
            return type_refs(t["element_type"])
        return []

    def env_refs(t: dict[str, Any]) -> list[str]:
        k = t.get("kind_v2")
        if k == "identifier":
            return [t["identifier"]]
        if k == "array":
            return type_refs(t["element_type"])
        if k == "vector" and t.get("nullable", False):
            return type_refs(t["element_type"])
        return []

    def step(name: str) -> list[str]:
        if name not in decls:
            return []
        kind, d = decls[name]
        out: list[str] = []
        for m in d.get("members", []):
            if not m.get("reserved", False) and "type" in m:
                out.extend(
                    type_refs(m["type"])
                    if kind == "struct"
                    else env_refs(m["type"])
                )
        return out

    cyclic: set[str] = set()
    for target in decls:
        frontier = step(target)
        visited = set(frontier)
        found = target in visited
        while frontier and not found:
            nxt: list[str] = []
            for cur in frontier:
                for ref in step(cur):
                    if ref == target:
                        found = True
                        break
                    if ref not in visited:
                        visited.add(ref)
                        nxt.append(ref)
                if found:
                    break
            frontier = nxt
        if found:
            cyclic.add(target)
    return cyclic


def _make_empty_wrapper(empty_short: str) -> tuple[str, dict[str, Any]]:
    wrap_short = f"GidlWrap{empty_short}"
    wrap_name = f"test.conformance/{wrap_short}"
    shape = {
        "inline_size": 1,
        "alignment": 1,
        "depth": 0,
        "max_handles": 0,
        "max_out_of_line": 0,
        "has_padding": False,
        "has_flexible_envelope": False,
    }
    return wrap_short, {
        "name": wrap_name,
        "naming_context": [wrap_short],
        "location": {
            "filename": "synthetic_conformance_protocols.fidl",
            "line": 1,
            "column": 1,
            "length": 1,
        },
        "deprecated": False,
        "members": [
            {
                "type": {
                    "kind_v2": "identifier",
                    "identifier": f"test.conformance/{empty_short}",
                    "nullable": False,
                    "type_shape_v2": dict(shape),
                },
                "name": "inner",
                "location": {
                    "filename": "synthetic_conformance_protocols.fidl",
                    "line": 1,
                    "column": 1,
                    "length": 5,
                },
                "deprecated": False,
                "field_shape_v2": {"offset": 0, "padding": 0},
            }
        ],
        "resource": False,
        "is_empty_success_struct": False,
        "type_shape_v2": shape,
    }


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--ir", required=True)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    with open(args.ir) as f:
        ir = json.load(f)

    oversized = _has_oversized_inline(ir)
    cyclic = _compute_cyclic_decls(ir)

    decl_by_short: dict[str, dict[str, Any]] = {}
    empty_structs: list[str] = []
    struct_methods: list[str] = []
    for d in ir.get("struct_declarations", []):
        if d["name"] in oversized or d.get("is_empty_success_struct", False):
            continue
        short = d["name"].split("/")[-1]
        decl_by_short[short] = d
        if not d.get("members"):
            empty_structs.append(short)
        else:
            struct_methods.append(short)

    for es in sorted(empty_structs):
        wrap_short, wrap_decl = _make_empty_wrapper(es)
        ir["struct_declarations"].append(wrap_decl)
        ir["declarations"][wrap_decl["name"]] = "struct"
        ir["declaration_order"].append(wrap_decl["name"])
        decl_by_short[wrap_short] = wrap_decl
        struct_methods.append(wrap_short)

    decode_only_methods: list[str] = []
    for key in ("table_declarations", "union_declarations"):
        for d in ir.get(key, []):
            if d["name"] in oversized or d["name"] in cyclic:
                continue
            if key == "union_declarations":
                if d.get("is_result", False):
                    continue
                non_reserved = [
                    m
                    for m in d.get("members", [])
                    if not m.get("reserved", False)
                ]
                if not non_reserved and d.get("strict", False):
                    continue
            short = d["name"].split("/")[-1]
            decl_by_short[short] = d
            decode_only_methods.append(short)

    methods: list[dict[str, Any]] = []
    event_set = set(struct_methods)
    for short in sorted(set(struct_methods) | set(decode_only_methods)):
        d = decl_by_short[short]
        payload_ref = {
            "kind_v2": "identifier",
            "identifier": d["name"],
            "nullable": False,
            "type_shape_v2": d["type_shape_v2"],
        }
        methods.append(
            {
                "kind": "oneway",
                "ordinal": _ordinal(f"Check{short}"),
                "name": f"Check{short}",
                "strict": True,
                "location": d.get("location", {}),
                "deprecated": False,
                "has_request": True,
                "maybe_request_payload": payload_ref,
                "has_response": False,
                "is_composed": False,
                "has_error": False,
            }
        )
        if short in event_set:
            methods.append(
                {
                    "kind": "event",
                    "ordinal": _ordinal(f"On{short}"),
                    "name": f"On{short}",
                    "strict": True,
                    "location": d.get("location", {}),
                    "deprecated": False,
                    "has_request": False,
                    "has_response": True,
                    "maybe_response_payload": payload_ref,
                    "is_composed": False,
                    "has_error": False,
                }
            )

    proto_name = "test.conformance/Conformance"
    ir.setdefault("protocol_declarations", []).append(
        {
            "name": proto_name,
            "openness": "closed",
            "methods": methods,
            "composed_protocols": [],
        }
    )
    ir.setdefault("declarations", {})[proto_name] = "protocol"
    ir.setdefault("declaration_order", []).append(proto_name)

    with open(args.out, "w") as f:
        json.dump(ir, f)


if __name__ == "__main__":
    main()
