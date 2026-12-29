#!/usr/bin/env fuchsia-vendored-python

# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Post-processes the BUILD.bazel files that crate_universe generates.

`fx update-rustc-third-party` runs crate_universe's `crates_vendor` to generate
//third_party/rust_crates/vendor, then runs this script on every BUILD.bazel
file under it. crate_universe gets a few things wrong or doesn't support
them, so this script fixes them up in place:

- Patched crates. crate_universe assumes every crate lives at
  //third_party/rust_crates/vendor/<crate>-<version>, but crates in
  Cargo.toml's [patch.crates-io] section live elsewhere (e.g. under forks/,
  ask2patch/ or intree/). Labels pointing at such crates, both in aliases and
  in other targets' attributes, are rewritten to the patched location
  (https://github.com/bazelbuild/rules_rust/issues/3732).
- Dangling aliases. Aliases whose target package doesn't exist and can't be
  fixed this way are removed.
- Restricted crates. Aliases for crates whose Cargo.toml group_visibility
  points at //third_party/rust_crates/visibility.gni get a `visibility`
  pointing at the package_group with the same name in
  //third_party/rust_crates/BUILD.bazel, which lists the Bazel packages allowed
  to use the crate. The packages that define those crates are restricted to
  //third_party/rust_crates, so the aliases can't be bypassed by depending on
  e.g. //third_party/rust_crates/vendor/regex-1.13.1:regex directly. (GN does
  the same by restricting the versioned rustc_library targets to `:*`.)
- Per-target visibility on non-vendor crates. Generated `BUILD.bazel` files
  outside `third_party/rust_crates/vendor/` (under `ask2patch/`, `empty/`,
  `forks/`, and `intree/`, excluding symlinks into `third_party/**/src/**` and
  hand-edited files) drop `default_visibility` from `package()` and set explicit
  `visibility` on exported crate targets (`["//third_party/rust_crates:__subpackages__"]`
  for restricted crates, package-specific scoped lists from
  `PACKAGE_PREFIX_TARGET_VISIBILITIES` for in-tree crates such as
  `src/lib/fuchsia-cprng` and `src/connectivity/bluetooth/sunstone`, and
  `["//:__subpackages__"]` otherwise), leaving metadata and build-script targets
  without added visibility.

The script is idempotent, so it's safe to rerun on already-processed files.
"""

import argparse
import ast
import pathlib
import re
import sys
import tomllib
from collections.abc import Iterable, Sequence


def _load_cargo_toml(fuchsia_dir: pathlib.Path) -> dict[str, object]:
    """Parses //third_party/rust_crates/Cargo.toml."""
    with open(fuchsia_dir / "third_party/rust_crates/Cargo.toml", "rb") as f:
        return tomllib.load(f)


def get_rust_package_paths(
    fuchsia_dir: pathlib.Path,
    cargo_toml: dict[str, object] | None = None,
) -> dict[str, str]:
    """Maps each crate in Cargo.toml's [patch.crates-io] to its package path.

    Paths are relative to fuchsia_dir, e.g.
    {"zeroize": "third_party/rust_crates/forks/zeroize"}.
    """
    if cargo_toml is None:
        cargo_toml = _load_cargo_toml(fuchsia_dir)
    patch = cargo_toml.get("patch")
    if not isinstance(patch, dict):
        return {}
    crates_io = patch.get("crates-io")
    if not isinstance(crates_io, dict):
        return {}
    return {
        k: f'third_party/rust_crates/{v["path"]}'
        for k, v in crates_io.items()
        if isinstance(v, dict) and "path" in v
    }


def _iter_gn_package_configs(
    cargo_toml: dict[str, object],
) -> Iterable[tuple[str, str, dict[str, object]]]:
    """Yields `(crate_name, version, cfg)` entries from `[gn.package]`."""
    gn = cargo_toml.get("gn")
    if not isinstance(gn, dict):
        return
    packages = gn.get("package")
    if not isinstance(packages, dict):
        return
    for crate_name, versions in packages.items():
        if not isinstance(versions, dict):
            continue
        for version, cfg in versions.items():
            if isinstance(cfg, dict):
                yield crate_name, version, cfg


def get_rust_package_visibilities(
    fuchsia_dir: pathlib.Path,
    cargo_toml: dict[str, object] | None = None,
) -> dict[tuple[str, str], str]:
    """Maps each restricted (crate, version) to its package_group label.

    Only crates whose Cargo.toml group_visibility points at
    //third_party/rust_crates/visibility.gni are included, e.g.
    {("regex", "1.13.1"): "//third_party/rust_crates:regex_visibility"}.
    """
    if cargo_toml is None:
        cargo_toml = _load_cargo_toml(fuchsia_dir)
    visibilities: dict[tuple[str, str], str] = {}
    for crate_name, version, cfg in _iter_gn_package_configs(cargo_toml):
        # TODO(https://fxbug.dev/572815288): Also apply allowlists from
        # other .gni files (e.g. nix_visibility.gni) and inline
        # `visibility` lists, which are still only enforced in GN.
        group_vis = cfg.get("group_visibility")
        if (
            isinstance(group_vis, dict)
            and group_vis.get("import")
            == "//third_party/rust_crates/visibility.gni"
            and "variable" in group_vis
        ):
            visibilities[
                (crate_name, version)
            ] = f"//third_party/rust_crates:{group_vis['variable']}"
    return visibilities


