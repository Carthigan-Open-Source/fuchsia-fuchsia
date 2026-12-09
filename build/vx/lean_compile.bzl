# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared provider, compilation, kernel-replay, and `.olean` audit helpers."""

visibility(["//build/vx/..."])

DEFAULT_ALLOWED_AXIOMS = (
    "propext",
    "Classical.choice",
    "Quot.sound",
)

LeanInfo = provider(
    doc = "Transitive Lean 4 compilation outputs, module roles, and direct `.olean`.",
    fields = {
        "role": "Trust role of this library: `trusted`, `spec`, `proof`, or `test`.",
        "oleans": "Depset of direct and transitive `.olean` files.",
        "olean_roots": "Depset of directory paths (strings) to add to `LEAN_PATH`.",
        "module_roles": "Depset of `(module_name, role)` pairs for this target and its transitive deps.",
        "direct_olean": "Primary `.olean` `File` emitted by this target (for strict direct-import checks).",
    },
)

LEAN_TOOLCHAIN_ATTR = attr.label(
    default = Label("//build/prebuilt/third_party/lean"),
    allow_single_file = True,
    cfg = "exec",
    doc = "On-demand CIPD Lean 4 toolchain directory.",
)

LEAN_ENV_AUDIT_DRIVER_ATTR = attr.label(
    default = Label("//build/vx:lean_env_audit.lean"),
    allow_single_file = [".lean"],
    doc = "Standalone `lean --run` driver auditing compiled `.olean` environments.",
)

# Shared shell driver executing:
#   1. `lean --deps` strict direct-import verification against `direct_oleans`
#      (and blocking `Lean`/`Lake` metaprogramming imports in `trusted`/`spec`).
#   2. `lean` compilation from a real staged copy of `src`.
#   3. `leanchecker` independent kernel replay of the compiled module.
LEAN_COMPILE_AND_CHECK_SH = """
set -euo pipefail
lean_dir="$1"
src="$2"
rel="$3"
module_name="$4"
role="$5"
out_olean="$6"
out_olean_root="$7"
dep_lean_path="$8"
direct_oleans_colon="$9"
shift 9

lean_bin_dir="$(cd "$lean_dir/bin" && pwd)"
lean_raw_libdir="$("$lean_bin_dir/lean" --print-libdir)"
lean_real_libdir="$(dirname "$(realpath "$lean_raw_libdir/Init.olean")")"
export PATH="$lean_bin_dir:$PATH"
if [ -n "$dep_lean_path" ]; then
  export LEAN_PATH="$dep_lean_path"
else
  unset LEAN_PATH || true
fi

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$(dirname "$rel")"
cp "$src" "$stage/$rel"

allowed_realpaths=":"
if [ -n "$direct_oleans_colon" ]; then
  IFS=':' read -r -a direct_arr <<< "$direct_oleans_colon"
  for f in "${direct_arr[@]}"; do
    if [ -n "$f" ]; then
      allowed_realpaths="${allowed_realpaths}$(realpath "$f"):"
    fi
  done
fi

deps_out="$stage/.lean_deps"
"$lean_bin_dir/lean" -R "$stage" --deps "$stage/$rel" > "$deps_out"
while IFS= read -r dep_olean; do
  [ -z "$dep_olean" ] && continue
  stdlib_rel=""
  case "$dep_olean" in
    "$lean_raw_libdir"/*) stdlib_rel="${dep_olean#"$lean_raw_libdir"/}" ;;
  esac
  dep_real="$(realpath "$dep_olean")"
  if [ -z "$stdlib_rel" ]; then
    case "$dep_real" in
      "$lean_real_libdir"/*) stdlib_rel="${dep_real#"$lean_real_libdir"/}" ;;
    esac
  fi
  if [ -n "$stdlib_rel" ]; then
    if [ "$role" = "trusted" ] || [ "$role" = "spec" ]; then
      case "$stdlib_rel" in
        Lean.olean|Lean/*|Lake.olean|Lake/*)
          echo "error: $rel (role = $role) cannot import Lean/Lake module '$stdlib_rel'." >&2
          exit 1
          ;;
      esac
    fi
    continue
  fi
  case "$allowed_realpaths" in
    *":$dep_real:"*) ;;
    *)
      echo "error: $rel imports '$dep_olean', which is not declared in direct deps." >&2
      exit 1
      ;;
  esac
done < "$deps_out"

"$lean_bin_dir/lean" -R "$stage" -o "$out_olean" "$@" "$stage/$rel"

if [ -n "$dep_lean_path" ]; then
  checker_lean_path="$out_olean_root:$dep_lean_path"
else
  checker_lean_path="$out_olean_root"
fi
LEAN_PATH="$checker_lean_path" "$lean_bin_dir/leanchecker" "$module_name"
"""

