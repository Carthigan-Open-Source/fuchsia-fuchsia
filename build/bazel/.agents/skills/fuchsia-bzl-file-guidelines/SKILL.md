---
name: fuchsia-bzl-file-guidelines
description: >
  Fuchsia Starlark .bzl file load visibility, private symbol naming, vendor
  visibility restrictions, and file naming conventions. Use for authoring,
  modifying, or code-reviewing .bzl files except as noted below. Do NOT use
  for changes without .bzl files, vendored or upstream third-party Bazel
  files, or as a standalone review orchestrator (use /review). See
  build/bazel_sdk/.agents/skills/fuchsia-bazel-sdk-guidelines/SKILL.md for
  //build/bazel_sdk/.
---

# Fuchsia .bzl file guidelines

Apply these rules when authoring, modifying, or reviewing `.bzl` files (outside
`//build/bazel_sdk/` and vendored or generated `third_party/` directories). This
skill distills the [.bzl files style guide][bazel-bzl] and complements
[fuchsia-bazel-guidelines](/build/bazel/.agents/skills/fuchsia-bazel-guidelines/SKILL.md)
(common Bazel conventions) and
[fuchsia-bazel-rules-and-macros-guidelines](/build/bazel/rules/.agents/skills/fuchsia-bazel-rules-and-macros-guidelines/SKILL.md)
(defining rules, macros, providers, and functions).

> [!IMPORTANT]
> **`vendor/google/` new-files-only scope (temporary):** For files under
> `vendor/google/`, apply these guidelines only to **new** `*.bzl` files. Do
> **not** flag or enforce these conventions when editing pre-existing
> `vendor/google/` files.

- Files under `//build/bazel_sdk/` follow separate SDK conventions covered by
  [fuchsia-bazel-sdk-guidelines](/build/bazel_sdk/.agents/skills/fuchsia-bazel-sdk-guidelines/SKILL.md).

## Load visibility

- **Always call `visibility(...)` in every `.bzl` file:** Unlike GN `.gni`
  files, Bazel `.bzl` files have unrestricted load visibility unless
  `visibility(...)` is called. Every `.bzl` file must explicitly declare load
  visibility at the top level (SHAC error):
  - Use `visibility("private")` for `.bzl` files not intended to be loaded
    outside their own package (or place internal `.bzl` files in a `private/`
    subdirectory when a package mixes public and private `.bzl` files).
  - Otherwise, pass an explicit package list `visibility([...])` scoped as
    tightly as practical (for example, `["//src/...", "//sdk/lib/..."]`). Use
    `"//..."` only for genuinely codebase-wide helpers.
- **Never use public load visibility:** Do not call `visibility("public")`
  outside `//build/bazel_sdk/*rules*/...` (SHAC error).
- **Load visibility path syntax differs from target visibility:**
  - `"//path/to/pkg"` grants load access only to that package (the `.bzl`
    equivalent of target visibility `"//path/to/pkg:__pkg__"`).
  - `"//path/to/pkg/..."` grants load access to that package and all of its
    subpackages (the equivalent of `"//path/to/pkg:__subpackages__"`).
  - Negative visibility specs are **not** supported in `.bzl` load
    `visibility(...)` (even via `package_group`).
- **Vendor load visibility restrictions:** Public `fuchsia.git` `.bzl` files
  (outside `//vendor/`) must never name vendor subpaths or partner names in
  `visibility([...])` (SHAC error); consult
  `//scripts/shac/bazel_lint/checks/visibility_utils.py` if you need vendor
  visibility in `fuchsia.git`. Files under `//vendor/` may reference
  `//vendor/...` subpaths in `visibility([...])`.

## Symbol visibility and file naming

- **Prefix file-private symbols with `_`:** Prefix helper functions, constants,
  providers, and internal rules with a leading underscore (`_`) so other files
  (even in the same directory) cannot `load()` them.
- **Never create `defs.bzl` grab-bag files:** Do not define or re-export
  unrelated symbols from a generic `defs.bzl` file. Limit exported symbols per
  `.bzl` file to cohesive definitions that belong together, and name each `.bzl`
  file descriptively after the rule, macro, or concept it exports (such as
  `fx_cc_library.bzl`).

## Review severity

When reviewing `.bzl` files against these guidelines, distinguish **`blocking`**
defects (Gerrit Checks `WARNING`) from **`suggestion`** / hygiene notes (Gerrit
Checks `INFO`):

- **`blocking` (Gerrit Checks `WARNING`):** SHAC-enforced errors (missing
  top-level `visibility(...)`, calling `visibility("public")` outside
  `//build/bazel_sdk/*rules*/...`, vendor subpath or partner name leaks in
  public `fuchsia.git` `.bzl` files) and load-time Bazel errors such as invalid
  negative load visibility specs.
- **`suggestion` / hygiene (Gerrit Checks `INFO`):** Overly broad load
  `visibility([...])` (such as `"//..."` when a tighter package list suffices),
  missing leading `_` on file-private helpers, and `defs.bzl` grab-bag naming or
  organization.

## Verification workflow

Format and run SHAC static checks (`fx lint`, including
`bazel_bzl_require_load_visibility` and `bazel_load_visibility`) from the
modified repository root before committing:

```posix-terminal
fx format-code
fx lint
fx build
```

[bazel-bzl]: /docs/development/languages/bazel/style/bzl_files.md