def get_rust_fuchsia_license_crates(
    fuchsia_dir: pathlib.Path,
    cargo_toml: dict[str, object] | None = None,
) -> set[tuple[str, str]]:
    """Returns `(crate, version)` pairs with `uses_fuchsia_license = true`."""
    if cargo_toml is None:
        cargo_toml = _load_cargo_toml(fuchsia_dir)
    return {
        (crate_name, version)
        for crate_name, version, cfg in _iter_gn_package_configs(cargo_toml)
        if cfg.get("uses_fuchsia_license") is True
    }


def get_rust_license_file_overrides(
    fuchsia_dir: pathlib.Path,
    cargo_toml: dict[str, object] | None = None,
) -> dict[str, str]:
    """Maps existing crate package paths to the first `license_files` entry in `Cargo.toml`."""
    if cargo_toml is None:
        cargo_toml = _load_cargo_toml(fuchsia_dir)
    path_overrides = get_rust_package_paths(fuchsia_dir, cargo_toml)
    resolved: dict[str, str] = {}
    for crate_name, version, cfg in _iter_gn_package_configs(cargo_toml):
        license_files = cfg.get("license_files")
        if not (
            isinstance(license_files, list)
            and license_files
            and isinstance(license_files[0], str)
        ):
            continue
        vendor_path = f"third_party/rust_crates/vendor/{crate_name}-{version.replace('+', '-')}"
        if (fuchsia_dir / vendor_path).is_dir():
            resolved[vendor_path] = license_files[0]
            continue
        override_path = path_overrides.get(crate_name) or path_overrides.get(
            crate_name.replace("_", "-")
        )
        if override_path and (fuchsia_dir / override_path).is_dir():
            resolved[override_path] = license_files[0]
    return resolved


def get_icu_rustc_library_crates(
    fuchsia_dir: pathlib.Path,
    cargo_toml: dict[str, object] | None = None,
) -> set[tuple[str, str]]:
    """Returns `(crate, version)` pairs whose GN `target_renaming` uses `icu_rustc_library`."""
    if cargo_toml is None:
        cargo_toml = _load_cargo_toml(fuchsia_dir)
    crates: set[tuple[str, str]] = set()
    for crate_name, version, cfg in _iter_gn_package_configs(cargo_toml):
        renaming = cfg.get("target_renaming")
        if (
            isinstance(renaming, dict)
            and renaming.get("rule_name") == "icu_rustc_library"
        ):
            crates.add((crate_name, version))
    return crates


def _apply_alias_visibility(full_block: str, vis_label: str) -> str:
    """Sets the visibility of an alias() block to [vis_label].

    Replaces any existing visibility, so it's safe to rerun on an already
    processed alias.
    """
    if re.search(r"\bvisibility\s*=", full_block):
        new_block, count = re.subn(
            r"\bvisibility\s*=\s*\[[^\]]*\]",
            f'visibility = ["{vis_label}"]',
            full_block,
        )
    else:
        new_block, count = re.subn(
            r"\n(\)\s*)$",
            f'\n    visibility = ["{vis_label}"],\n\\1',
            full_block,
        )
    # Failing loudly matters here: if crate_universe changes how it formats
    # aliases, a silent no-op would leave restricted crates public.
    if count != 1:
        raise ValueError(f"failed to set visibility on alias:\n{full_block}")
    return new_block


def _resolve_crate_packages(
    fuchsia_dir: pathlib.Path,
    path_overrides: dict[str, str],
    crates: Iterable[tuple[str, str]],
    description: str,
) -> dict[tuple[str, str], str]:
    """Resolves `(crate, version)` pairs to their package paths."""
    resolved: dict[tuple[str, str], str] = {}
    for crate, version in crates:
        # crates_vendor replaces the "+" of SemVer build metadata with "-" in
        # directory names, e.g. vendor/ash-0.38.0-1.3.281.
        vendor_path = f"third_party/rust_crates/vendor/{crate}-{version.replace('+', '-')}"
        if (fuchsia_dir / vendor_path).is_dir():
            resolved[(crate, version)] = vendor_path
            continue
        fixed_path = path_overrides.get(crate) or path_overrides.get(
            crate.replace("_", "-")
        )
        if fixed_path is not None and (fuchsia_dir / fixed_path).is_dir():
            resolved[(crate, version)] = fixed_path
            continue
        raise ValueError(
            f"failed to find the package for {description} {crate} "
            f"{version}; is its [gn.package] version in Cargo.toml stale?"
        )
    return resolved


def get_restricted_crate_packages(
    fuchsia_dir: pathlib.Path,
    path_overrides: dict[str, str],
    visibilities: dict[tuple[str, str], str],
) -> dict[str, str]:
    """Maps the package path of each restricted crate to its visibility label.

    Raises ValueError if a restricted crate's package can't be found, since
    silently skipping it would leave the crate public.
    """
    pkg_paths = _resolve_crate_packages(
        fuchsia_dir, path_overrides, visibilities, "restricted crate"
    )
    return {pkg_path: visibilities[key] for key, pkg_path in pkg_paths.items()}