def lean_module_name(src):
    """Derives the repo-root-qualified Lean module name from a `.lean` File.

    Args:
      src: Input `.lean` `File` in the main repository.

    Returns:
      The dotted Lean module name corresponding to `src.short_path`.
    """
    if not src.short_path.endswith(".lean"):
        fail("Expected a .lean source file, got: " + src.short_path)
    if src.short_path.startswith("../"):
        fail("Expected a main-repository .lean source file, got: " + src.short_path)
    return src.short_path.removesuffix(".lean").replace("/", ".")

def package_relative_stem(label, src):
    """Returns the package-relative path stem of `src` without `.lean`.

    Rejects `.lean` files owned by another package or external repository so
    output `.olean` paths always match `lean_module_name(src)` and trust-role
    checks on `label.package` cannot be bypassed via `exports_files()`.

    Args:
      label: `Label` of the target compiling `src`.
      src: Input `.lean` `File` belonging to `label`'s repository and package.

    Returns:
      The path of `src` relative to `label.package`, stripped of `.lean`.
    """
    if (
        src.owner.repo_name or
        src.owner.repo_name != label.repo_name or
        src.owner.package != label.package
    ):
        fail(
            "{}: `src` ({}) must belong to main-repository package //{}.".format(
                label,
                src.owner,
                label.package,
            ),
        )
    if not src.short_path.endswith(".lean"):
        fail("Expected a .lean source file, got: " + src.short_path)
    rel = src.short_path
    if label.package:
        prefix = label.package + "/"
        if not rel.startswith(prefix):
            fail(
                "{}: expected `src` path '{}' to start with '{}'.".format(
                    label,
                    rel,
                    prefix,
                ),
            )
        rel = rel.removeprefix(prefix)
    return rel.removesuffix(".lean")

def collect_lean_deps(deps):
    """Merges direct and transitive `LeanInfo` values across `deps`.

    Args:
      deps: List of dependency `Target` objects providing `LeanInfo`.

    Returns:
      A `struct` with merged `oleans`, `olean_roots`, `module_roles` depsets
      and a `direct_oleans` list of each direct dependency's primary `.olean`.
    """
    oleans = []
    olean_roots = []
    module_roles = []
    direct_oleans = []
    for dep in deps:
        info = dep[LeanInfo]
        oleans.append(info.oleans)
        olean_roots.append(info.olean_roots)
        module_roles.append(info.module_roles)
        direct_oleans.append(info.direct_olean)
    return struct(
        oleans = depset(transitive = oleans),
        olean_roots = depset(transitive = olean_roots),
        module_roles = depset(transitive = module_roles),
        direct_oleans = direct_oleans,
    )

def _validate_lean_ident(label_str, kind, ident):
    """Validates a dotted Lean identifier before passing on the CLI."""
    if not ident:
        fail("{}: empty {} identifier.".format(label_str, kind))
    for ch in ident.elems():
        if not (ch.isalnum() or ch in ("_", ".", "'")):
            fail("{}: invalid character '{}' in {} '{}'.".format(label_str, ch, kind, ident))

def build_lean_env_audit_args(label_str, module_roles, allowed_axioms):
    """Builds CLI flags for `//build/vx:lean_env_audit.lean`.

    Args:
      label_str: Canonical label string used in error diagnostics.
      module_roles: Sequence of `(module_name, role)` pairs to audit.
      allowed_axioms: Sequence of permitted kernel axiom names (`sorryAx` is
        always rejected).

    Returns:
      A list of `--allow-axiom=...` and `--module=<mod>:<role>` CLI flags.
    """
    if not module_roles:
        fail("{}: `module_roles` for environment audit must not be empty.".format(label_str))

    cli_args = []
    for ax in allowed_axioms:
        _validate_lean_ident(label_str, "axiom", ax)
        if ax == "sorryAx":
            fail("{}: `sorryAx` can never be added to `allowed_axioms`.".format(label_str))
        cli_args.append("--allow-axiom=" + ax)

    seen = {}
    for mod_name, role in module_roles:
        _validate_lean_ident(label_str, "module", mod_name)
        prev = seen.get(mod_name)
        if prev != None and prev != role:
            fail(
                "{}: conflicting roles ('{}' vs '{}') for module '{}'.".format(
                    label_str,
                    prev,
                    role,
                    mod_name,
                ),
            )
        if prev == None:
            seen[mod_name] = role
            cli_args.append("--module={}:{}".format(mod_name, role))

    return cli_args

