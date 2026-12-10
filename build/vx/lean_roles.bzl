# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Trust-role inference and dependency lattice validation for VX Lean 4 rules.

Enforces the 4-role trust lattice `trusted <- spec <- proof <- test` (where
arrows point from dependency to dependent, so `test` may depend on `proof`,
`spec`, and `trusted`, while `trusted` may only depend on `trusted`):

- `trusted`: packages under `//sdk/vx/tcb/` without a `specs/`, `proofs/`, or
  `tests/` path segment, or explicit `role = "trusted"` targets on allowlisted
  Linux-free architectural source prefixes in `//third_party/arm64-semantics`.
- `spec`: packages inside a `specs/` segment under `//sdk/`, `//src/`,
  `//examples/`, or `//build/vx/tests/`.
- `proof`: packages inside a `proofs/` segment, or packages outside
  `//sdk/vx/tcb/` with no role segment.
- `test`: packages inside a `tests/` segment (including
  `//sdk/vx/tcb/**/tests`).

Compiler `warnings_as_errors` is required on `trusted` and `spec` targets for
hygiene; semantic freedom from `sorry`, `axiom`, `@[extern]`,
`@[implemented_by]`, `unsafe`, `opaque`, and `partial` across transitive
dependencies is enforced on compiled `.olean`s by `leanchecker` and
`lean_proof_test`'s `Lean.Environment` audit.
"""

visibility(["//build/vx/..."])

VALID_LEAN_ROLES = (
    "trusted",
    "spec",
    "proof",
    "test",
)

_ROLE_DIR_MAP = {
    "specs": "spec",
    "proofs": "proof",
    "tests": "test",
}

_SPEC_ROOTS = (
    "sdk",
    "src",
    "examples",
)

# Vendored packages and package-relative source prefixes permitted to declare
# explicit `role = "trusted"` targets (restricted to pure architectural ISA and
# core separation-logic DSL files, excluding Linux OS/syscall models and
# `ProofLib`). Targets in these packages still default to `proof` when `role`
# is omitted so untrusted proof libraries cannot accidentally enter the TCB.
_TRUSTED_VENDORED_SRC_PREFIXES = {
    "third_party/arm64-semantics": (
        "src/Arm64/Trusted/ISA.lean",
        "src/Arm64/Trusted/ISA/",
        "src/Arm64/Trusted/Pure.lean",
        "src/Arm64/Trusted/Pure/",
        "src/Specs/Dsl/SepLogic.lean",
        "src/Specs/Dsl/Core.lean",
    ),
}

def _is_sdk_vx_tcb_pkg(pkg_segs):
    return (
        len(pkg_segs) >= 3 and
        pkg_segs[0] == "sdk" and
        pkg_segs[1] == "vx" and
        pkg_segs[2] == "tcb"
    )

def _is_fixture_pkg(pkg_segs):
    return (
        len(pkg_segs) >= 3 and
        pkg_segs[0] == "build" and
        pkg_segs[1] == "vx" and
        pkg_segs[2] == "tests"
    )

def _matches_trusted_vendored_src(pkg, src_rel):
    prefixes = _TRUSTED_VENDORED_SRC_PREFIXES.get(pkg)
    if prefixes == None or not src_rel:
        return False
    for pfx in prefixes:
        if pfx.endswith(".lean"):
            if src_rel == pfx:
                return True
        elif src_rel.startswith(pfx):
            return True
    return False

def validate_role_for_package(label_str, pkg, explicit, *, src_rel = ""):
    """Validates and infers the trust role for a Lean target in `pkg`.

    Args:
      label_str: Canonical label string used in error diagnostics.
      pkg: Repository-relative Bazel package path (without leading `//`).
      explicit: Explicit `role` attribute string, or `""` to infer from `pkg`.
      src_rel: Package-relative `.lean` source path (required when `explicit`
        is `"trusted"` in an allowlisted vendored package).

    Returns:
      A `(role, err)` pair where `role` is the resolved role string and `err`
      is `None` on success (or a diagnostic message on failure).
    """
    if explicit and explicit not in VALID_LEAN_ROLES:
        return "", "{}: invalid role \"{}\"; expected one of {}.".format(
            label_str,
            explicit,
            ", ".join(VALID_LEAN_ROLES),
        )

    pkg_segs = pkg.split("/") if pkg else []

    # Reject nested role directories (e.g. `specs/proofs`, `tests/proofs`)
    # everywhere outside `//build/vx/tests/` fixtures (which may nest one inner
    # role directory under `tests/`).
    role_segs = [s for s in pkg_segs if s in _ROLE_DIR_MAP]
    is_fixture = _is_fixture_pkg(pkg_segs)
    if len(role_segs) > 1 and not is_fixture:
        return "", (
            "{}: nested role directories ({}) are forbidden outside " +
            "`//build/vx/tests/` fixtures."
        ).format(label_str, ", ".join(role_segs))
    if len(role_segs) > 2:
        return "", "{}: nested role directories ({}) are forbidden.".format(
            label_str,
            ", ".join(role_segs),
        )

    is_sdk_tcb = _is_sdk_vx_tcb_pkg(pkg_segs)
    is_vendored_pkg = pkg in _TRUSTED_VENDORED_SRC_PREFIXES
    dir_role = ""
    dir_seg = ""
    if role_segs:
        dir_seg = role_segs[-1]
        dir_role = _ROLE_DIR_MAP[dir_seg]
    elif is_sdk_tcb:
        dir_seg = "tcb"
        dir_role = "trusted"

    inferred = dir_role if dir_role else "proof"

    if explicit:
        if dir_role and explicit != dir_role:
            return "", "{}: targets inside a `{}/` package must have role = \"{}\", got \"{}\"".format(
                label_str,
                dir_seg,
                dir_role,
                explicit,
            )
        role = explicit
    else:
        role = inferred

    if role == "trusted":
        if is_sdk_tcb and dir_role == "trusted":
            pass
        elif is_vendored_pkg and not dir_role:
            if not _matches_trusted_vendored_src(pkg, src_rel):
                return "", (
                    "{}: `src` ('{}') in //{} is not an allowlisted Linux-free " +
                    "architectural TCB file."
                ).format(label_str, src_rel, pkg)
        else:
            return "", (
                "{}: role = \"trusted\" is only allowed under `//sdk/vx/tcb/` " +
                "(or explicitly on allowlisted architectural ISA sources)."
            ).format(label_str)

    if role == "spec":
        if dir_role != "spec":
            return "", (
                "{}: role = \"spec\" is only allowed inside a `specs/` package."
            ).format(label_str)
        if not pkg_segs or (pkg_segs[0] not in _SPEC_ROOTS and not is_fixture):
            return "", (
                "{}: `specs/` packages are only allowed under //sdk/, //src/, " +
                "//examples/, or //build/vx/tests/ fixtures."
            ).format(label_str)

    return role, None

def validate_role_deps(label_str, role, dep_roles, *, warnings_as_errors):
    """Validates dependency roles against `trusted <- spec <- proof <- test`.

    Args:
      label_str: Canonical label string used in error diagnostics.
      role: Resolved trust role of the target.
      dep_roles: Sequence of `(dep_label_str, dep_role)` pairs for direct deps.
      warnings_as_errors: Whether Lean compiler warnings are treated as errors
        for hygiene (required on `trusted` and `spec`; semantic `sorry`/axiom
        auditing is performed separately on compiled `.olean`s).

    Returns:
      An error message string on violation, or `None` if valid.
    """
    if role not in VALID_LEAN_ROLES:
        return "{}: invalid role \"{}\".".format(label_str, role)
    if role in ("trusted", "spec") and not warnings_as_errors:
        return "{}: {} targets must keep warnings_as_errors = True.".format(
            label_str,
            role,
        )

    for dep_label, dep_role in dep_roles:
        if dep_role not in VALID_LEAN_ROLES:
            return "{}: dependency {} has invalid role \"{}\".".format(
                label_str,
                dep_label,
                dep_role,
            )
        if role == "trusted" and dep_role != "trusted":
            return (
                "{} (role = trusted) cannot depend on {} (role = {}). " +
                "Trusted targets may only depend on trusted targets."
            ).format(label_str, dep_label, dep_role)
        if role == "spec" and dep_role not in ("trusted", "spec"):
            return (
                "{} (role = spec) cannot depend on {} (role = {}). " +
                "Spec targets may only depend on trusted and spec targets."
            ).format(label_str, dep_label, dep_role)
        if role == "proof" and dep_role not in ("trusted", "spec", "proof"):
            return "{} (role = proof) cannot depend on {} (role = {}).".format(
                label_str,
                dep_label,
                dep_role,
            )

    return None

def check_lean_role(label, explicit_role, dep_roles, *, warnings_as_errors, src_rel = ""):
    """Checks package placement and dependency roles for a Lean target.

    Calls `fail()` if the package placement, `warnings_as_errors` setting, or
    any direct dependency violates the trust lattice.

    Args:
      label: Target `Label`.
      explicit_role: Explicit `role` string, or `""` to infer from `label`.
      dep_roles: Sequence of `(dep_label_str, dep_role)` pairs for direct deps.
      warnings_as_errors: Whether Lean warnings are treated as errors.
      src_rel: Package-relative `.lean` source path.

    Returns:
      The resolved trust role string.
    """
    label_str = str(label)
    role, err = validate_role_for_package(
        label_str,
        label.package,
        explicit_role,
        src_rel = src_rel,
    )
    if err != None:
        fail(err)
    dep_err = validate_role_deps(
        label_str,
        role,
        dep_roles,
        warnings_as_errors = warnings_as_errors,
    )
    if dep_err != None:
        fail(dep_err)
    return role