def get_fuchsia_license_crate_packages(
    fuchsia_dir: pathlib.Path,
    path_overrides: dict[str, str],
    crates: Iterable[tuple[str, str]],
) -> set[str]:
    """Returns package paths for crates with `uses_fuchsia_license = true`."""
    return set(
        _resolve_crate_packages(
            fuchsia_dir, path_overrides, crates, "uses_fuchsia_license crate"
        ).values()
    )


def get_icu_rustc_library_crate_packages(
    fuchsia_dir: pathlib.Path,
    path_overrides: dict[str, str],
    crates: Iterable[tuple[str, str]],
) -> set[str]:
    """Returns package paths for crates with `icu_rustc_library` target renaming."""
    return set(
        _resolve_crate_packages(
            fuchsia_dir, path_overrides, crates, "icu_rustc_library crate"
        ).values()
    )


_RUST_LIBRARY_LOAD = 'load("@rules_rust//rust:defs.bzl", "rust_library")'
_ICU_RUSTC_LIBRARY_LOAD = (
    'load("//build/bazel/rules/icu:icu_rustc_library.bzl", "icu_rustc_library")'
)
_ICU_CRATE_RULE_RE = re.compile(
    r"^(rust_library|icu_rustc_library)\(\n(.*?)^\)$",
    re.MULTILINE | re.DOTALL,
)
_ATTR_LIST_RE_TEMPLATE = r"^    {attr}\s*=\s*\[(.*?)\],\n"


def _format_label_list_attr(attr: str, items: list[str]) -> str:
    body = "".join(f'        "{item}",\n' for item in items)
    return f"    {attr} = [\n{body}    ],\n"


def apply_icu_rustc_library(
    build_file: pathlib.Path, icu_pkg_paths: set[str]
) -> None:
    """Rewrites a crate's `rust_library()` target into `icu_rustc_library()`.

    Moves dependencies whose package path is in `icu_pkg_paths` from `deps` into
    `icu_deps` so flavored `.icu_<flavor>_<commit>` targets link against
    matching flavored crates. Idempotent on rerun.
    """
    orig_content = build_file.read_text()
    content = orig_content.replace(_RUST_LIBRARY_LOAD, _ICU_RUSTC_LIBRARY_LOAD)
    if _ICU_RUSTC_LIBRARY_LOAD not in content:
        raise ValueError(f"failed to load icu_rustc_library in {build_file}")

    rule_match = _ICU_CRATE_RULE_RE.search(content)
    if not rule_match:
        raise ValueError(
            f"failed to find rust_library/icu_rustc_library in {build_file}"
        )

    body = rule_match.group(2)
    collected_labels: list[str] = []
    for attr in ("icu_deps", "deps"):
        attr_re = re.compile(
            _ATTR_LIST_RE_TEMPLATE.format(attr=attr),
            re.MULTILINE | re.DOTALL,
        )
        m = attr_re.search(body)
        if m:
            collected_labels.extend(re.findall(r'"([^"]+)"', m.group(1)))
            body = body[: m.start()] + body[m.end() :]

    icu_deps: list[str] = []
    regular_deps: list[str] = []
    for label in sorted(set(collected_labels)):
        if (
            label.startswith("//")
            and label[2:].split(":", 1)[0] in icu_pkg_paths
        ):
            icu_deps.append(label)
        else:
            regular_deps.append(label)

    if icu_deps:
        icu_deps_block = _format_label_list_attr("icu_deps", icu_deps)
        edition_match = re.search(
            r'^    edition\s*=\s*"[^"]+",\n', body, re.MULTILINE
        )
        if edition_match:
            body = (
                body[: edition_match.end()]
                + icu_deps_block
                + body[edition_match.end() :]
            )
        else:
            body += icu_deps_block

    if regular_deps:
        body += _format_label_list_attr("deps", regular_deps)

    new_rule = f"icu_rustc_library(\n{body})"
    new_content = (
        content[: rule_match.start()] + new_rule + content[rule_match.end() :]
    )
    if new_content != orig_content:
        build_file.write_text(new_content)


