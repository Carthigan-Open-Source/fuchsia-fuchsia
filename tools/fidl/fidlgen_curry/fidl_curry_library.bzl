# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""STUB: Build-time FIDL code and proof generation macros for VX.

Defines the planned Bazel interface for `fidl_curry_schema` and
`fidl_curry_library`. Both macros are placeholders until the operational
`fidlgen_curry` host binary and `lean_binary` rule land in a follow-up CL.
See `//tools/fidl/fidlgen_curry/README.md` for the full pipeline design.
"""

visibility([
    "//examples/...",
    "//sdk/...",
    "//src/...",
    "//tools/fidl/fidlgen_curry/...",
])

def _stub_not_implemented(macro_name, name, _args):
    fail(
        "{}({}): not yet implemented; see //tools/fidl/fidlgen_curry/README.md".format(
            macro_name,
            name,
        ),
    )

def fidl_curry_schema(
        name,
        fidl_json,
        namespace,
        *,
        dep_irs = [],
        protocols = [],
        emit_decoders = False,
        emit_ir_conformance = True,
        visibility = None,
        testonly = False):
    """Generates a declarative Lean `Schema` target (`role = "spec"`) from `fidlc` IR.

    Planned outputs in the enclosing `specs/` package:
    - `:<name>` (`lean_library`): definitions-only `Schema.lean` interpreted by
      `Sdk.Vx.Tcb.Fidl.Schema`.
    - `:<name>_ir_conformance_test` & `:<name>_ir_json_verify_test` (when
      `emit_ir_conformance = True`): kernel-checked `rfl` conformance theorem
      plus independent Python stdlib `json` cross-check against `fidl_json`.
    - `:<name>_decoders` (when `emit_decoders = True`): definitions-only typed
      protocol ADTs and decoders for writing component specifications.

    Args:
      name: Target name and generated output subdirectory (valid Lean module component).
      fidl_json: Label of the compiled `fidlc` `*.fidl.json` IR file.
      namespace: Lean namespace for the generated schema definitions.
      dep_irs: Optional list of dependency `*.fidl.json` labels.
      protocols: Optional subset of protocol names to include.
      emit_decoders: Whether to also emit `:<name>_decoders`.
      emit_ir_conformance: Whether to emit IR-conformance and JSON cross-check tests.
      visibility: Bazel visibility applied to generated library targets.
      testonly: Whether generated targets are testonly.
    """
    _stub_not_implemented(
        "fidl_curry_schema",
        name,
        (
            fidl_json,
            namespace,
            dep_irs,
            protocols,
            emit_decoders,
            emit_ir_conformance,
            visibility,
            testonly,
        ),
    )

def fidl_curry_library(
        name,
        fidl_json,
        namespace,
        *,
        schema = None,
        dep_irs = [],
        protocols = [],
        fidl_crate_name = None,
        facets = ["types", "coding_table"],
        arch = "arm64",
        emit_arm64_proofs = False,
        visibility = None,
        testonly = False):
    """Generates `#![no_std]` Rust FIDL bindings and Lean proofs from `fidlc` IR.

    Planned single-invocation `--out-dir` pipeline outputs:
    - `:<name>_fidl_rs`: compiled `#![no_std]` `#![forbid(unsafe_code)]` Rust
      library built atop `//sdk/vx/vx_fidl` and `//sdk/vx/vx_fidl_wire`.
    - `:<name>_schema`: generated declarative schema (omitted when reusing an
      existing `fidl_curry_schema` target via `schema`).
    - `:<name>_coding_table`, `:<name>_clean_spec`, `:<name>_clean_proof`:
      generated Lean coding-table, arch-neutral spec, and `CleanWP` proof targets.
    - `:<name>_arm64_spec`, `:<name>_arm64_e2e` (when `emit_arm64_proofs = True`):
      AArch64 ABI contracts and end-to-end binary proof wrappers.

    Args:
      name: Target name prefix and generated output subdirectory.
      fidl_json: Label of the compiled `fidlc` `*.fidl.json` IR file.
      namespace: Lean namespace for the generated schema/proof modules.
      schema: Optional label of an existing `fidl_curry_schema` target to reuse.
      dep_irs: Optional list of dependency `*.fidl.json` labels.
      protocols: Optional subset of protocol names to include.
      fidl_crate_name: Optional Rust crate name override for `:<name>_fidl_rs`.
      facets: Rust facets to emit (`types`, `coding_table`, `server`,
        `sync_client`, `async_client`, `persist`).
      arch: Target architecture (`arm64`, `x86_64`, or `riscv64`).
      emit_arm64_proofs: Whether to emit AArch64 ABI contracts and E2E proofs.
      visibility: Bazel visibility applied to generated targets.
      testonly: Whether generated targets are testonly.
    """
    _stub_not_implemented(
        "fidl_curry_library",
        name,
        (
            fidl_json,
            namespace,
            schema,
            dep_irs,
            protocols,
            fidl_crate_name,
            facets,
            arch,
            emit_arm64_proofs,
            visibility,
            testonly,
        ),
    )