def run_lean_compile(
        ctx,
        lean_dir,
        src,
        module_name,
        role,
        direct_dep_oleans,
        dep_oleans,
        dep_olean_roots,
        out_olean,
        out_olean_root,
        *,
        warnings_as_errors):
    """Checks strict direct deps, compiles `src` to `out_olean`, and runs `leanchecker`.

    Copies `src` into a temporary staging tree so `lean`'s realpath check
    against `-R` succeeds under Bazel's symlinked sandboxes, verifies `lean --deps`
    against `direct_dep_oleans` (and forbids `Lean`/`Lake` imports in
    `trusted`/`spec`), compiles `out_olean`, and replays `module_name` through
    `leanchecker`.

    Args:
      ctx: Bazel rule context.
      lean_dir: TreeArtifact `File` for the Lean toolchain root directory.
      src: Input `.lean` source `File`.
      module_name: Dotted Lean module name compiled from `src`.
      role: Resolved trust role (`trusted`, `spec`, `proof`, or `test`).
      direct_dep_oleans: List of primary `.olean` `File`s from direct `deps`.
      dep_oleans: Depset of transitive dependency `.olean` files.
      dep_olean_roots: Depset of directory path strings for `LEAN_PATH`.
      out_olean: Declared output `.olean` `File`.
      out_olean_root: `LEAN_PATH` root directory containing `out_olean` at
        `module_name`.
      warnings_as_errors: Whether to pass `-DwarningAsError=true`.
    """
    args = ctx.actions.args()
    args.add(lean_dir.path)
    args.add(src)
    args.add(src.short_path)
    args.add(module_name)
    args.add(role)
    args.add(out_olean)
    args.add(out_olean_root)
    args.add_joined(dep_olean_roots, join_with = ":", omit_if_empty = False)
    args.add_joined(direct_dep_oleans, join_with = ":", omit_if_empty = False)
    if warnings_as_errors:
        args.add("-DwarningAsError=true")

    ctx.actions.run_shell(
        mnemonic = "LeanCompile",
        progress_message = "Compiling Lean " + src.short_path,
        command = LEAN_COMPILE_AND_CHECK_SH,
        arguments = [args],
        inputs = depset(direct = [src] + direct_dep_oleans, transitive = [dep_oleans]),
        tools = [lean_dir],
        outputs = [out_olean],
    )

def run_lean_env_audit(
        ctx,
        lean_dir,
        audit_driver,
        module_roles,
        allowed_axioms,
        oleans,
        olean_roots,
        audit_stamp):
    """Runs `//build/vx:lean_env_audit.lean` via `lean --run` over `oleans`.

    Loads audited `.olean`s at runtime via `Lean.importModules` (`loadExts := false`)
    so macros, `set_option` overrides, and `initialize` blocks in audited
    modules cannot tamper with the audit driver.

    Args:
      ctx: Bazel rule context.
      lean_dir: TreeArtifact `File` for the Lean toolchain root directory.
      audit_driver: `.lean` `File` for `//build/vx:lean_env_audit.lean`.
      module_roles: Sequence of `(module_name, role)` pairs to audit.
      allowed_axioms: Sequence of permitted kernel axiom names.
      oleans: Depset of all `.olean` files required by `module_roles`.
      olean_roots: Depset of `LEAN_PATH` root strings for `oleans`.
      audit_stamp: Declared stamp `File` written once the audit succeeds.
    """
    cli_flags = build_lean_env_audit_args(
        str(ctx.label),
        module_roles,
        allowed_axioms,
    )

    args = ctx.actions.args()
    args.add(lean_dir.path)
    args.add(audit_driver)
    args.add(audit_stamp)
    args.add_joined(olean_roots, join_with = ":", omit_if_empty = False)
    args.add_all(cli_flags)

    ctx.actions.run_shell(
        mnemonic = "LeanEnvAudit",
        progress_message = "Auditing Lean environment for " + str(ctx.label),
        command = """
set -euo pipefail
lean_dir="$1"
audit_driver="$2"
audit_stamp="$3"
lean_path="$4"
shift 4
lean_bin_dir="$(cd "$lean_dir/bin" && pwd)"
export PATH="$lean_bin_dir:$PATH"
export LEAN_PATH="$lean_path"
"$lean_bin_dir/lean" -DwarningAsError=true --run "$audit_driver" "$@"
echo "ok" > "$audit_stamp"
""",
        arguments = [args],
        inputs = depset(direct = [audit_driver], transitive = [oleans]),
        tools = [lean_dir],
        outputs = [audit_stamp],
    )
