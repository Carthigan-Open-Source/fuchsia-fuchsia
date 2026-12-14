# BUILD.bazel files

[TOC]

## Overview

The Fuchsia project follows the official Bazel
[BUILD Style Guide][bazel-official-build-style]{:.external}, with a few
exceptions. The guidance on this page is in addition to the
[common Bazel style guide and best practices][common-guide].

For guidance on defining tests in `BUILD.bazel` files and connecting them to
GN, see [Tests and test suites][tests-guide].

This page is part of the
[Bazel style guide and best practices][style-guide-landing-page].

## Selected guidance from the official Bazel BUILD style guide {:#selected-official-guidance}

This section highlights a subset of the official Bazel
[BUILD Style Guide][bazel-official-build-style]{:.external} that is especially
important for Fuchsia `BUILD.bazel` files and frequently comes up in code
review. It is not a replacement for the official guide; refer to the full guide
for additional conventions such as
[file structure][bazel-official-build-style-file-structure]{:.external},
[target naming][bazel-official-build-style-target-naming]{:.external}, and
[formatting][bazel-official-build-style-formatting]{:.external}.

### Prefer DAMP BUILD files over DRY {:#prefer-damp-build-files-over-dry}

As stated in the official guide's
[Prefer DAMP BUILD files over DRY][bazel-official-build-style-damp]{:.external}
section, `BUILD.bazel` files should favor **DAMP** ("Descriptive and Meaningful
Phrases") over **DRY** ("Don't Repeat Yourself").

`BUILD.bazel` files are declarative build configurations rather than tested
application code, and they must be read and updated by both engineers and
automated tools. Explicit, self-contained target declarations are preferable to
abstractions that hide target names or dependency graphs.

For Fuchsia-specific nuances on sharing lists or defining macros, see
[Local variables for lists of source files and dependencies][common-local-vars]
and
[Consider whether new macros and functions are appropriate][rules-macros-damp].

### Avoid list comprehensions for generating targets {:#avoid-list-comprehensions}

Following the official guide's
[Avoid list comprehensions][bazel-official-build-style-list-comprehensions]{:.external}
section, do not use list comprehensions in a `BUILD.bazel` file to generate
targets. Declare each target explicitly with a separate top-level rule or macro
call and a literal `name` parameter.

List comprehensions are still permitted when computing values for local
variables or target attributes (for example, transforming a list of flags), as
long as they do not construct target labels dynamically (see
[Prefer literal strings for labels][common-prefer-literal-strings]).

Generating targets with list comprehensions reduces:

* **Discoverability:** Because generated targets do not have literal `name`
  attributes in the file, engineers and code search cannot find a target by
  name.
* **Maintainability and tooling support:** Humans and automated refactoring
  tools cannot reliably inspect, modify, or migrate targets generated inside
  list comprehensions.

**Good:**

Declare each target explicitly, using a shared local list variable when large
`srcs` or `deps` lists must stay in sync:

```bazel
_CORE_SRCS = [
    "core.cc",
]

fx_cc_library(
    name = "core",
    srcs = _CORE_SRCS,
    defines = ["MODE=alpha"],
    deps = [":headers"],
)

fx_cc_library(
    name = "core_beta",
    srcs = _CORE_SRCS,
    defines = ["MODE=beta"],
    deps = [":headers_beta"],
)
```

If a target genuinely requires a macro to encapsulate repetitive configuration:

* Define the macro in a `.bzl` file next to the `BUILD.bazel` file with private
  [load visibility][bzl-load-visibility] (`visibility("private")`).
* Have the macro create a single named target.
* Invoke the macro explicitly once per target with a literal `name = "..."`
  argument.

**Avoid:**

```bazel {:.devsite-disable-click-to-copy}
_MODES = {
    "": "alpha",
    "_beta": "beta",
}

[
    fx_cc_library(
        name = "core" + suffix,
        srcs = ["core.cc"],
        defines = ["MODE=" + mode],
        deps = [":headers" + suffix],
    )
    for suffix, mode in _MODES.items()
]
```

### Prefer literal strings for target names and labels {:#prefer-literal-strings}

Following the official guide's
[Prefer literal strings][bazel-official-build-style-literal-strings]{:.external}
section, always use a literal string for a target's `name` attribute in a
`BUILD.bazel` file rather than string concatenation (`+`) or formatting (`%`).
Computed target names belong only inside `.bzl` macros.

For target and `.bzl` file labels (which applies to both `BUILD.bazel` and
`.bzl` files), see
[Prefer literal strings for labels][common-prefer-literal-strings].

**Good:**

```bazel
fx_cc_library(
    name = "foo_lib",
    srcs = ["foo.cc"],
)
```

**Avoid:**

```bazel {:.devsite-disable-click-to-copy}
_NAME = "foo"

fx_cc_library(
    name = "%s_lib" % _NAME,
    srcs = ["foo.cc"],
)
```

## Visibility

### Avoid package default_visibility {:#avoid-package-default-visibility}

Prefer specifying visibility for each target that must be accessible outside
the package rather than declaring package `default_visibility`. In general,
`BUILD.bazel` files are easier to understand when the visibility is specified
in the target definition. Also, using `default_visibility` means that private
targets default to some level of public visibility.

`default_visibility` should only be used in the rare cases where every target
within a `BUILD.bazel` file, now and in the future, should have the same
visibility. This means there are no private helper targets defined in the
`BUILD.bazel` file. An example might be when many widgets are defined and they
all need to be visible to the widget loader or widget tests in another package
(directory).

Do not use `default_visibility`
[for `//visibility:public`][bazel-official-build-style-visibility]{:.external}
and other broad visibility such as `//:__subpackages__` or
`//src:__subpackages__` _\[<span style="color:red">SHAC error</span>\]_.

In GN terms, using `default_visibility = [...]` in a `BUILD.bazel` file is the
equivalent of putting `visibility = [...]` at the top of a `BUILD.gn` file. In
both cases, you would then need to be sure to specify private `visibility` for
each internal target.

### Target visibility {:#target-visibility}

#### Overview

In Bazel:

* Visibility is at the package (directory) level. It is not possible to limit
  visibility to a specific target, either in the same package or another.

  * If this is desired, consider refactoring targets into subdirectories, which
    can be referenced separately.

* Targets are package private by default, meaning they are visible to other
  targets in the same package (`BUILD.bazel` file).

  * This is equivalent to `visibility = [ ":__pkg__" ]`.

  * While visibility can be expanded (see below), it is not possible to prevent
    use by other targets in the same package (`BUILD.bazel` file).

    * If this is desired, consider refactoring the other targets into a
      subdirectory.

* [Target `visibility`][bazel-target-visibility]{:.external} must be specified
  in order for them to be accessible outside the package (directory) where they
  are defined.

##### For those familiar with GN

* Bazel targets are private by default whereas in GN they are public by
  default.

  * The default visibility in a `BUILD.bazel` file is the equivalent of putting
    `visibility = [":*"]` at the top of every `BUILD.gn` file.

* `...:__pkg__` is equivalent to `"...:*"`

* `...:__subpackages__` is equivalent to `".../*"`

* In Bazel, targets are always visible to other targets in the same package
  (directory), and this cannot be changed.

  * In GN, this is equivalent to `visibility` always including `":*"`.

  * When `bazel2gn` is used on a `BUILD.bazel` file with targets that depend on
    each other, you may need to explicitly add `":__pkg__",` to `visibility` in
    the `BUILD.bazel` file even though it is not required for Bazel.

    * When adding such entries, add a comment referring to `bazel2gn` so that
      these can be removed when the GN targets are removed.

#### Use appropriate visibility for each target

Each target's `visibility` should be scoped as tightly as possible.

[Do not use public visibility][do-not-use-public-visibility]
(`"//visibility:public"`) _\[<span style="color:red">SHAC error</span>\]_. For
very common targets that are truly intended to be used across the code base,
`"//:__subpackages__"` is the appropriate string.
However, prefer specifying a few top-level directories (e.g.,
`["//sdk/lib:__subpackages__", "//src:__subpackages__"]`).

[Use `__pkg__` and `__subpackages__` as
appropriate.][bazel-official-build-style-visibility]{:.external}

If package or private visibility is desired, omit the `visibility` attribute as
this is the default.

Note: This exception does not apply to legacy macros where
`visibility = ["//visibility:private"]`
[must be specified][specify-visibility-legacy-macros].

### Always specify visibility for types that are public by default {:#always-specify-visibility-for-types-that-are-public-by-default}

`config_setting()` and `exports_files()` support visibility like any other
target except that they are public by default. Always specify `visibility`
_\[<span style="color:red">SHAC error</span>\]_ for these even though Bazel does
not require it.

## target_compatible_with {:#target-compatible-with}

### Host targets {:#target-compatible-with-host-targets}

Host targets (such as host tools, host tests, and host-only libraries) should
specify `target_compatible_with = HOST_OS_CONSTRAINTS` (loaded from
`//build/bazel/platforms:constraints.bzl`). This restricts compatibility to the
host operating system independent of the CPU architecture, which allows
developers to cross-compile tools and is necessary for host tools in the IDK
and their dependencies.

`HOST_CONSTRAINTS` from `@platforms//host:constraints.bzl` should not be used
_\[<span style="color:red">SHAC error</span>\]_ except by the Build team in very
rare cases.

<!-- Reference links -->

[bazel-official-build-style]: https://bazel.build/build/style-guide
[bazel-official-build-style-damp]: https://bazel.build/build/style-guide#prefer-damp-build-files-over-dry
[bazel-official-build-style-file-structure]: https://bazel.build/build/style-guide#file-structure
[bazel-official-build-style-formatting]: https://bazel.build/build/style-guide#formatting
[bazel-official-build-style-list-comprehensions]: https://bazel.build/build/style-guide#list-comprehensions
[bazel-official-build-style-literal-strings]: https://bazel.build/build/style-guide#literal-strings
[bazel-official-build-style-target-naming]: https://bazel.build/build/style-guide#target-naming
[bazel-official-build-style-visibility]: https://bazel.build/build/style-guide#visibility
[bazel-target-visibility]: https://bazel.build/concepts/visibility#target-visibility
[bzl-load-visibility]: bzl_files.md#load-visibility
[common-guide]: common.md
[common-local-vars]: common.md#local-variables-for-lists-of-source-files-and-dependencies
[common-prefer-literal-strings]: common.md#prefer-literal-strings
[do-not-use-public-visibility]: common.md#do-not-use-public-visibility
[rules-macros-damp]: rules_macros.md#consider-whether-new-macros-and-functions-are-appropriate
[specify-visibility-legacy-macros]: rules_macros.md#specify-visibility-for-all-targets-defined-by-legacy-macros
[style-guide-landing-page]: README.md
[tests-guide]: tests.md
