#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Build-time generator emitting `RealIrData.lean` from canonical `*.fidl.json` IRs.

Reads the canonical Fuchsia protocol IR files via Bazel labels (never copying them
into git) and emits:
  - exact `FidlgenCurry.Ir.IrLibrary` AST constants (for pure-kernel, axiom-audited
    translation-validation proofs in `LowerSoundness.lean`),
  - extracted `@selector` override maps (`SelectorMap`), and
  - exact raw JSON strings (so the executable `live_json_test` cross-checks Lean's
    `FidlgenCurry.Ir.parse` and `extractJsonSelectors` against the AST constants).
"""

import json
import pathlib
import sys
from collections.abc import Mapping, Sequence
from typing import Any

_DECL_KINDS = (
    "struct_declarations",
    "table_declarations",
    "union_declarations",
    "enum_declarations",
    "bits_declarations",
)


def _lean_str(s: str) -> str:
    out = ['"']
    for ch in s:
        if ch == "\\":
            out.append("\\\\")
        elif ch == '"':
            out.append('\\"')
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\r":
            out.append("\\r")
        elif ch == "\t":
            out.append("\\t")
        else:
            out.append(ch)
    out.append('"')
    return "".join(out)


def _lean_bool(b: bool) -> str:
    return "true" if b else "false"


def _lean_opt_nat(v: Any) -> str:
    return "none" if v is None else f"(some {int(v)})"


def _lean_shape(sh: Mapping[str, Any]) -> str:
    return (
        "{ "
        f"inlineSize := {int(sh['inline_size'])}, "
        f"alignment := {int(sh['alignment'])}, "
        f"depth := {int(sh['depth'])}, "
        f"maxHandles := {int(sh['max_handles'])}, "
        f"maxOutOfLine := {int(sh['max_out_of_line'])}, "
        f"hasPadding := {_lean_bool(bool(sh.get('has_padding', False)))}, "
        f"hasFlexibleEnvelope := {_lean_bool(bool(sh.get('has_flexible_envelope', False)))} "
        "}"
    )


def _lean_field_shape(fs: Mapping[str, Any]) -> str:
    return (
        f"{{ offset := {int(fs['offset'])}, padding := {int(fs['padding'])} }}"
    )


def _lean_type(t: Mapping[str, Any]) -> str:
    k = t["kind_v2"]
    sh = _lean_shape(t["type_shape_v2"])
    if k == "primitive":
        return f"(.primitive {_lean_str(t['subtype'])} {sh})"
    if k == "string":
        return (
            f"(.string {_lean_opt_nat(t.get('maybe_element_count'))} "
            f"{_lean_bool(bool(t.get('nullable', False)))} {sh})"
        )
    if k == "vector":
        return (
            f"(.vector {_lean_type(t['element_type'])} "
            f"{_lean_opt_nat(t.get('maybe_element_count'))} "
            f"{_lean_bool(bool(t.get('nullable', False)))} {sh})"
        )
    if k == "array":
        return f"(.array {_lean_type(t['element_type'])} {int(t['element_count'])} {sh})"
    if k == "identifier":
        return (
            f"(.identifier {_lean_str(t['identifier'])} "
            f"{_lean_bool(bool(t.get('nullable', False)))} {sh})"
        )
    if k == "handle":
        sub = t.get("subtype", "handle")
        ot = int(t.get("obj_type", 0))
        rights = int(t.get("rights", 0x80000000))
        return (
            f"(.handle {_lean_str(sub)} {ot} {rights} "
            f"{_lean_bool(bool(t.get('nullable', False)))} {sh})"
        )
    if k == "endpoint":
        return (
            f"(.endpoint {_lean_str(t['role'])} {_lean_str(t['protocol'])} "
            f"{_lean_bool(bool(t.get('nullable', False)))} {sh})"
        )
    if k == "internal":
        return f"(.internal {_lean_str(t['subtype'])} {sh})"
    raise ValueError(f"unsupported kind_v2: {k}")


def _lean_opt_type(t: Mapping[str, Any] | None) -> str:
    return "none" if t is None else f"(some {_lean_type(t)})"


def _lean_list(items: Sequence[str]) -> str:
    if not items:
        return "[]"
    return "[ " + ", ".join(items) + " ]"


def _underlying_subtype(decl: Mapping[str, Any]) -> str:
    ty = decl["type"]
    return ty if isinstance(ty, str) else str(ty["subtype"])


def _extract_selector_attr(method_doc: Mapping[str, Any]) -> str | None:
    for attr in method_doc.get("maybe_attributes", ()):
        if attr.get("name") == "selector":
            args = attr.get("arguments", ())
            if args:
                return str(args[0]["value"]["value"])
    return None


def _canonical_method_selector(
    default_lib: str, proto_name: str, method_name: str, sel_attr: str | None
) -> str:
    if "/" in proto_name:
        proto_lib, proto_short = proto_name.split("/", 1)
    else:
        proto_lib, proto_short = default_lib, proto_name
    if sel_attr is not None:
        return (
            sel_attr
            if "/" in sel_attr
            else f"{proto_lib}/{proto_short}.{sel_attr}"
        )
    return f"{proto_lib}/{proto_short}.{method_name}"


def _resolve_composed_selector(
    default_lib: str,
    protos_by_name: Mapping[str, Mapping[str, Any]],
    start_proto: Mapping[str, Any],
    method_name: str,
) -> str | None:
    start_name = str(start_proto["name"])
    visited = {start_name}
    queue: list[str] = []
    for comp in start_proto.get("composed_protocols", ()):
        cname = str(comp["name"])
        if cname != start_name and cname not in queue:
            queue.append(cname)
    idx = 0
    while idx < len(queue):
        qname = queue[idx]
        idx += 1
        if qname in visited:
            continue
        visited.add(qname)
        anc = protos_by_name.get(qname)
        if anc is None:
            continue
        for m in anc.get("methods", ()):
            if not m.get("is_composed", False) and m["name"] == method_name:
                return _canonical_method_selector(
                    default_lib,
                    qname,
                    method_name,
                    _extract_selector_attr(m),
                )
        for comp in anc.get("composed_protocols", ()):
            cname = str(comp["name"])
            if cname not in visited and cname not in queue:
                queue.append(cname)
    return None


def _emit_library(
    doc: Mapping[str, Any],
) -> tuple[str, Sequence[tuple[str, str, str]]]:
    selectors = []
    lib_name = str(doc.get("name", ""))
    proto_decls = tuple(doc.get("protocol_declarations", ()))
    protos_by_name = {str(p["name"]): p for p in proto_decls}

    protos = []
    for p in proto_decls:
        disc_name = None
        for a in p.get("maybe_attributes", ()):
            if a.get("name") == "discoverable":
                custom = None
                for arg in a.get("arguments", ()):
                    if arg.get("name") == "name":
                        custom = arg["value"]["value"]
                disc_name = (
                    custom
                    if custom is not None
                    else p["name"].replace("/", ".")
                )
        disc_expr = (
            "none" if disc_name is None else f"(some {_lean_str(disc_name)})"
        )
        methods = []
        for m in p.get("methods", ()):
            sel_attr = _extract_selector_attr(m)
            if not m.get("is_composed", False):
                if sel_attr is not None:
                    selectors.append((p["name"], m["name"], sel_attr))
            else:
                origin_sel = _resolve_composed_selector(
                    lib_name, protos_by_name, p, m["name"]
                )
                if origin_sel is not None:
                    selectors.append((p["name"], m["name"], origin_sel))
                elif sel_attr is not None and "/" in sel_attr:
                    selectors.append((p["name"], m["name"], sel_attr))
            has_req = bool(m.get("has_request", True))
            has_resp = bool(m.get("has_response", False))
            methods.append(
                "{ "
                f"name := {_lean_str(m['name'])}, "
                f"ordinal := {int(m['ordinal'])}, "
                f"strict := {_lean_bool(bool(m.get('strict', True)))}, "
                f"hasRequest := {_lean_bool(has_req)}, "
                f"requestPayload := {_lean_opt_type(m.get('maybe_request_payload'))}, "
                f"hasResponse := {_lean_bool(has_resp)}, "
                f"responsePayload := {_lean_opt_type(m.get('maybe_response_payload'))} "
                "}"
            )
        protos.append(
            "{ "
            f"name := {_lean_str(p['name'])}, "
            f"openness := {_lean_str(p.get('openness', 'closed'))}, "
            f"methods := {_lean_list(methods)}, "
            f"discoverableName := {disc_expr} "
            "}"
        )

    structs = []
    for s in doc.get("struct_declarations", ()):
        mems = [
            "{ "
            f"name := {_lean_str(m['name'])}, "
            f"type := {_lean_type(m['type'])}, "
            f"fieldShape := {_lean_field_shape(m['field_shape_v2'])} "
            "}"
            for m in s.get("members", ())
        ]
        structs.append(
            "{ "
            f"name := {_lean_str(s['name'])}, "
            f"members := {_lean_list(mems)}, "
            f"resource := {_lean_bool(bool(s.get('resource', False)))}, "
            f"isAnonymous := {_lean_bool(bool(s.get('is_anonymous', False)))}, "
            f"shape := {_lean_shape(s['type_shape_v2'])}, "
            f"isEmptySuccessStruct := {_lean_bool(bool(s.get('is_empty_success_struct', False)))} "
            "}"
        )

    tables = []
    for tb in doc.get("table_declarations", ()):
        mems = [
            "{ "
            f"ordinal := {int(m['ordinal'])}, "
            f"name := {_lean_str(m['name'])}, "
            f"type := {_lean_type(m['type'])} "
            "}"
            for m in tb.get("members", ())
            if not m.get("reserved", False) and "type" in m
        ]
        tables.append(
            "{ "
            f"name := {_lean_str(tb['name'])}, "
            f"members := {_lean_list(mems)}, "
            f"strict := {_lean_bool(bool(tb.get('strict', False)))}, "
            f"resource := {_lean_bool(bool(tb.get('resource', False)))}, "
            f"shape := {_lean_shape(tb['type_shape_v2'])} "
            "}"
        )

    unions = []
    for u in doc.get("union_declarations", ()):
        mems = [
            "{ "
            f"ordinal := {int(m['ordinal'])}, "
            f"name := {_lean_str(m['name'])}, "
            f"type := {_lean_type(m['type'])} "
            "}"
            for m in u.get("members", ())
            if not m.get("reserved", False) and "type" in m
        ]
        unions.append(
            "{ "
            f"name := {_lean_str(u['name'])}, "
            f"members := {_lean_list(mems)}, "
            f"strict := {_lean_bool(bool(u.get('strict', True)))}, "
            f"resource := {_lean_bool(bool(u.get('resource', False)))}, "
            f"isResult := {_lean_bool(bool(u.get('is_result', False)))}, "
            f"shape := {_lean_shape(u['type_shape_v2'])} "
            "}"
        )

    enums = []
    for en in doc.get("enum_declarations", ()):
        emems = tuple(
            "{ "
            f"name := {_lean_str(m['name'])}, "
            f"value := {_lean_str(m['value']['value'])} "
            "}"
            for m in en.get("members", ())
        )
        enums.append(
            "{ "
            f"name := {_lean_str(en['name'])}, "
            f"subtype := {_lean_str(_underlying_subtype(en))}, "
            f"strict := {_lean_bool(bool(en.get('strict', True)))}, "
            f"members := {_lean_list(emems)} "
            "}"
        )

    bits = []
    for b in doc.get("bits_declarations", ()):
        mask_raw = b.get("mask", 0)
        mask = int(mask_raw) if isinstance(mask_raw, (int, str)) else 0
        bmems = tuple(
            "{ "
            f"name := {_lean_str(m['name'])}, "
            f"value := {_lean_str(m['value']['value'])} "
            "}"
            for m in b.get("members", ())
        )
        bits.append(
            "{ "
            f"name := {_lean_str(b['name'])}, "
            f"subtype := {_lean_str(_underlying_subtype(b))}, "
            f"strict := {_lean_bool(bool(b.get('strict', True)))}, "
            f"mask := {mask}, "
            f"members := {_lean_list(bmems)} "
            "}"
        )

    consts = []
    for c in doc.get("const_declarations", ()):
        ty_obj = c.get("type", {})
        val_obj = c.get("value", {})
        if (
            ty_obj.get("kind_v2") == "primitive"
            and val_obj.get("kind") == "literal"
        ):
            consts.append(
                "{ "
                f"name := {_lean_str(c['name'])}, "
                f"subtype := {_lean_str(ty_obj['subtype'])}, "
                f"value := {_lean_str(val_obj['value'])} "
                "}"
            )

    lib_deps = []
    for ld in doc.get("library_dependencies", ()):
        decls = []
        for dname, dobj in sorted(ld.get("declarations", {}).items()):
            sh_expr = (
                f"(some {_lean_shape(dobj['type_shape_v2'])})"
                if "type_shape_v2" in dobj
                else "none"
            )
            decls.append(
                "{ "
                f"name := {_lean_str(dname)}, "
                f"kind := {_lean_str(dobj['kind'])}, "
                f"shape := {sh_expr} "
                "}"
            )
        lib_deps.append(
            "{ "
            f"name := {_lean_str(ld['name'])}, "
            f"declarations := {_lean_list(decls)} "
            "}"
        )

    lib_expr = (
        "{\n"
        f"  name := {_lean_str(doc['name'])},\n"
        f"  protocols := {_lean_list(protos)},\n"
        f"  structs := {_lean_list(structs)},\n"
        f"  tables := {_lean_list(tables)},\n"
        f"  unions := {_lean_list(unions)},\n"
        f"  enums := {_lean_list(enums)},\n"
        f"  bits := {_lean_list(bits)},\n"
        f"  consts := {_lean_list(consts)},\n"
        f"  libraryDeps := {_lean_list(lib_deps)}\n"
        "}"
    )
    return lib_expr, tuple(selectors)


def _collect_reachable_decls(
    doc: Mapping[str, Any],
    root_objs: Sequence[Any],
    seed_names: Sequence[str],
) -> frozenset[str]:
    """Compute the transitive closure of named declarations reachable from roots and seeds."""
    by_name = {d["name"]: d for k in _DECL_KINDS for d in doc.get(k, ())}
    visited = set()
    queue = list(seed_names)

    def _enqueue_identifiers(obj: Any):
        if isinstance(obj, Mapping):
            if (
                obj.get("kind_v2") == "identifier"
                and obj["identifier"] not in visited
            ):
                queue.append(obj["identifier"])
            for val in obj.values():
                _enqueue_identifiers(val)
        elif isinstance(obj, Sequence) and not isinstance(
            obj, (str, bytes, bytearray)
        ):
            for val in obj:
                _enqueue_identifiers(val)

    for root in root_objs:
        _enqueue_identifiers(root)
    while queue:
        name = queue.pop()
        if name in visited or name not in by_name:
            continue
        visited.add(name)
        _enqueue_identifiers(by_name[name])
    return frozenset(visited)


def _slice_protocol_closure(
    doc: Mapping[str, Any], proto_name: str, primary_struct: str
) -> dict[str, Any]:
    """Extract the closed transitive slice of a single protocol from a large library."""
    protos = [
        p
        for p in doc.get("protocol_declarations", ())
        if p["name"] == proto_name
    ]
    if not protos:
        raise ValueError(
            f"protocol '{proto_name}' not found in '{doc.get('name')}'"
        )
    vis = _collect_reachable_decls(doc, protos, ())
    out: dict[str, Any] = {
        "name": doc["name"],
        "protocol_declarations": protos,
    }
    for k in _DECL_KINDS:
        kept = [d for d in doc.get(k, ()) if d["name"] in vis]
        if k == "struct_declarations":
            kept.sort(key=lambda d: (0 if d["name"] == primary_struct else 1))
        out[k] = kept
    return out


def _slice_resource_tables_and_unions(
    doc: Mapping[str, Any],
) -> dict[str, Any]:
    """Extract the closed transitive slice of all resource tables and flexible resource unions."""
    seeds = tuple(
        d["name"]
        for d in doc.get("table_declarations", ())
        if d.get("resource")
    ) + tuple(
        d["name"]
        for d in doc.get("union_declarations", ())
        if d.get("resource") and not d.get("strict", True)
    )
    vis = _collect_reachable_decls(doc, (), seeds)
    out: dict[str, Any] = {"name": doc["name"]}
    for k in _DECL_KINDS:
        out[k] = [d for d in doc.get(k, ()) if d["name"] in vis]
    return out


def _slice_recursive_types(
    doc: Mapping[str, Any],
) -> dict[str, Any]:
    """Extract the closed transitive slice of recursive conformance declarations."""
    seeds = tuple(
        d["name"]
        for k in (
            "struct_declarations",
            "table_declarations",
            "union_declarations",
        )
        for d in doc.get(k, ())
        if "Recursive" in d["name"]
    )
    vis = _collect_reachable_decls(doc, (), seeds)
    out: dict[str, Any] = {"name": doc["name"]}
    for k in _DECL_KINDS:
        out[k] = [d for d in doc.get(k, ()) if d["name"] in vis]
    return out


def main() -> int:
    if len(sys.argv) not in (5, 6, 7):
        sys.stderr.write(
            "usage: emit_real_ir_data.py <echo.fidl.json> <fuchsia_examples.fidl.json> "
            "<fuchsia_io.fidl.json> [<conformance.fidl.json> [<fuchsia_unknown.fidl.json>]] "
            "<out.lean>\n"
        )
        return 2
    echo_path, ex_path, io_path = sys.argv[1:4]
    conf_path = sys.argv[4] if len(sys.argv) >= 6 else None
    unk_path = sys.argv[5] if len(sys.argv) == 7 else None
    out_path = pathlib.Path(sys.argv[-1])
    lines = [
        "/-",
        "Auto-generated at Bazel build time from canonical `*.fidl.json` IR inputs",
        "(never checked into git). Cross-checked against `FidlgenCurry.Ir.parse` in",
        "`live_json_test`.",
        "-/",
        "import tools.fidl.fidlgen_curry.ir.Ir",
        "import tools.fidl.fidlgen_curry.verify.LayoutCheck",
        "",
        "namespace FidlgenCurry.Verify.RealIrData",
        "",
        "open FidlgenCurry.Ir",
        "open FidlgenCurry.Verify.LayoutCheck",
        "",
    ]
    for prefix, path in (("echo", echo_path), ("fuchsiaExamples", ex_path)):
        raw = pathlib.Path(path).read_text(encoding="utf-8")
        doc = json.loads(raw)
        lib_expr, sels = _emit_library(doc)
        sel_expr = _lean_list(
            tuple(
                f"({_lean_str(p)}, {_lean_str(m)}, {_lean_str(s)})"
                for p, m, s in sels
            )
        )
        lines.append(f"def {prefix}Ir : IrLibrary :=\n{lib_expr}\n")
        lines.append(f"def {prefix}Selectors : SelectorMap :=\n{sel_expr}\n")
        lines.append(f"def {prefix}JsonText : String :=\n{_lean_str(raw)}\n")

    io_full_raw = pathlib.Path(io_path).read_text(encoding="utf-8")
    io_full_doc = json.loads(io_full_raw)
    io_slice = _slice_protocol_closure(
        io_full_doc, "fuchsia.io/Openable", "fuchsia.io/OpenableOpenRequest"
    )
    io_slice_raw = json.dumps(io_slice, indent=2)
    io_expr, io_sels = _emit_library(io_slice)
    io_sel_expr = _lean_list(
        tuple(
            f"({_lean_str(p)}, {_lean_str(m)}, {_lean_str(s)})"
            for p, m, s in io_sels
        )
    )
    lines.append(f"def fuchsiaIoIr : IrLibrary :=\n{io_expr}\n")
    lines.append(f"def fuchsiaIoSelectors : SelectorMap :=\n{io_sel_expr}\n")
    lines.append(
        f"def fuchsiaIoJsonText : String :=\n{_lean_str(io_slice_raw)}\n"
    )
    lines.append(
        f"def fuchsiaIoFullJsonText : String :=\n{_lean_str(io_full_raw)}\n"
    )
    if unk_path is not None:
        unk_raw = pathlib.Path(unk_path).read_text(encoding="utf-8")
        lines.append(
            f"def fuchsiaUnknownJsonText : String :=\n{_lean_str(unk_raw)}\n"
        )

    if conf_path is not None:
        conf_full_raw = pathlib.Path(conf_path).read_text(encoding="utf-8")
        conf_doc = json.loads(conf_full_raw)
        conf_slice = _slice_resource_tables_and_unions(conf_doc)
        conf_raw = json.dumps(conf_slice)
        conf_expr, conf_sels = _emit_library(conf_slice)
        conf_sel_expr = _lean_list(
            tuple(
                f"({_lean_str(p)}, {_lean_str(m)}, {_lean_str(s)})"
                for p, m, s in conf_sels
            )
        )
        lines.append(
            f"def conformanceResourcesIr : IrLibrary :=\n{conf_expr}\n"
        )
        lines.append(
            f"def conformanceResourcesSelectors : SelectorMap :=\n{conf_sel_expr}\n"
        )
        lines.append(
            f"def conformanceResourcesJsonText : String :=\n{_lean_str(conf_raw)}\n"
        )
        conf_rec_slice = _slice_recursive_types(conf_doc)
        conf_rec_expr, _ = _emit_library(conf_rec_slice)
        lines.append(
            f"def conformanceRecursiveIr : IrLibrary :=\n{conf_rec_expr}\n"
        )
        lines.append(
            f"def conformanceFullJsonText : String :=\n{_lean_str(conf_full_raw)}\n"
        )
    lines.append("end FidlgenCurry.Verify.RealIrData\n")
    out_path.write_text("\n".join(lines), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
