#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Inject synthetic `test.conformance/Conformance` protocol into `conformance.fidl.json`.

Wraps every top-level struct, table, and union referenced by the 29 upstream `.gidl`
files in both a deterministic one-way strict FIDL request method (`Check<Type>`) and a
deterministic strict server-to-client FIDL event (`On<Type>`) so `fidlgen_curry` emits
coding-table request/response validators, typed server `DecodeCursor` request decoders,
typed `ConformanceAsyncProxy::decode_on_*_event` client decoders, and Lean `Schema` /
`CodingTable` entries for the full upstream conformance suite.

Types exceeding `vx_fidl_walk`'s 16-bit inline-size coding-table header (`LargeArrays`)
are excluded from the synthetic protocol (while remaining in `struct_declarations` so
Lean `Schema` still tests them) and tracked explicitly in `known_debt.json`.
"""

import argparse
import hashlib
import json
from typing import Any

# Types whose inline size exceeds `vx_fidl_walk`'s 16-bit coding-table header capacity.
_CODING_TABLE_EXCLUDED_TYPES = frozenset({"LargeArrays"})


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


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--ir", required=True)
    ap.add_argument("--vectors", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument(
        "--only-types",
        default="",
        help="Optional comma-separated subset of short type names",
    )
    ap.add_argument(
        "--prune-to-only-types",
        action="store_true",
        help="Prune declaration lists to the transitive closure of --only-types",
    )
    args = ap.parse_args()

    with open(args.ir) as f:
        ir = json.load(f)
    with open(args.vectors) as f:
        vectors = json.load(f)

    only_set = (
        {t.strip() for t in args.only_types.split(",") if t.strip()}
        if args.only_types
        else None
    )

    decl_kind: dict[str, tuple[str, dict[str, Any]]] = {}
    empty_structs: set[str] = set()
    for k, key in [
        ("struct", "struct_declarations"),
        ("table", "table_declarations"),
        ("union", "union_declarations"),
    ]:
        for d in ir.get(key, []):
            short = d["name"].split("/")[-1]
            decl_kind[short] = (k, d)
            if k == "struct" and len(d.get("members", [])) == 0:
                empty_structs.add(short)

    top_types = sorted({v["type"] for v in vectors})
    if only_set is not None:
        unknown_in_vectors = sorted(only_set - set(top_types))
        if unknown_in_vectors:
            raise ValueError(
                f"--only-types specified type(s) not present in GIDL vectors: "
                f"{unknown_in_vectors}"
            )
        unknown_in_ir = sorted(only_set - set(decl_kind))
        if unknown_in_ir:
            raise ValueError(
                f"--only-types specified type(s) not found in FIDL IR declarations: "
                f"{unknown_in_ir}"
            )
        top_types = [t for t in top_types if t in only_set]

    if args.prune_to_only_types:
        assert (
            only_set is not None
        ), "--prune-to-only-types requires --only-types"
        # Compute transitive closure of all declarations referenced from `only_set`.
        by_name: dict[str, tuple[str, dict[str, Any]]] = {}
        for key in (
            "struct_declarations",
            "table_declarations",
            "union_declarations",
            "enum_declarations",
            "bits_declarations",
            "protocol_declarations",
        ):
            for d in ir.get(key, []):
                by_name[d["name"]] = (key, d)

        def _type_refs(t: dict[str, Any]) -> list[str]:
            k = t.get("kind_v2")
            if k == "identifier":
                return [t["identifier"]]
            if k in ("vector", "array"):
                return _type_refs(t["element_type"])
            return []

        keep: set[str] = {
            decl_kind[t][1]["name"] for t in top_types if t in decl_kind
        }
        worklist = list(keep)
        while worklist:
            cur = worklist.pop()
            if cur not in by_name:
                continue
            key, d = by_name[cur]
            refs: list[str] = []
            if key in (
                "struct_declarations",
                "table_declarations",
                "union_declarations",
            ):
                for m in d.get("members", []):
                    if not m.get("reserved", False) and "type" in m:
                        refs.extend(_type_refs(m["type"]))
            for r in refs:
                if r not in keep and r in by_name:
                    keep.add(r)
                    worklist.append(r)

        for key in (
            "struct_declarations",
            "table_declarations",
            "union_declarations",
            "enum_declarations",
            "bits_declarations",
            "const_declarations",
            "alias_declarations",
            "new_type_declarations",
            "protocol_declarations",
            "service_declarations",
        ):
            if key in ir:
                ir[key] = [d for d in ir[key] if d.get("name") in keep]
        if "declarations" in ir:
            ir["declarations"] = {
                k: v for k, v in ir["declarations"].items() if k in keep
            }
        if "declaration_order" in ir:
            ir["declaration_order"] = [
                n for n in ir["declaration_order"] if n in keep
            ]

    # Add synthetic 1-byte wrapper structs for standalone empty structs so `vx_fidl_walk`
    # validates their exact 1B + 7B-pad wire encoding as a transactional payload.
    extra_types: list[str] = []
    for es in sorted(empty_structs):
        if es not in top_types:
            continue
        wrap_short = f"GidlWrap{es}"
        wrap_name = f"test.conformance/{wrap_short}"
        wrap_decl = {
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
                        "identifier": f"test.conformance/{es}",
                        "nullable": False,
                        "type_shape_v2": {
                            "inline_size": 1,
                            "alignment": 1,
                            "depth": 0,
                            "max_handles": 0,
                            "max_out_of_line": 0,
                            "has_padding": False,
                            "has_flexible_envelope": False,
                        },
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
            "type_shape_v2": {
                "inline_size": 1,
                "alignment": 1,
                "depth": 0,
                "max_handles": 0,
                "max_out_of_line": 0,
                "has_padding": False,
                "has_flexible_envelope": False,
            },
        }
        ir["struct_declarations"].append(wrap_decl)
        ir["declarations"][wrap_name] = "struct"
        ir["declaration_order"].append(wrap_name)
        decl_kind[wrap_short] = ("struct", wrap_decl)
        extra_types.append(wrap_short)

    method_types = sorted(
        (set(top_types) - empty_structs - _CODING_TABLE_EXCLUDED_TYPES)
        | set(extra_types)
    )

    methods: list[dict[str, Any]] = []
    for t in method_types:
        if t not in decl_kind:
            continue
        _k, d = decl_kind[t]
        fq = d["name"]
        payload_ref = {
            "kind_v2": "identifier",
            "identifier": fq,
            "nullable": False,
            "type_shape_v2": d["type_shape_v2"],
        }
        methods.append(
            {
                "kind": "oneway",
                "ordinal": _method_ordinal(t),
                "name": f"Check{t}",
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
        methods.append(
            {
                "kind": "event",
                "ordinal": _event_ordinal(t),
                "name": f"On{t}",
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

    proto: dict[str, Any] = {
        "name": "test.conformance/Conformance",
        "openness": "closed",
        "methods": methods,
        "composed_protocols": [],
    }
    ir.setdefault("protocol_declarations", []).append(proto)
    ir.setdefault("declarations", {})[
        "test.conformance/Conformance"
    ] = "protocol"
    ir.setdefault("declaration_order", []).append(
        "test.conformance/Conformance"
    )

    with open(args.out, "w") as f:
        json.dump(ir, f)


if __name__ == "__main__":
    main()