_PUBLIC_DEFAULT_VISIBILITY = 'default_visibility = ["//visibility:public"]'
RESTRICTED_TARGET_VISIBILITY = "//third_party/rust_crates:__subpackages__"
UNRESTRICTED_TARGET_VISIBILITY = "//:__subpackages__"
# Resolved repo-relative package paths/prefixes for non-vendor `@generated`
# crates whose direct visibility is narrower than `//:__subpackages__` even
# without a Cargo.toml `group_visibility` entry.
PACKAGE_PREFIX_TARGET_VISIBILITIES: tuple[tuple[str, tuple[str, ...]], ...] = (
    # Matches src/lib/fuchsia-cprng/BUILD.gn; in-tree callers use //sdk/rust/zx.
    (
        "src/lib/fuchsia-cprng",
        (RESTRICTED_TARGET_VISIBILITY,),
    ),
    # Direct callers of sunstone sapphire-* crates live within bluetooth and
    # third_party/rust_crates.
    (
        "src/connectivity/bluetooth/sunstone",
        (
            "//src/connectivity/bluetooth:__subpackages__",
            RESTRICTED_TARGET_VISIBILITY,
        ),
    ),
)
_RESTRICTED_DEFAULT_VISIBILITY = (
    f'default_visibility = ["{RESTRICTED_TARGET_VISIBILITY}"]'
)
_VENDOR_PREFIX = "third_party/rust_crates/vendor/"
NON_VENDOR_CRATE_SUBDIRS: tuple[str, ...] = (
    "ask2patch",
    "empty",
    "forks",
    "intree",
)
_EXPORTED_CRATE_RULES = frozenset(
    {
        "rust_library",
        "rust_proc_macro",
        "rust_binary",
        "icu_rustc_library",
        "cc_library",
    }
)
# Attributes that buildifier sorts after `visibility` even when alphabetically
# earlier.
_ATTRS_AFTER_VISIBILITY = frozenset(
    {
        "alwayslink",
        "deps",
        "exports",
        "runtime_deps",
    }
)
_FUCHSIA_LICENSE_LABEL = "//:license"
_PACKAGE_BLOCK_RE = re.compile(r"(?m)^package\([^)]*\)")
_LICENSE_BLOCK_RE = re.compile(r"(?m)^(license\([^)]*\))")
_LICENSE_TEXT_ATTR_RE = re.compile(r'\blicense_text\s*=\s*"([^"]*)"')
_LICENSE_FILE_CANDIDATES = ("LICENCE", "license", "licence")
_LICENSE_FILE_PREFIXES = ("LICENSE", "LICENCE", "license", "licence")


def has_fuchsia_license(content: str) -> bool:
    """Reports whether `package(...)` applies `"//:license"` metadata."""
    match = _PACKAGE_BLOCK_RE.search(content)
    if not match:
        return False
    block = match.group(0)
    return bool(
        re.search(
            r'\bdefault_(?:package_metadata|applicable_licenses)\s*=\s*\[[^\]]*"//:license"',
            block,
            re.DOTALL,
        )
    )


def apply_fuchsia_license(build_file: pathlib.Path) -> None:
    """Adds `"//:license"` to `package(...)` default metadata in `build_file`."""
    content = build_file.read_text()
    if has_fuchsia_license(content):
        return
    pkg_match = _PACKAGE_BLOCK_RE.search(content)
    if not pkg_match:
        raise ValueError(f"failed to find package() in {build_file}")
    pkg_block = pkg_match.group(0)

    list_re = re.compile(
        r"(\bdefault_(?:package_metadata|applicable_licenses)\s*=\s*\[)(.*?)(\])",
        re.DOTALL,
    )
    list_match = list_re.search(pkg_block)
    if list_match:
        inner = list_match.group(2).strip()
        items = re.findall(r'"([^"]+)"', inner)
        if _FUCHSIA_LICENSE_LABEL not in items:
            items = [_FUCHSIA_LICENSE_LABEL, *items]
        if len(items) == 1:
            replacement = f'{list_match.group(1)}"{items[0]}"]'
        else:
            formatted = "\n".join(f'        "{item}",' for item in items)
            replacement = f"{list_match.group(1)}\n{formatted}\n    ]"
        new_pkg_block = (
            pkg_block[: list_match.start()]
            + replacement
            + pkg_block[list_match.end() :]
        )
    elif pkg_block.rstrip() == "package()":
        new_pkg_block = (
            'package(\n    default_package_metadata = ["//:license"],\n)'
        )
    elif "\n" not in pkg_block:
        new_pkg_block = re.sub(
            r"\)\s*$",
            ',\n    default_package_metadata = ["//:license"],\n)',
            pkg_block,
        )
    else:
        new_pkg_block = re.sub(
            r"\n\)\s*$",
            '\n    default_package_metadata = ["//:license"],\n)',
            pkg_block,
        )
    if new_pkg_block == pkg_block:
        raise ValueError(f"failed to apply //:license to {build_file}")
    new_content = (
        content[: pkg_match.start()]
        + new_pkg_block
        + content[pkg_match.end() :]
    )
    build_file.write_text(new_content)


def find_fallback_license_text(
    crate_dir: pathlib.Path,
    license_override: str | None = None,
) -> str | None:
    """Returns a non-default license filename when `LICENSE` is absent."""
    if not crate_dir.is_dir():
        return None
    if license_override and (crate_dir / license_override).is_file():
        return license_override
    if (crate_dir / "LICENSE").is_file():
        return None
    for candidate in _LICENSE_FILE_CANDIDATES:
        if (crate_dir / candidate).is_file():
            return candidate
    for entry in sorted(crate_dir.iterdir(), key=lambda p: p.name):
        if entry.is_file() and entry.name.startswith(_LICENSE_FILE_PREFIXES):
            return entry.name
    licenses_dir = crate_dir / "LICENSES"
    if licenses_dir.is_dir():
        for entry in sorted(licenses_dir.iterdir(), key=lambda p: p.name):
            if entry.is_file():
                return f"LICENSES/{entry.name}"
    return None


def _resolve_valid_license_text(
    crate_dir: pathlib.Path,
    license_override: str | None = None,
) -> str | None:
    """Returns a regular license file path for replacing an invalid `license_text`."""
    fallback = find_fallback_license_text(crate_dir, license_override)
    if fallback is not None:
        return fallback
    if (crate_dir / "LICENSE").is_file():
        return "LICENSE"
    return None


