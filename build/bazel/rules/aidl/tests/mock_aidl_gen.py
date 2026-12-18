# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Mock `aidl_gen` binary for testing Bazel AIDL rules and `aidl_wrapper`."""

import argparse
import os
import re
import sys


def main() -> int:
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("-a", action="store_true")
    parser.add_argument("-I", action="append", dest="includes", default=[])
    parser.add_argument("--version", default="")
    parser.add_argument("--hash", default="")
    parser.add_argument("--lang", required=True, choices=["cpp", "ndk", "rust"])
    parser.add_argument("-o", required=True, dest="out_dir")
    parser.add_argument("-h", dest="hdr_dir", default="")
    parser.add_argument("--min_sdk_version", default="")
    parser.add_argument("--stability", default="")
    parser.add_argument("--structured", action="store_true")
    parser.add_argument("input_aidl")
    args = parser.parse_args()

    # Match the most specific include base prefix for input_aidl.
    abs_input = os.path.normpath(args.input_aidl)
    matching_base = None
    for inc in args.includes:
        norm_inc = os.path.normpath(inc)
        if (
            abs_input == norm_inc or abs_input.startswith(norm_inc + os.sep)
        ) and (matching_base is None or len(norm_inc) > len(matching_base)):
            matching_base = norm_inc

    if matching_base is None:
        print(
            f"Input {args.input_aidl} not under any -I dir: {args.includes}",
            file=sys.stderr,
        )
        return 1

    rel_path = os.path.relpath(abs_input, matching_base)
    sub_dir = os.path.dirname(rel_path)
    if sub_dir == ".":
        sub_dir = ""
    stem = os.path.splitext(os.path.basename(rel_path))[0]

    with open(args.input_aidl, encoding="utf-8") as af:
        for line in af:
            m = re.match(r"^\s*import\s+([A-Za-z0-9_.]+)\s*;\s*$", line)
            if not m:
                continue
            import_rel = m.group(1).replace(".", os.sep) + ".aidl"
            if not any(
                os.path.isfile(os.path.join(inc, import_rel))
                for inc in args.includes
            ):
                print(
                    f"Missing import {import_rel} for {args.input_aidl} in -I dirs: {args.includes}",
                    file=sys.stderr,
                )
                return 1

    os.makedirs(args.out_dir, exist_ok=True)
    if args.a:
        depfile_path = os.path.join(args.out_dir, f"{stem}.d")
        with open(depfile_path, "w") as df:
            df.write(f"# mock depfile for {args.input_aidl}\n")

    if args.lang in ("cpp", "ndk"):
        hdr_sub = (
            os.path.join(args.hdr_dir, "aidl", sub_dir)
            if args.lang == "ndk"
            else os.path.join(args.hdr_dir, sub_dir)
        )
        src_sub = os.path.join(args.out_dir, sub_dir)
        os.makedirs(hdr_sub, exist_ok=True)
        os.makedirs(src_sub, exist_ok=True)

        if len(stem) >= 2 and stem[0] == "I" and stem[1].isupper():
            service = stem[1:]
            base_name = f"I{service}"
            extra_headers = [f"Bn{service}.h", f"Bp{service}.h"]
        else:
            base_name = stem
            extra_headers = [f"Bn{stem}.h", f"Bp{stem}.h"]

        ns_parts = (["aidl"] if args.lang == "ndk" else []) + (
            sub_dir.split(os.sep) if sub_dir else []
        )
        ns_open = "\n".join(f"namespace {p} {{" for p in ns_parts)
        ns_close = "\n".join(
            f"}}  // namespace {p}" for p in reversed(ns_parts)
        )

        is_interface = len(stem) >= 2 and stem[0] == "I" and stem[1].isupper()
        emit_versioned_cpp_stub = (
            args.lang == "cpp" and bool(args.version) and is_interface
        )
        interface_decl = ""
        if emit_versioned_cpp_stub:
            interface_decl = (
                f"class {base_name} {{\n"
                f" public:\n"
                f"  virtual ~{base_name}() = default;\n"
                f"  virtual int getInterfaceVersion() = 0;\n"
                f"  virtual const char* getInterfaceHash() = 0;\n"
                f"  virtual void ping() = 0;\n"
                f"}};\n"
            )

        guard = f"AIDL_TEST_{args.lang.upper()}_{stem}_H_"
        main_hdr = os.path.join(hdr_sub, f"{base_name}.h")
        with open(main_hdr, "w") as hf:
            hf.write(
                f"#ifndef {guard}\n"
                f"#define {guard}\n"
                f'#include "build/bazel/rules/aidl/tests/stub_binder.h"\n'
                f"{ns_open}\n"
                f'constexpr const char* k{base_name}Version = "{args.version}";\n'
                f'constexpr const char* k{base_name}Hash = "{args.hash}";\n'
                f'constexpr const char* k{base_name}Stability = "{args.stability}";\n'
                f"constexpr bool k{base_name}Structured = {'true' if args.structured else 'false'};\n"
                f"int {base_name}Marker();\n"
                f"{interface_decl}"
                f"{ns_close}\n"
                f"#endif\n"
            )
        inc_path = (
            f"aidl/{sub_dir}/{base_name}.h"
            if args.lang == "ndk" and sub_dir
            else (
                f"aidl/{base_name}.h"
                if args.lang == "ndk"
                else (
                    f"{sub_dir}/{base_name}.h" if sub_dir else f"{base_name}.h"
                )
            )
        )
        for extra_h in extra_headers:
            with open(os.path.join(hdr_sub, extra_h), "w") as ehf:
                if emit_versioned_cpp_stub and extra_h.startswith("Bn"):
                    bn_name = extra_h[:-2]
                    bn_guard = f"AIDL_TEST_{args.lang.upper()}_{bn_name}_H_"
                    # Match real aidl_gen output: version/hash methods omit `override`,
                    # triggering -Winconsistent-missing-override without android_config.
                    ehf.write(
                        f"#ifndef {bn_guard}\n"
                        f"#define {bn_guard}\n"
                        f"#include <{inc_path}>\n"
                        f"{ns_open}\n"
                        f"class {bn_name} : public {base_name} {{\n"
                        f" public:\n"
                        f"  int getInterfaceVersion();\n"
                        f"  const char* getInterfaceHash();\n"
                        f"  void ping() override;\n"
                        f"}};\n"
                        f"{ns_close}\n"
                        f"#endif\n"
                    )
                else:
                    ehf.write(f"// Mock {extra_h}\n")

        main_src = os.path.join(src_sub, f"{base_name}.cpp")
        bn_inc = ""
        if emit_versioned_cpp_stub:
            bn_path = (
                f"{sub_dir}/{extra_headers[0]}" if sub_dir else extra_headers[0]
            )
            bn_inc = f"#include <{bn_path}>\n"
        with open(main_src, "w") as sf:
            sf.write(
                f"#include <{inc_path}>\n"
                f"{bn_inc}"
                f"{ns_open}\n"
                f"int {base_name}Marker() {{ return 42; }}\n"
                f"{ns_close}\n"
            )
    else:
        rust_sub = os.path.join(args.out_dir, sub_dir)
        os.makedirs(rust_sub, exist_ok=True)
        rust_out = os.path.join(rust_sub, f"{stem}.rs")
        with open(rust_out, "w") as rf:
            rf.write(
                f'pub const VERSION: &str = "{args.version}";\n'
                f'pub const HASH: &str = "{args.hash}";\n'
                f'pub const STABILITY: &str = "{args.stability}";\n'
                f"pub const STRUCTURED: bool = {'true' if args.structured else 'false'};\n"
                f"pub mod mangled {{\n"
                f"  pub use super::{stem}_marker;\n"
                f"}}\n"
                f"pub fn {stem}_marker() -> i32 {{ 42 }}\n"
            )

    return 0


if __name__ == "__main__":
    sys.exit(main())
