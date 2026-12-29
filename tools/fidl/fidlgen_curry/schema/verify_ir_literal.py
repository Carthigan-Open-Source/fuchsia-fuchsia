#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Independent Python stdlib `json` verifier for generated `IrConformance.lean` literals.

Closes the JSON-parser trust seam between raw vendored `*.fidl.json` IR files
and the Lean 4 `Sdk.Vx.Tcb.Fidl.Ir.IrLibraryDecl` literal embedded in build-time
generated `IrConformance.lean` modules:

1. Independently parses the raw `*.fidl.json` (+ any `--dep-ir` JSON files) with
   Python's standard `json` module (fail-closed on missing/invalid keys -- zero
   silent defaults).
2. Independently computes optional `--protocols` filtering and transitive external
   dependency closure.
3. Independently renders the exact expected `def irProto_* : IrProtocolDecl` and
   `def irLibrary : IrLibraryDecl` Lean definitions.
4. Asserts exact byte-for-byte equality against the definitions emitted in
   `IrConformance.lean`, and verifies `theorem library_matches_ir` and
   `theorem ir_conformance_ok` are present.
"""

import argparse
import difflib
import json
import os
import pathlib
import re
import sys
import types
from collections.abc import Mapping, Sequence
from typing import Any

_PRIM_SIZES = types.MappingProxyType(
    {
        "bool": 1,
        "int8": 1,
        "uint8": 1,
        "int16": 2,
        "uint16": 2,
        "int32": 4,
        "uint32": 4,
        "int64": 8,
        "uint64": 8,
        "float32": 4,
        "float64": 8,
    }
)

_OPENNESS_VALUES = frozenset({"closed", "ajar", "open"})
_UNSIGNED_INT_SUBTYPES = frozenset({"uint8", "uint16", "uint32", "uint64"})
_SIGNED_INT_SUBTYPES = frozenset({"int8", "int16", "int32", "int64"})

_LEAN_KEYWORDS = frozenset(
    {
        "BitVec",
        "Bool",
        "Byte",
        "Detail",
        "Except",
        "List",
        "Nat",
        "Option",
        "Prop",
        "Sort",
        "Type",
        "Unit",
        "abbrev",
        "at",
        "attribute",
        "axiom",
        "begin",
        "builtin_initialize",
        "by",
        "calc",
        "catch",
        "class",
        "coinductive",
        "declare_syntax_cat",
        "decreasing_by",
        "def",
        "deriving",
        "do",
        "elab",
        "elab_rules",
        "else",
        "end",
        "example",
        "export",
        "extending",
        "extends",
        "false",
        "finally",
        "for",
        "from",
        "fun",
        "have",
        "hide",
        "hiding",
        "if",
        "import",
        "in",
        "include",
        "inductive",
        "infix",
        "infixl",
        "infixr",
        "initialize",
        "instance",
        "let",
        "let_fun",
        "let_rec",
        "local",
        "macro",
        "macro_rules",
        "match",
        "meta",
        "mk",
        "mut",
        "mutual",
        "namespace",
        "nofun",
        "nomatch",
        "noncomputable",
        "notation",
        "omit",
        "opaque",
        "open",
        "partial",
        "postfix",
        "prefix",
        "private",
        "protected",
        "protocols",
        "rec",
        "register_simp_attr",
        "renaming",
        "repeat",
        "return",
        "scoped",
        "section",
        "set_option",
        "show",
        "structure",
        "suffices",
        "syntax",
        "termination_by",
        "then",
        "theorem",
        "true",
        "try",
        "types",
        "unless",
        "unsafe",
        "universe",
        "universes",
        "variable",
        "variables",
        "where",
        "with",
    }
)


def _resolve_runfile(path: pathlib.Path) -> pathlib.Path:
    if path.is_file():
        return path
    runfiles_dir = os.environ.get("RUNFILES_DIR")
    if runfiles_dir is not None and runfiles_dir:
        cand = pathlib.Path(runfiles_dir) / "_main" / path
        if cand.is_file():
            return cand
    return path


def _require_field(obj: Mapping[str, Any], key: str, ctx: str) -> Any:
    if key not in obj or obj[key] is None:
        raise ValueError(f"{ctx}: missing mandatory JSON field '{key}'")
    return obj[key]


def _require_str(obj: Mapping[str, Any], key: str, ctx: str) -> str:
    val = _require_field(obj, key, ctx)
    if not isinstance(val, str):
        raise ValueError(
            f"{ctx}: field '{key}' is not a string (got {type(val).__name__})"
        )
    return val


def _require_nat(obj: Mapping[str, Any], key: str, ctx: str) -> int:
    val = _require_field(obj, key, ctx)
    if isinstance(val, bool) or not isinstance(val, int) or val < 0:
        raise ValueError(
            f"{ctx}: field '{key}' is not a natural number (got {val!r})"
        )
    return val


def _opt_nat(obj: Mapping[str, Any], key: str, ctx: str) -> int | None:
    val = obj.get(key)
    if val is None:
        return None
    if isinstance(val, bool) or not isinstance(val, int) or val < 0:
        raise ValueError(
            f"{ctx}: field '{key}' is not a natural number (got {val!r})"
        )
    return val


def _require_bool(obj: Mapping[str, Any], key: str, ctx: str) -> bool:
    val = _require_field(obj, key, ctx)
    if not isinstance(val, bool):
        raise ValueError(f"{ctx}: field '{key}' is not a boolean (got {val!r})")
    return val


def _bool_default(
    obj: Mapping[str, Any], key: str, default: bool, ctx: str
) -> bool:
    val = obj.get(key)
    if val is None:
        return default
    if not isinstance(val, bool):
        raise ValueError(f"{ctx}: field '{key}' is not a boolean (got {val!r})")
    return val


def _list_default(obj: Mapping[str, Any], key: str, ctx: str) -> Sequence[Any]:
    val = obj.get(key)
    if val is None:
        return ()
    if not isinstance(val, list):
        raise ValueError(f"{ctx}: field '{key}' is not a list")
    return tuple(val)


def _lean_hex(n: int) -> str:
    return "0x" + format(n, "x")


def _lean_bool(b: bool) -> str:
    return "true" if b else "false"


def _lean_opt_nat(v: int | None) -> str:
    return "none" if v is None else f"(some {v})"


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


def _lean_bv(width: int, n: int) -> str:
    return f"{_lean_hex(n)}#{width}"


def _short_name(qualified: str) -> str:
    return qualified.split("/")[-1]


def _lean_ident(s: str) -> str:
    cleaned = "".join(c if (c.isalnum() or c == "_") else "_" for c in s)
    starts_ok = bool(cleaned) and (cleaned[0].isalpha() or cleaned[0] == "_")
    if not starts_ok or cleaned in _LEAN_KEYWORDS:
        return "\u00ab" + cleaned + "\u00bb"
    return cleaned


def _nl(ind: int | None) -> str:
    if ind is None:
        return " "
    return "\n" + ("  " * ind)


def _list_lit(ind: int | None, items: Sequence[str]) -> str:
    if not items:
        return "[]"
    deeper = None if ind is None else ind + 1
    return "[" + _nl(deeper) + ("," + _nl(deeper)).join(items) + _nl(ind) + "]"


def _parse_underlying_subtype(obj: Mapping[str, Any], ctx: str) -> str:
    ty = _require_field(obj, "type", ctx)
    if isinstance(ty, str):
        sub = ty
    elif isinstance(ty, Mapping):
        sub = _require_str(ty, "subtype", f"{ctx}.type")
    else:
        raise ValueError(f"{ctx}: invalid underlying type {ty!r}")
    if sub not in _PRIM_SIZES:
        raise ValueError(f"{ctx}: unsupported primitive subtype '{sub}'")
    return sub


def _parse_enum_raw(subtype: str, raw_str: str, ctx: str) -> int:
    if subtype not in _PRIM_SIZES:
        raise ValueError(f"{ctx}: unsupported primitive subtype '{subtype}'")
    bits = 8 * _PRIM_SIZES[subtype]
    modulus = 1 << bits
    if subtype in _UNSIGNED_INT_SUBTYPES:
        if raw_str.startswith("-") or not raw_str.isdigit():
            raise ValueError(
                f"{ctx}: invalid unsigned enum literal '{raw_str}' for '{subtype}'"
            )
        val = int(raw_str, 10)
        if val >= modulus:
            raise ValueError(
                f"{ctx}: unsigned enum literal '{raw_str}' out of {bits}-bit range"
            )
        return val
    if subtype in _SIGNED_INT_SUBTYPES:
        half = 1 << (bits - 1)
        if raw_str.startswith("-"):
            mag_str = raw_str[1:]
            if not mag_str.isdigit():
                raise ValueError(
                    f"{ctx}: invalid negative enum literal '{raw_str}'"
                )
            mag = int(mag_str, 10)
            if mag < 1 or mag > half:
                raise ValueError(
                    f"{ctx}: signed enum literal '{raw_str}' out of {bits}-bit range"
                )
            return modulus - mag
        if not raw_str.isdigit():
            raise ValueError(f"{ctx}: invalid enum literal '{raw_str}'")
        val = int(raw_str, 10)
        if val >= half:
            raise ValueError(
                f"{ctx}: signed enum literal '{raw_str}' out of {bits}-bit range"
            )
        return val
    raise ValueError(
        f"{ctx}: non-integer primitive subtype '{subtype}' is invalid for enum"
    )


def _parse_bits_raw(subtype: str, raw_str: str, ctx: str) -> int:
    if subtype not in _UNSIGNED_INT_SUBTYPES:
        raise ValueError(
            f"{ctx}: bits subtype '{subtype}' must be an unsigned integer"
        )
    bits = 8 * _PRIM_SIZES[subtype]
    modulus = 1 << bits
    if raw_str.startswith("-") or not raw_str.isdigit():
        raise ValueError(
            f"{ctx}: invalid unsigned bits literal '{raw_str}' for '{subtype}'"
        )
    val = int(raw_str, 10)
    if val >= modulus:
        raise ValueError(
            f"{ctx}: bits literal '{raw_str}' out of {bits}-bit range"
        )
    return val


def _parse_ir_type(obj: Mapping[str, Any], ctx: str) -> Mapping[str, Any]:
    kind = _require_str(obj, "kind_v2", ctx)
    if kind == "primitive":
        sub = _require_str(obj, "subtype", ctx)
        if sub not in _PRIM_SIZES:
            raise ValueError(f"{ctx}: unsupported primitive subtype '{sub}'")
        return {"kind": "prim", "subtype": sub}
    if kind == "string":
        return {
            "kind": "string",
            "maxLen": _opt_nat(obj, "maybe_element_count", ctx),
            "nullable": _bool_default(obj, "nullable", False, ctx),
        }
    if kind == "vector":
        elem = _parse_ir_type(
            _require_field(obj, "element_type", ctx), f"{ctx}.element_type"
        )
        return {
            "kind": "vector",
            "elem": elem,
            "maxLen": _opt_nat(obj, "maybe_element_count", ctx),
            "nullable": _bool_default(obj, "nullable", False, ctx),
        }
    if kind == "array":
        elem = _parse_ir_type(
            _require_field(obj, "element_type", ctx), f"{ctx}.element_type"
        )
        return {
            "kind": "array",
            "elem": elem,
            "count": _require_nat(obj, "element_count", ctx),
        }
    if kind == "identifier":
        return {
            "kind": "identifier",
            "name": _require_str(obj, "identifier", ctx),
            "nullable": _bool_default(obj, "nullable", False, ctx),
        }
    if kind == "handle":
        _require_str(obj, "subtype", ctx)
        obj_type = _require_nat(obj, "obj_type", ctx)
        rights = _require_nat(obj, "rights", ctx)
        if obj_type >= (1 << 32) or rights >= (1 << 32):
            raise ValueError(
                f"{ctx}: handle obj_type/rights exceeds 32-bit unsigned range"
            )
        return {
            "kind": "handle",
            "objType": obj_type,
            "rights": rights,
            "nullable": _bool_default(obj, "nullable", False, ctx),
        }
    if kind == "endpoint":
        raw_tr = obj.get("protocol_transport")
        if raw_tr is None:
            tr = "Channel"
        elif isinstance(raw_tr, str):
            tr = raw_tr
        else:
            raise ValueError(
                f"{ctx}: field 'protocol_transport' is not a string"
            )
        return {
            "kind": "endpoint",
            "role": _require_str(obj, "role", ctx),
            "protocol": _require_str(obj, "protocol", ctx),
            "nullable": _bool_default(obj, "nullable", False, ctx),
            "protocolTransport": tr,
        }
    if kind == "internal":
        return {
            "kind": "internal",
            "subtype": _require_str(obj, "subtype", ctx),
        }
    raise ValueError(f"{ctx}: unsupported kind_v2 '{kind}'")


def _parse_library(
    raw: Mapping[str, Any],
    path: pathlib.Path,
    deps: Sequence[Mapping[str, Any]],
) -> Mapping[str, Any]:
    lib_name = _require_str(raw, "name", str(path))
    structs = []
    for s in _list_default(raw, "struct_declarations", lib_name):
        sname = _require_str(s, "name", f"{lib_name}.struct")
        shape = _require_field(s, "type_shape_v2", f"struct '{sname}'")
        members = []
        for m in _list_default(s, "members", f"struct '{sname}'"):
            mname = _require_str(m, "name", f"struct '{sname}'.member")
            fshape = _require_field(m, "field_shape_v2", f"{sname}.{mname}")
            members.append(
                {
                    "name": mname,
                    "ty": _parse_ir_type(
                        _require_field(m, "type", f"{sname}.{mname}"),
                        f"{sname}.{mname}",
                    ),
                    "offset": _require_nat(
                        fshape, "offset", f"{sname}.{mname}.field_shape_v2"
                    ),
                }
            )
        structs.append(
            {
                "name": sname,
                "size": _require_nat(
                    shape, "inline_size", f"struct '{sname}'.type_shape_v2"
                ),
                "members": tuple(members),
                "isResource": _require_bool(s, "resource", f"struct '{sname}'"),
            }
        )

    tables = []
    for t in _list_default(raw, "table_declarations", lib_name):
        tname = _require_str(t, "name", f"{lib_name}.table")
        members = []
        for m in _list_default(t, "members", f"table '{tname}'"):
            if _bool_default(m, "reserved", False, f"table '{tname}'.member"):
                continue
            ty_raw = _require_field(m, "type", f"table '{tname}'.member")
            if not isinstance(ty_raw, Mapping):
                raise ValueError(
                    f"table '{tname}'.member: field 'type' is not an object"
                )
            mname = _require_str(m, "name", f"table '{tname}'.member")
            members.append(
                {
                    "ordinal": _require_nat(m, "ordinal", f"{tname}.{mname}"),
                    "name": mname,
                    "ty": _parse_ir_type(ty_raw, f"{tname}.{mname}"),
                }
            )
        tables.append(
            {
                "name": tname,
                "members": tuple(members),
                "isResource": _require_bool(t, "resource", f"table '{tname}'"),
            }
        )

    unions = []
    for u in _list_default(raw, "union_declarations", lib_name):
        uname = _require_str(u, "name", f"{lib_name}.union")
        members = []
        for m in _list_default(u, "members", f"union '{uname}'"):
            if _bool_default(m, "reserved", False, f"union '{uname}'.member"):
                continue
            ty_raw = _require_field(m, "type", f"union '{uname}'.member")
            if not isinstance(ty_raw, Mapping):
                raise ValueError(
                    f"union '{uname}'.member: field 'type' is not an object"
                )
            mname = _require_str(m, "name", f"union '{uname}'.member")
            uord = _require_nat(m, "ordinal", f"{uname}.{mname}")
            if uord >= (1 << 64):
                raise ValueError(
                    f"{uname}.{mname}: union ordinal {uord} exceeds 64-bit unsigned range"
                )
            members.append(
                {
                    "ordinal": uord,
                    "name": mname,
                    "ty": _parse_ir_type(ty_raw, f"{uname}.{mname}"),
                }
            )
        unions.append(
            {
                "name": uname,
                "members": tuple(members),
                "strict": _require_bool(u, "strict", f"union '{uname}'"),
                "isResource": _require_bool(u, "resource", f"union '{uname}'"),
            }
        )

    enums = []
    for e in _list_default(raw, "enum_declarations", lib_name):
        ename = _require_str(e, "name", f"{lib_name}.enum")
        sub = _parse_underlying_subtype(e, f"enum '{ename}'")
        strict = _require_bool(e, "strict", f"enum '{ename}'")
        members = []
        for m in _list_default(e, "members", f"enum '{ename}'"):
            mname = _require_str(m, "name", f"enum '{ename}'.member")
            vobj = _require_field(m, "value", f"{ename}.{mname}")
            vstr = _require_str(vobj, "value", f"{ename}.{mname}.value")
            members.append(
                (mname, _parse_enum_raw(sub, vstr, f"{ename}.{mname}"))
            )
        enums.append(
            {
                "name": ename,
                "subtype": sub,
                "strict": strict,
                "members": tuple(members),
            }
        )

    bits_decls = []
    for b in _list_default(raw, "bits_declarations", lib_name):
        bname = _require_str(b, "name", f"{lib_name}.bits")
        sub = _parse_underlying_subtype(b, f"bits '{bname}'")
        if sub not in _UNSIGNED_INT_SUBTYPES:
            raise ValueError(
                f"bits '{bname}': subtype '{sub}' must be an unsigned integer"
            )
        strict = _require_bool(b, "strict", f"bits '{bname}'")
        raw_mask = _require_field(b, "mask", f"bits '{bname}'")
        if isinstance(raw_mask, bool):
            raise ValueError(f"bits '{bname}': invalid boolean mask")
        if isinstance(raw_mask, int) and raw_mask >= 0:
            mask = raw_mask
        elif isinstance(raw_mask, str) and raw_mask.isdigit():
            mask = int(raw_mask, 10)
        else:
            raise ValueError(f"bits '{bname}': invalid mask {raw_mask!r}")
        max_mask = 1 << (8 * _PRIM_SIZES[sub])
        if mask >= max_mask:
            raise ValueError(
                f"bits '{bname}': mask {mask} out of {8 * _PRIM_SIZES[sub]}-bit range"
            )
        members = []
        for m in _list_default(b, "members", f"bits '{bname}'"):
            mname = _require_str(m, "name", f"bits '{bname}'.member")
            vobj = _require_field(m, "value", f"{bname}.{mname}")
            vstr = _require_str(vobj, "value", f"{bname}.{mname}.value")
            mval = _parse_bits_raw(sub, vstr, f"{bname}.{mname}")
            if (mval & mask) != mval:
                raise ValueError(
                    f"{bname}.{mname}: bits member {mval} is not a subset of mask {mask}"
                )
            members.append((mname, mval))
        bits_decls.append(
            {
                "name": bname,
                "subtype": sub,
                "strict": strict,
                "mask": mask,
                "members": tuple(members),
            }
        )

    protocols = []
    for p in _list_default(raw, "protocol_declarations", lib_name):
        pname = _require_str(p, "name", f"{lib_name}.protocol")
        openness = _require_str(p, "openness", f"protocol '{pname}'")
        if openness not in _OPENNESS_VALUES:
            raise ValueError(
                f"protocol '{pname}': unsupported openness '{openness}'"
            )
        methods = []
        for m in _list_default(p, "methods", f"protocol '{pname}'"):
            mname = _require_str(m, "name", f"protocol '{pname}'.method")
            req_raw = m.get("maybe_request_payload")
            resp_raw = m.get("maybe_response_payload")
            methods.append(
                {
                    "name": mname,
                    "ordinal": _require_nat(m, "ordinal", f"{pname}.{mname}"),
                    "strict": _require_bool(m, "strict", f"{pname}.{mname}"),
                    "hasRequest": _require_bool(
                        m, "has_request", f"{pname}.{mname}"
                    ),
                    "hasResponse": _require_bool(
                        m, "has_response", f"{pname}.{mname}"
                    ),
                    "requestPayload": None
                    if req_raw is None
                    else _parse_ir_type(req_raw, f"{pname}.{mname}.req"),
                    "responsePayload": None
                    if resp_raw is None
                    else _parse_ir_type(resp_raw, f"{pname}.{mname}.resp"),
                }
            )
        raw_proto_tr = p.get("protocol_transport")
        if raw_proto_tr is None:
            proto_transport = "Channel"
        elif isinstance(raw_proto_tr, str):
            proto_transport = raw_proto_tr
        else:
            raise ValueError(
                f"protocol '{pname}': field 'protocol_transport' is not a string"
            )
        for attr in _list_default(p, "maybe_attributes", f"protocol '{pname}'"):
            if (
                _require_str(attr, "name", f"protocol '{pname}'.attr")
                == "transport"
            ):
                for arg in _list_default(
                    attr, "arguments", f"protocol '{pname}'.transport"
                ):
                    vobj = _require_field(
                        arg, "value", f"protocol '{pname}'.transport"
                    )
                    proto_transport = _require_str(
                        vobj, "value", f"protocol '{pname}'.transport"
                    )
        protocols.append(
            {
                "name": pname,
                "openness": openness,
                "protocolTransport": proto_transport,
                "methods": tuple(methods),
            }
        )

    lib_dep_protocols = set()
    for ld in _list_default(raw, "library_dependencies", lib_name):
        decls = ld.get("declarations")
        if isinstance(decls, Mapping):
            for dname, dobj in decls.items():
                if isinstance(dobj, Mapping) and dobj.get("kind") == "protocol":
                    lib_dep_protocols.add(dname)

    return {
        "name": lib_name,
        "protocols": tuple(protocols),
        "structs": tuple(structs),
        "tables": tuple(tables),
        "unions": tuple(unions),
        "enums": tuple(enums),
        "bits": tuple(bits_decls),
        "libDepProtocols": frozenset(lib_dep_protocols),
        "deps": tuple(deps),
    }


def _lookup_local(lib: Mapping[str, Any], name: str) -> tuple[str, Any] | None:
    for kind, key in (
        ("struct", "structs"),
        ("table", "tables"),
        ("union", "unions"),
        ("enum", "enums"),
        ("bits", "bits"),
        ("protocol", "protocols"),
    ):
        for item in lib[key]:
            if item["name"] == name:
                return (kind, item)
    return None


def _lookup(lib: Mapping[str, Any], name: str) -> tuple[str, Any] | None:
    found = _lookup_local(lib, name)
    if found is not None:
        return found
    for dep in lib["deps"]:
        found = _lookup_local(dep, name)
        if found is not None:
            return found
    if name in lib["libDepProtocols"]:
        return ("protocol", {"name": name})
    return None


def _type_decl_refs(
    ty: Mapping[str, Any], include_endpoints: bool
) -> Sequence[str]:
    k = ty["kind"]
    if k == "identifier":
        return (ty["name"],)
    if k in ("vector", "array"):
        return _type_decl_refs(ty["elem"], include_endpoints)
    if k == "endpoint" and include_endpoints:
        return (ty["protocol"],)
    return ()


def _dedup_preserve(items: Sequence[str]) -> Sequence[str]:
    seen = set()
    out = []
    for x in items:
        if x not in seen:
            seen.add(x)
            out.append(x)
    return tuple(out)


def _filter_by_protocols(
    lib: Mapping[str, Any],
    wanted: Sequence[str],
    extra_types: Sequence[str] = (),
) -> Mapping[str, Any]:
    proto_names = {p["name"] for p in lib["protocols"]}
    for pname in wanted:
        if pname not in proto_names:
            raise ValueError(
                f"requested protocol '{pname}' not found in '{lib['name']}'"
            )
    for tname in extra_types:
        found = _lookup_local(lib, tname)
        if found is None or found[0] not in (
            "struct",
            "table",
            "union",
            "enum",
            "bits",
        ):
            raise ValueError(
                f"requested extra type '{tname}' not found in '{lib['name']}'"
            )
    kept_protos = tuple(p for p in lib["protocols"] if p["name"] in wanted)
    seeds = []
    for p in kept_protos:
        for m in p["methods"]:
            if m["requestPayload"] is not None:
                seeds.extend(_type_decl_refs(m["requestPayload"], True))
            if m["responsePayload"] is not None:
                seeds.extend(_type_decl_refs(m["responsePayload"], True))
    seeds.extend(extra_types)
    acc = list(_dedup_preserve(seeds))
    while True:
        step = []
        for n in acc:
            decl = _lookup(lib, n)
            if decl is None:
                continue
            kind, obj = decl
            if kind in ("struct", "table", "union"):
                for mem in obj["members"]:
                    step.extend(_type_decl_refs(mem["ty"], True))
        fresh = [n for n in _dedup_preserve(step) if n not in acc]
        if not fresh:
            break
        acc.extend(fresh)
    reachable = frozenset(acc)
    return dict(lib) | {
        "protocols": kept_protos,
        "structs": tuple(s for s in lib["structs"] if s["name"] in reachable),
        "tables": tuple(t for t in lib["tables"] if t["name"] in reachable),
        "unions": tuple(u for u in lib["unions"] if u["name"] in reachable),
        "enums": tuple(e for e in lib["enums"] if e["name"] in reachable),
        "bits": tuple(b for b in lib["bits"] if b["name"] in reachable),
    }


def _collect_external_deps(
    lib: Mapping[str, Any]
) -> Mapping[str, Sequence[Any]]:
    seed_types = []
    for s in lib["structs"]:
        seed_types.extend(m["ty"] for m in s["members"])
    for t in lib["tables"]:
        seed_types.extend(m["ty"] for m in t["members"])
    for u in lib["unions"]:
        seed_types.extend(m["ty"] for m in u["members"])
    for p in lib["protocols"]:
        for m in p["methods"]:
            if m["requestPayload"] is not None:
                seed_types.append(m["requestPayload"])
            if m["responsePayload"] is not None:
                seed_types.append(m["responsePayload"])

    acc = list(
        _dedup_preserve(
            tuple(r for ty in seed_types for r in _type_decl_refs(ty, False))
        )
    )
    while True:
        step = []
        for n in acc:
            decl = _lookup(lib, n)
            if decl is None:
                continue
            kind, obj = decl
            if kind in ("struct", "table", "union"):
                for mem in obj["members"]:
                    step.extend(_type_decl_refs(mem["ty"], False))
        fresh = [n for n in _dedup_preserve(step) if n not in acc]
        if not fresh:
            break
        acc.extend(fresh)

    dep_structs = []
    dep_tables = []
    dep_unions = []
    dep_enums = []
    dep_bits = []
    external_protocols = []
    for n in acc:
        if _lookup_local(lib, n) is not None:
            continue
        decl = _lookup(lib, n)
        if decl is None:
            continue
        kind, obj = decl
        if kind == "struct":
            dep_structs.append(obj)
        elif kind == "table":
            dep_tables.append(obj)
        elif kind == "union":
            dep_unions.append(obj)
        elif kind == "enum":
            dep_enums.append(obj)
        elif kind == "bits":
            dep_bits.append(obj)
        elif kind == "protocol":
            external_protocols.append(n)
    return {
        "depStructs": tuple(dep_structs),
        "depTables": tuple(dep_tables),
        "depUnions": tuple(dep_unions),
        "depEnums": tuple(dep_enums),
        "depBits": tuple(dep_bits),
        "externalProtocols": tuple(external_protocols),
    }


def _render_ir_type(lib: Mapping[str, Any], ty: Mapping[str, Any]) -> str:
    k = ty["kind"]
    if k == "prim":
        return f"(.prim .{ty['subtype']})"
    if k == "string":
        return f"(.string {_lean_opt_nat(ty['maxLen'])} {_lean_bool(ty['nullable'])})"
    if k == "vector":
        return f"(.vector {_render_ir_type(lib, ty['elem'])} {_lean_opt_nat(ty['maxLen'])} {_lean_bool(ty['nullable'])})"
    if k == "array":
        return f"(.array {_render_ir_type(lib, ty['elem'])} {ty['count']})"
    if k == "identifier":
        return f"(.identifier {_lean_str(ty['name'])} {_lean_bool(ty['nullable'])})"
    if k == "handle":
        return (
            f"(.handle {{ objType := {ty['objType']}#32, "
            f"rights := {_lean_bv(32, ty['rights'])}, "
            f"nullable := {_lean_bool(ty['nullable'])} }})"
        )
    if k == "endpoint":
        raw_tr = ty.get("protocolTransport", "Channel")
        if raw_tr != "Channel":
            tr = raw_tr
        else:
            found_proto = _lookup(lib, ty["protocol"])
            if found_proto is not None and found_proto[0] == "protocol":
                tr = found_proto[1].get("protocolTransport", "Channel")
            else:
                tr = "Channel"
        if tr == "Channel":
            return f"(.endpoint {_lean_str(ty['role'])} {_lean_str(ty['protocol'])} {_lean_bool(ty['nullable'])})"
        return (
            f"(.endpoint {_lean_str(ty['role'])} {_lean_str(ty['protocol'])} "
            f"{_lean_bool(ty['nullable'])} {_lean_str(tr)})"
        )
    if k == "internal":
        return f"(.internal {_lean_str(ty['subtype'])})"
    raise AssertionError(f"unexpected type kind: {k}")


def _render_opt_ir_type(
    lib: Mapping[str, Any], ty: Mapping[str, Any] | None
) -> str:
    return "none" if ty is None else f"(some {_render_ir_type(lib, ty)})"


def _render_struct(lib: Mapping[str, Any], s: Mapping[str, Any]) -> str:
    ms = tuple(
        f"{{ name := {_lean_str(m['name'])}, ty := {_render_ir_type(lib, m['ty'])}, offset := {m['offset']} }}"
        for m in s["members"]
    )
    return (
        f"{{ name := {_lean_str(s['name'])}, size := {s['size']}, "
        f"members := {_list_lit(2, ms)}, isResource := {_lean_bool(s['isResource'])} }}"
    )


def _render_table(lib: Mapping[str, Any], t: Mapping[str, Any]) -> str:
    ms = tuple(
        f"{{ ordinal := {m['ordinal']}, name := {_lean_str(m['name'])}, ty := {_render_ir_type(lib, m['ty'])} }}"
        for m in t["members"]
    )
    return (
        f"{{ name := {_lean_str(t['name'])}, members := {_list_lit(2, ms)}, "
        f"isResource := {_lean_bool(t['isResource'])} }}"
    )


def _render_union(lib: Mapping[str, Any], u: Mapping[str, Any]) -> str:
    ms = tuple(
        f"{{ ordinal := {m['ordinal']}#64, name := {_lean_str(m['name'])}, ty := {_render_ir_type(lib, m['ty'])} }}"
        for m in u["members"]
    )
    return (
        f"{{ name := {_lean_str(u['name'])}, members := {_list_lit(2, ms)}, "
        f"strict := {_lean_bool(u['strict'])}, isResource := {_lean_bool(u['isResource'])} }}"
    )


def _render_enum(e: Mapping[str, Any]) -> str:
    ms = tuple(f"({_lean_str(mn)}, {mv})" for mn, mv in e["members"])
    return (
        f"{{ name := {_lean_str(e['name'])}, subtype := .{e['subtype']}, "
        f"strict := {_lean_bool(e['strict'])}, members := [{', '.join(ms)}] }}"
    )


def _render_bits(b: Mapping[str, Any]) -> str:
    ms = tuple(f"({_lean_str(mn)}, {mv})" for mn, mv in b["members"])
    return (
        f"{{ name := {_lean_str(b['name'])}, subtype := .{b['subtype']}, "
        f"strict := {_lean_bool(b['strict'])}, mask := {_lean_hex(b['mask'])}, "
        f"members := [{', '.join(ms)}] }}"
    )


def _render_method(lib: Mapping[str, Any], m: Mapping[str, Any]) -> str:
    return (
        "{\n"
        f"    name := {_lean_str(m['name'])}\n"
        f"    ordinal := {_lean_bv(64, m['ordinal'])}\n"
        f"    strict := {_lean_bool(m['strict'])}\n"
        f"    hasRequest := {_lean_bool(m['hasRequest'])}\n"
        f"    hasResponse := {_lean_bool(m['hasResponse'])}\n"
        f"    requestPayload := {_render_opt_ir_type(lib, m['requestPayload'])}\n"
        f"    responsePayload := {_render_opt_ir_type(lib, m['responsePayload'])}\n"
        "  }"
    )


def _render_proto_body(lib: Mapping[str, Any], p: Mapping[str, Any]) -> str:
    ms = tuple(_render_method(lib, m) for m in p["methods"])
    tr = p.get("protocolTransport", "Channel")
    tr_line = (
        "" if tr == "Channel" else f"  protocolTransport := {_lean_str(tr)}\n"
    )
    return (
        "{\n"
        f"  name := {_lean_str(p['name'])}\n"
        f"  openness := .{p['openness']}\n"
        + tr_line
        + f"  methods := {_list_lit(1, ms)}\n"
        "}"
    )


def _render_expected_ir_section(lib: Mapping[str, Any]) -> str:
    ext = _collect_external_deps(lib)
    proto_defs = tuple(
        f"/-- Parsed FIDL JSON IR declaration for protocol `{p['name']}`. -/\n"
        f"def {_lean_ident('irProto_' + _short_name(p['name']))} : IrProtocolDecl :=\n"
        f"  {_render_proto_body(lib, p)}\n"
        for p in lib["protocols"]
    )
    fields = [f"  name := {_lean_str(lib['name'])}"]

    def add_opt(label: str, items: Sequence[str]):
        if items:
            fields.append(f"  {label} := {_list_lit(1, items)}")

    add_opt(
        "protocols",
        tuple(
            _lean_ident("irProto_" + _short_name(p["name"]))
            for p in lib["protocols"]
        ),
    )
    add_opt("structs", tuple(_render_struct(lib, s) for s in lib["structs"]))
    add_opt("tables", tuple(_render_table(lib, t) for t in lib["tables"]))
    add_opt("unions", tuple(_render_union(lib, u) for u in lib["unions"]))
    add_opt("enums", tuple(_render_enum(e) for e in lib["enums"]))
    add_opt("bits", tuple(_render_bits(b) for b in lib["bits"]))
    add_opt(
        "depStructs",
        tuple(_render_struct(lib, s) for s in ext["depStructs"]),
    )
    add_opt(
        "depTables",
        tuple(_render_table(lib, t) for t in ext["depTables"]),
    )
    add_opt(
        "depUnions",
        tuple(_render_union(lib, u) for u in ext["depUnions"]),
    )
    add_opt("depEnums", tuple(_render_enum(e) for e in ext["depEnums"]))
    add_opt("depBits", tuple(_render_bits(b) for b in ext["depBits"]))
    add_opt(
        "externalProtocols",
        tuple(_lean_str(n) for n in ext["externalProtocols"]),
    )

    ir_lib_def = (
        f"/-- Parsed FIDL JSON IR library declaration for `{lib['name']}`. -/\n"
        "def irLibrary : IrLibraryDecl := {\n" + "\n".join(fields) + "\n}\n"
    )
    prefix = ("\n".join(proto_defs) + "\n") if proto_defs else ""
    return prefix + ir_lib_def


def _extract_emitted_ir_section(lean_text: str) -> str:
    start_marker = "open Sdk.Vx.Tcb.Fidl.Ir\n\n"
    start = lean_text.find(start_marker)
    if start < 0:
        raise ValueError(
            "IrConformance.lean missing `open Sdk.Vx.Tcb.Fidl.Ir` header"
        )
    body = lean_text[start + len(start_marker) :]
    end_markers = (
        "\n/-! ### IR Conformance Proof Helpers -/\n",
        "\n/-- All generated protocols, named types, and recursive `typeEnv`",
    )
    hits = [idx for marker in end_markers if (idx := body.find(marker)) >= 0]
    if not hits:
        raise ValueError(
            "IrConformance.lean missing `library_matches_ir` section delimiter"
        )
    return body[: min(hits)]


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Independently verify generated IrConformance.lean `irLibrary` against raw *.fidl.json."
    )
    parser.add_argument(
        "--ir",
        required=True,
        type=pathlib.Path,
        help="Raw fidlc *.fidl.json IR path",
    )
    parser.add_argument(
        "--dep-ir",
        action="append",
        default=[],
        type=pathlib.Path,
        help="Dependency *.fidl.json IR path (repeatable)",
    )
    parser.add_argument(
        "--protocols",
        default="",
        help="Optional comma-separated protocol filter matching fidlgen_curry --protocols",
    )
    parser.add_argument(
        "--extra-types",
        action="append",
        default=[],
        help="Optional comma-separated extra local type filter matching fidlgen_curry --extra-types (repeatable; may be used without --protocols)",
    )
    parser.add_argument(
        "--ir-conformance",
        required=True,
        type=pathlib.Path,
        help="Generated IrConformance.lean file to verify",
    )
    parser.add_argument(
        "--namespace",
        required=True,
        help="Expected Lean schema namespace (e.g. FidlGen.Fuchsia.Io)",
    )
    parsed_args = parser.parse_args(argv)
    ir_path = _resolve_runfile(parsed_args.ir)
    dep_ir_paths = tuple(_resolve_runfile(p) for p in parsed_args.dep_ir)
    ir_conformance_path = _resolve_runfile(parsed_args.ir_conformance)

    parsed_deps = tuple(
        _parse_library(json.loads(p.read_text(encoding="utf-8")), p, ())
        for p in dep_ir_paths
    )
    raw = json.loads(ir_path.read_text(encoding="utf-8"))
    parsed_lib = _parse_library(raw, ir_path, parsed_deps)

    wanted = tuple(
        stripped
        for tok in parsed_args.protocols.split(",")
        if (stripped := tok.strip())
    )
    extra_types_list: list[str] = []
    for raw_arg in parsed_args.extra_types:
        for tok in raw_arg.split(","):
            stripped = tok.strip()
            if not stripped:
                parser.error(
                    "--extra-types must not contain empty or whitespace-only entries"
                )
            extra_types_list.append(stripped)
    extra_types = tuple(extra_types_list)
    if wanted or extra_types:
        lib = _filter_by_protocols(parsed_lib, wanted, extra_types)
    else:
        lib = parsed_lib

    expected_section = _render_expected_ir_section(lib)
    lean_text = ir_conformance_path.read_text(encoding="utf-8")
    actual_section = _extract_emitted_ir_section(lean_text)

    if actual_section != expected_section:
        diff = "".join(
            difflib.unified_diff(
                expected_section.splitlines(keepends=True),
                actual_section.splitlines(keepends=True),
                fromfile=f"expected_from_raw_json({ir_path.name})",
                tofile=str(ir_conformance_path),
            )
        )
        print(
            "FAIL: IrConformance.lean `irLibrary` literal disagrees with raw *.fidl.json:\n"
            + diff,
            file=sys.stderr,
        )
        return 1

    required_needles = (
        f"namespace {parsed_args.namespace}.IrConformance",
        "theorem library_matches_ir :",
        "theorem ir_conformance_ok :",
    )
    for needle in required_needles:
        if needle not in lean_text:
            print(
                f"FAIL: {ir_conformance_path} missing required declaration `{needle}`",
                file=sys.stderr,
            )
            return 1

    ns_esc = re.escape(parsed_args.namespace)
    lib_stmt_pattern = re.compile(
        rf"theorem library_matches_ir :\n"
        rf"    FidlLibraryMatchesIr irLibrary {ns_esc}\.protocols {ns_esc}\.types "
        rf"(?:\[\]|{ns_esc}\.typeEnv) :="
    )
    if lib_stmt_pattern.search(lean_text) is None:
        print(
            f"FAIL: {ir_conformance_path} missing fuel-free 4-argument "
            f"`FidlLibraryMatchesIr irLibrary {parsed_args.namespace}.protocols "
            f"{parsed_args.namespace}.types ([]|{parsed_args.namespace}.typeEnv)` statement",
            file=sys.stderr,
        )
        return 1

    print(
        f"PASS: verified exact raw-JSON parity for `{lib['name']}` "
        f"({len(lib['protocols'])} protocols, {len(lib['structs'])} structs, "
        f"{len(lib['tables'])} tables, {len(lib['unions'])} unions)."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