def _ensure_license_text(
    content: str,
    crate_dir: pathlib.Path,
    license_override: str | None = None,
) -> str:
    """Populates or repairs `license_text` on `license(...)` when needed."""

    def _add_license_text(match: re.Match[str]) -> str:
        block = match.group(1)
        existing = _LICENSE_TEXT_ATTR_RE.search(block)
        if existing:
            if (crate_dir / existing.group(1)).is_file():
                return block
            replacement = _resolve_valid_license_text(
                crate_dir, license_override
            )
            if replacement is None:
                return block
            return (
                block[: existing.start(1)]
                + replacement
                + block[existing.end(1) :]
            )
        if (crate_dir / "LICENSE").is_file():
            return block
        fallback = find_fallback_license_text(crate_dir, license_override)
        if fallback is None:
            return block
        return re.sub(
            r"\n?\)$",
            f'\n    license_text = "{fallback}",\n)',
            block,
        )

    return _LICENSE_BLOCK_RE.sub(_add_license_text, content)


def license_needs_explicit_text(
    content: str,
    crate_dir: pathlib.Path,
    license_override: str | None = None,
) -> str | None:
    """Returns the fallback license filename if `license()` omits `license_text` without `LICENSE`."""
    if (crate_dir / "LICENSE").is_file():
        return None
    fallback = find_fallback_license_text(crate_dir, license_override)
    if fallback is None:
        return None
    for match in _LICENSE_BLOCK_RE.finditer(content):
        if not _LICENSE_TEXT_ATTR_RE.search(match.group(1)):
            return fallback
    return None


def invalid_license_text_paths(
    content: str, crate_dir: pathlib.Path
) -> list[str]:
    """Returns any `license_text` paths that do not point to a regular file."""
    invalid: list[str] = []
    for match in _LICENSE_BLOCK_RE.finditer(content):
        attr = _LICENSE_TEXT_ATTR_RE.search(match.group(1))
        if attr and not (crate_dir / attr.group(1)).is_file():
            invalid.append(attr.group(1))
    return invalid


def is_generated_crate_build_file(content: str) -> bool:
    """Returns True if `content` starts with crate_universe's @generated banner.

    Hand-edited BUILD.bazel files (e.g., prefixed with a Fuchsia copyright
    header or missing the `crate_universe` `@generated` banner) return False so
    their visibility is left untouched.
    """
    lines = content.splitlines()
    if not lines or not lines[0].startswith("####"):
        return False
    header = "\n".join(lines[:10])
    return (
        "# @generated" in header
        and "auto-generated by a crate_universe tool" in header
        and "fx update-rustc-third-party" in header
    )


def _relative_posix(path: pathlib.Path, root: pathlib.Path) -> str | None:
    try:
        return path.relative_to(root).as_posix()
    except ValueError:
        return None


def should_use_per_target_visibility(
    build_file: pathlib.Path,
    fuchsia_dir: pathlib.Path,
    content: str,
) -> bool:
    """Returns True for non-vendor `@generated` crate BUILD.bazel files.

    Skips `third_party/rust_crates/vendor/` (SHAC-ignored), files resolving
    into `third_party/**/src/**` (e.g., upstream subrepo symlinks under
    `intree/`), and hand-edited BUILD.bazel files.
    """
    if not is_generated_crate_build_file(content):
        return False
    rel = _relative_posix(build_file, fuchsia_dir)
    if rel is not None and rel.startswith(_VENDOR_PREFIX):
        return False
    resolved_rel = _relative_posix(build_file.resolve(), fuchsia_dir.resolve())
    if resolved_rel is None or resolved_rel.startswith(_VENDOR_PREFIX):
        return False
    parts = resolved_rel.split("/")
    return not (parts[0] == "third_party" and "src" in parts[2:-1])


def is_restricted_package(
    build_file: pathlib.Path,
    fuchsia_dir: pathlib.Path,
    pkg_path_to_vis: dict[str, str],
) -> bool:
    """Returns True if `build_file`'s package is in `pkg_path_to_vis`."""
    rel_pkg = _relative_posix(build_file.parent, fuchsia_dir)
    if rel_pkg is not None and rel_pkg in pkg_path_to_vis:
        return True
    resolved_pkg = build_file.parent.resolve()
    return any(
        (fuchsia_dir / p).resolve() == resolved_pkg for p in pkg_path_to_vis
    )


def expected_per_target_visibility(
    build_file: pathlib.Path,
    fuchsia_dir: pathlib.Path,
    pkg_path_to_vis: dict[str, str],
) -> list[str]:
    """Returns the expected `visibility` label list for a non-vendor crate."""
    if is_restricted_package(build_file, fuchsia_dir, pkg_path_to_vis):
        return [RESTRICTED_TARGET_VISIBILITY]
    resolved_pkg = _relative_posix(
        build_file.parent.resolve(), fuchsia_dir.resolve()
    )
    if resolved_pkg is not None:
        for prefix, vis_labels in PACKAGE_PREFIX_TARGET_VISIBILITIES:
            if resolved_pkg == prefix or resolved_pkg.startswith(f"{prefix}/"):
                return list(vis_labels)
    return [UNRESTRICTED_TARGET_VISIBILITY]


def _iter_top_level_calls(tree: ast.Module) -> Iterable[tuple[str, ast.Call]]:
    for node in tree.body:
        if (
            isinstance(node, ast.Expr)
            and isinstance(node.value, ast.Call)
            and isinstance(node.value.func, ast.Name)
        ):
            yield node.value.func.id, node.value


def _string_list_value(node: ast.expr) -> list[str] | None:
    if isinstance(node, ast.List) and all(
        isinstance(elt, ast.Constant) and isinstance(elt.value, str)
        for elt in node.elts
    ):
        return [
            elt.value
            for elt in node.elts
            if isinstance(elt, ast.Constant) and isinstance(elt.value, str)
        ]
    return None


def _strip_package_default_visibility(
    content: str, lines: list[str], call: ast.Call
) -> tuple[int, int, str] | None:
    """Returns a line edit removing `default_visibility` from `package()`."""
    dv_kw = next(
        (kw for kw in call.keywords if kw.arg == "default_visibility"),
        None,
    )
    if dv_kw is None:
        return None
    assert call.end_lineno is not None
    assert dv_kw.end_lineno is not None and dv_kw.end_col_offset is not None
    if len(call.keywords) == 1 and not call.args:
        return (call.lineno - 1, call.end_lineno, "package()\n")
    if call.lineno != call.end_lineno:
        before = (
            lines[dv_kw.lineno - 1]
            .encode("utf-8")[: dv_kw.col_offset]
            .decode("utf-8")
        )
        after = (
            lines[dv_kw.end_lineno - 1]
            .encode("utf-8")[dv_kw.end_col_offset :]
            .decode("utf-8")
        )
        stripped_after = after.strip()
        if not before.strip() and (
            stripped_after in ("", ",")
            or stripped_after.startswith((",#", ", #", "#"))
        ):
            return (dv_kw.lineno - 1, dv_kw.end_lineno, "")
    remaining = [
        ast.get_source_segment(content, arg) or "" for arg in call.args
    ] + [
        ast.get_source_segment(content, kw) or ""
        for kw in call.keywords
        if kw is not dv_kw
    ]
    return (
        call.lineno - 1,
        call.end_lineno,
        f"package({', '.join(remaining)})\n",
    )


def _format_visibility_attr(vis_labels: Sequence[str]) -> str:
    if len(vis_labels) == 1:
        return f'    visibility = ["{vis_labels[0]}"],\n'
    return _format_label_list_attr("visibility", list(vis_labels))


def _set_rule_visibility(
    call: ast.Call,
    vis_labels: Sequence[str],
    build_file: pathlib.Path | str,
) -> tuple[int, int, str] | None:
    """Returns a line edit setting `visibility = vis_labels` on a rule call."""
    assert call.end_lineno is not None
    if call.lineno == call.end_lineno:
        raise ValueError(
            f"failed to set visibility on single-line rule at "
            f"{build_file}:{call.lineno}"
        )
    expected = list(vis_labels)
    vis_block = _format_visibility_attr(expected)
    vis_kw = next(
        (kw for kw in call.keywords if kw.arg == "visibility"),
        None,
    )
    if vis_kw is not None:
        assert vis_kw.end_lineno is not None
        if _string_list_value(vis_kw.value) == expected:
            return None
        return (vis_kw.lineno - 1, vis_kw.end_lineno, vis_block)
    insert_at = call.end_lineno - 1
    for kw in call.keywords:
        if kw.arg is not None and (
            kw.arg in _ATTRS_AFTER_VISIBILITY or kw.arg > "visibility"
        ):
            insert_at = kw.lineno - 1
            break
    return (insert_at, insert_at, vis_block)


def rewrite_per_target_visibility(
    content: str,
    vis_labels: Sequence[str],
    build_file: pathlib.Path | str = "<BUILD.bazel>",
) -> str:
    """Removes `package(default_visibility)` and sets per-target `visibility`.

    Applies `visibility = vis_labels` in buildifier attribute order on every
    exported crate rule (`_EXPORTED_CRATE_RULES`), leaving metadata rules,
    `cargo_build_script`, and private `alias` targets untouched. Idempotent.
    """
    tree = ast.parse(content, filename=str(build_file))
    lines = content.splitlines(keepends=True)
    edits: list[tuple[int, int, str]] = []
    exported_count = 0

    for func_name, call in _iter_top_level_calls(tree):
        if func_name == "package":
            edit = _strip_package_default_visibility(content, lines, call)
            if edit is not None:
                edits.append(edit)
        elif func_name in _EXPORTED_CRATE_RULES:
            exported_count += 1
            edit = _set_rule_visibility(call, vis_labels, build_file)
            if edit is not None:
                edits.append(edit)

    if exported_count == 0:
        raise ValueError(
            f"failed to find any exported crate targets in {build_file}"
        )

    for start, end, replacement in sorted(edits, reverse=True):
        lines[start:end] = [replacement] if replacement else []
    return "".join(lines)


def check_per_target_visibility(
    content: str, expected_vis: Sequence[str]
) -> list[str]:
    """Checks that `content` omits `default_visibility` and sets `expected_vis`."""
    try:
        tree = ast.parse(content)
    except SyntaxError as err:
        return [f"failed to parse BUILD.bazel: {err}"]

    expected_list = list(expected_vis)
    expected_fmt = "[" + ", ".join(f'"{v}"' for v in expected_list) + "]"
    errors: list[str] = []
    exported_count = 0
    for func_name, call in _iter_top_level_calls(tree):
        if func_name == "package" and any(
            kw.arg == "default_visibility" for kw in call.keywords
        ):
            errors.append(
                "must not set default_visibility in package(); specify "
                "visibility on individual crate targets instead."
            )
        elif func_name in _EXPORTED_CRATE_RULES:
            exported_count += 1
            name_kw = next(
                (kw for kw in call.keywords if kw.arg == "name"), None
            )
            target_name = (
                name_kw.value.value
                if name_kw is not None
                and isinstance(name_kw.value, ast.Constant)
                and isinstance(name_kw.value.value, str)
                else "<unnamed>"
            )
            vis_kw = next(
                (kw for kw in call.keywords if kw.arg == "visibility"), None
            )
            actual = (
                _string_list_value(vis_kw.value) if vis_kw is not None else None
            )
            if actual != expected_list:
                errors.append(
                    f"target {target_name!r} ({func_name}) must have "
                    f"visibility = {expected_fmt}, found {actual!r}."
                )

    if exported_count == 0:
        errors.append("has no exported crate target to verify visibility on.")
    return errors


def restrict_crate_package(
    build_file: pathlib.Path,
    fuchsia_dir: pathlib.Path | None = None,
) -> None:
    """Restricts a crate's package to //third_party/rust_crates.

    Only the crate aliases and other third-party crates may then depend on the
    crate's targets. Non-vendor `@generated` crates receive explicit per-target
    visibility; `vendor/` crates use `package(default_visibility = ...)`.
    """
    content = build_file.read_text()
    if fuchsia_dir is not None and should_use_per_target_visibility(
        build_file, fuchsia_dir, content
    ):
        new_content = rewrite_per_target_visibility(
            content, [RESTRICTED_TARGET_VISIBILITY], build_file
        )
        if new_content != content:
            build_file.write_text(new_content)
        return
    if _RESTRICTED_DEFAULT_VISIBILITY in content:
        return
    new_content, count = re.subn(
        re.escape(_PUBLIC_DEFAULT_VISIBILITY),
        _RESTRICTED_DEFAULT_VISIBILITY,
        content,
    )
    # Failing loudly matters here for the same reason as in
    # _apply_alias_visibility.
    if count != 1:
        raise ValueError(f"failed to restrict the visibility of {build_file}")
    build_file.write_text(new_content)


def check_package_groups_exist(
    fuchsia_dir: pathlib.Path, visibilities: dict[tuple[str, str], str]
) -> None:
    """Checks that each visibility label names a package_group that exists.

    Aliases are tagged manual, so a missing package_group would otherwise only
    surface when some target that depends on the crate is built.
    """
    build_file = fuchsia_dir / "third_party/rust_crates/BUILD.bazel"
    content = build_file.read_text()
    for label in sorted(set(visibilities.values())):
        name = label.rpartition(":")[2]
        if not re.search(rf'name = "{re.escape(name)}"', content):
            raise ValueError(
                f"{build_file} has no package_group named {name!r}, which "
                "Cargo.toml's group_visibility settings refer to"
            )


def process_one(
    build_file: pathlib.Path,
    fuchsia_dir: pathlib.Path,
    path_overrides: dict[str, str],
    visibilities: dict[tuple[str, str], str] | None = None,
    license_file_overrides: dict[str, str] | None = None,
) -> None:
    """Fixes up one BUILD.bazel file generated by crates_vendor in place.

    Rewrites labels of patched crates to their patched locations, removes
    aliases whose targets don't exist, and restricts the visibility of aliases
    for restricted crates. See the module docstring for details.
    """
    with open(build_file) as f:
        orig_content = f.read()

    # This logic is similar to the one in replacement_func, but it operates on
    # individual labels found within other rules (e.g., in `deps` attributes),
    # rather than on the `actual` attribute of an `alias` rule. If a fix is
    # found, it returns the corrected label.
    def fix_missing_vendor_label(match: re.Match[str]) -> str:
        label = match.group(1)
        parts = label[2:].split(":")
        if len(parts) == 2:
            pkg_path, pkg_name = parts
            full_pkg_path = fuchsia_dir / pkg_path
            if not full_pkg_path.is_dir():
                fixed_path = path_overrides.get(pkg_name) or path_overrides.get(
                    pkg_name.replace("_", "-")
                )
                if (
                    fixed_path is not None
                    and (fuchsia_dir / fixed_path).is_dir()
                ):
                    return f'"//{fixed_path}:{pkg_name}"'
        return match.group(0)

    content = re.sub(
        r'"(//third_party/rust_crates/vendor/[^"]+)"',
        fix_missing_vendor_label,
        orig_content,
    )

    pkg_path_to_vis = get_restricted_crate_packages(
        fuchsia_dir, path_overrides, visibilities or {}
    )

    # Regex to match alias targets.
    # This matches the aliases generated by crate_universe.
    # It captures the entire block and the `actual` attribute.
    alias_block_pattern = re.compile(
        r'(alias\(\s*name\s*=\s*"[^"]+",\s*actual\s*=\s*"([^"]+)"\s*,?.*?\)\s*)',
        re.DOTALL,  # To match newlines.
    )

    def replacement_func(match: re.Match[str]) -> str:
        """Checks if the actual target of an alias exists in the filesystem.
        If the target is a Bazel label pointing to a directory that does not
        exist, the entire alias block is removed. Otherwise, the block is
        updated with any path and visibility overrides.
        """
        full_block = match.group(1)
        actual_target = match.group(2)

        # We are looking for labels like //third_party/rust_crates/vendor/aes-0.8.4:aes
        if actual_target.startswith("//"):
            parts = actual_target[2:].split(":")
            if len(parts) == 2:
                pkg_path, pkg_name = parts
                full_pkg_path = fuchsia_dir / pkg_path
                resolved_pkg_path: str | None = None
                if full_pkg_path.is_dir():
                    resolved_pkg_path = pkg_path
                else:
                    # Look to see if we can fix up the path based on overrides in Cargo.toml
                    fixed_path = path_overrides.get(
                        pkg_name
                    ) or path_overrides.get(pkg_name.replace("_", "-"))
                    if (
                        fixed_path is not None
                        and (fuchsia_dir / fixed_path).is_dir()
                    ):
                        full_block = full_block.replace(pkg_path, fixed_path)
                        resolved_pkg_path = fixed_path
                    else:
                        # Nothing found. Remove the block.
                        return ""

                vis_label = pkg_path_to_vis.get(resolved_pkg_path)
                if vis_label is not None:
                    full_block = _apply_alias_visibility(full_block, vis_label)
                return full_block

        return full_block

    license_override: str | None = None
    if license_file_overrides:
        try:
            rel_pkg = build_file.parent.relative_to(fuchsia_dir).as_posix()
        except ValueError:
            rel_pkg = ""
        license_override = license_file_overrides.get(rel_pkg)

    content = _ensure_license_text(content, build_file.parent, license_override)

    if 'license_text = "license"' in content:
        content = content.replace('":license"', '":license_metadata"').replace(
            'name = "license"', 'name = "license_metadata"'
        )

    new_content = alias_block_pattern.sub(replacement_func, content)
    if should_use_per_target_visibility(build_file, fuchsia_dir, new_content):
        target_vis = expected_per_target_visibility(
            build_file, fuchsia_dir, pkg_path_to_vis
        )
        new_content = rewrite_per_target_visibility(
            new_content, target_vis, build_file
        )
    if new_content != orig_content:
        with open(build_file, "w") as f:
            f.write(new_content)


def main() -> int:
    """Post-processes the BUILD.bazel files passed via --search-dir."""
    parser = argparse.ArgumentParser(
        description="Fix Bazel aliases in crates_vendor generated BUILD.bazel files."
    )
    parser.add_argument(
        "--search-dir",
        required=True,
        type=pathlib.Path,
        nargs="+",
        help="Path to the BUILD.bazel file(s) or directory",
    )
    parser.add_argument(
        "--fuchsia-dir",
        required=True,
        type=pathlib.Path,
        help="Path to the Fuchsia directory",
    )
    args = parser.parse_args()

    build_files: list[pathlib.Path] = []
    for bf in args.search_dir:
        if bf.is_dir():
            build_files.extend(
                sorted(
                    dirpath / "BUILD.bazel"
                    for dirpath, _, filenames in bf.walk(follow_symlinks=True)
                    if "BUILD.bazel" in filenames
                )
            )
        else:
            build_files.append(bf)

    cargo_toml = _load_cargo_toml(args.fuchsia_dir)
    path_overrides = get_rust_package_paths(args.fuchsia_dir, cargo_toml)
    visibilities = get_rust_package_visibilities(args.fuchsia_dir, cargo_toml)
    fuchsia_license_crates = get_rust_fuchsia_license_crates(
        args.fuchsia_dir, cargo_toml
    )
    license_file_overrides = get_rust_license_file_overrides(
        args.fuchsia_dir, cargo_toml
    )
    icu_crates = get_icu_rustc_library_crates(args.fuchsia_dir, cargo_toml)
    icu_pkg_paths = get_icu_rustc_library_crate_packages(
        args.fuchsia_dir, path_overrides, icu_crates
    )
    check_package_groups_exist(args.fuchsia_dir, visibilities)

    for bf in build_files:
        process_one(
            bf,
            args.fuchsia_dir,
            path_overrides,
            visibilities,
            license_file_overrides,
        )

    # Restricted, Fuchsia-licensed, and ICU crates in [patch.crates-io] or
    # vendor/ may live outside --search-dir, so update them explicitly.
    for pkg_path in get_restricted_crate_packages(
        args.fuchsia_dir, path_overrides, visibilities
    ):
        restrict_crate_package(
            args.fuchsia_dir / pkg_path / "BUILD.bazel",
            fuchsia_dir=args.fuchsia_dir,
        )
    for pkg_path in sorted(
        get_fuchsia_license_crate_packages(
            args.fuchsia_dir, path_overrides, fuchsia_license_crates
        )
    ):
        apply_fuchsia_license(args.fuchsia_dir / pkg_path / "BUILD.bazel")
    for pkg_path in sorted(icu_pkg_paths):
        apply_icu_rustc_library(
            args.fuchsia_dir / pkg_path / "BUILD.bazel", icu_pkg_paths
        )

    return 0


if __name__ == "__main__":
    sys.exit(main())
