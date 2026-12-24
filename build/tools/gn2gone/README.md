<!--* freshness: { reviewed: '2026-11-06' } *-->

# gn2gone

## Overview

`gn2gone` finds directories whose [`bazel2gn`](../bazel2gn/README.md)-synced
GN targets are no longer used by GN. For every other directory, it explains
what still uses them. It can also unsync ready directories.

During the GN-to-Bazel migration, `bazel2gn` copies targets from
`BUILD.bazel` into `BUILD.gn` below the line
`## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##` so that GN targets can
keep depending on them. Once nothing in GN depends on those copies, the
directory can stop syncing: the GN copy goes away, and the Bazel targets stay.

`gn2gone` works for every build configuration at once. It never runs
`gn gen`. Instead, it parses every `.gn` and `.gni` file in the checkout with
GN's own parser (`gn format --dump-tree=json`), which reads files without
evaluating them, and resolves every string literal that could be a label.
Because inactive `if` branches and files that no product loads are still
parsed, a reference that exists in any configuration is found.

### Commands

```bash
# Report every sentinel directory, closest-to-ready blocked directories first.
# Follows blockers through dead hand-written GN code and lists glue that
# BUILD.bazel already defines by default (pass --follow=false to disable).
gn2gone --fuchsia_dir "$FUCHSIA_DIR" scan [-v] [--follow=false] [--json]

# Also rank the root blockers of live BLOCKED directories.
gn2gone scan --rank

# Where is a synced target (or any synced target in a directory) still used?
# Blockers whose source is dead GN code are annotated in text and --json output.
gn2gone query //sdk/fidl/fuchsia.nand:fuchsia.nand
gn2gone query //tools/lib/color

# Find hand-written empty GN test groups and their static/dynamic callers.
gn2gone empty-groups [--json]

# Unsync READY directories (all of them, or the ones listed; --waves repeats
# until no READY directories remain). Edits the working tree only; review,
# then commit each repository yourself. --dry-run prints the edits instead.
gn2gone unsync //sdk/fidl/fuchsia.nand
gn2gone unsync --waves
gn2gone unsync --dry-run
```

`-o <file>` writes any command's report (for example `scan --json`) to a file
instead of stdout, which keeps it clean of `fx bazel run`'s own output.

Build and run with Bazel:

```bash
fx bazel run --config=host //build/tools/gn2gone -- --fuchsia_dir "$FUCHSIA_DIR" scan
```

### Directory states

| State | Meaning |
|---|---|
| `READY` | Nothing in GN references the synced targets, except test groups (`group("tests")` / `group("*_tests")` / `group("*-tests")`, but not `ctf-tests`, `bootfs-tests`, `kernel-tests`, or `phys-tests`, whose entries release archives and boot images collect) whose tests are also run through a `bazel_test_suite()`, or the synced sections of the other directories of its cycle unit (see below). |
| `BLOCKED_DUAL_TESTED` | No GN consumers, but synced tests here (run by GN test groups, or synced while their GN package is still `# @bazel2gn:skip`) test code that GN still builds: a hand-written library above the sentinel here, or a synced or hand-written target in a related directory (an ancestor directory, e.g. `//lib/foo` for `//lib/foo/tests`, or a sibling or `zircon/system/ulib/<name>` pair of a test-only directory, including via an above-sentinel forwarding `group`), or a non-test synced target in a descendant directory that the tests reach, directly or through a test helper there (e.g. `//lib/foo/cpp:impl` via `//lib/foo/cpp:unittests` for `//lib/foo`). Directories with a synced non-private library of their own aren't checked. Per the dual-run decision, GN test copies are removed together with the GN copy of the code under test, not before. |
| `BLOCKED_TESTS_UNWIRED` | No GN consumers, but a synced test that a GN test group runs isn't run by any `bazel_test_suite()`, or a synced test group is how GN reaches hand-written GN tests (listed as `(GN-only, via :<group>)`). Unsyncing would silently drop them from CQ. |
| `EMPTY_SENTINEL` | Nothing is synced below the sentinel (e.g. every rule is `# @bazel2gn:skip`), so there's nothing to unsync. |
| `BLOCKED` | GN still references synced targets. `-v` or `query` lists each reference. |
| `BLOCKED_BY_DEAD_GN` | (Reported by `scan` by default; omit with `--follow=false`.) `BLOCKED`, but every blocker comes, directly or through other blocked synced directories, from hand-written GN code that nothing live references (and at least one dead hand-written target is on the chain; directories blocked only by `READY` directories stay `BLOCKED` for `unsync --waves`). Lists every dead target reached backward along the chain with a confidence: `high` for libraries, components, and `bootfs_files_for_assembly`, which nothing builds on its own; `medium` for `testonly` groups, which `fx build`, `fx test`, or infra may still name. Delete the dead code together with the unsync. |

By default (unless `--follow=false` is passed), `scan` also lists live `BLOCKED`
directories blocked only by their own
hand-written targets above the sentinel when `BUILD.bazel` defines all of
them (`glue_in_bazel`, skipping Bazel rules that import `@gn_targets//` back
from GN), with their GN consumers to repoint to the Bazel targets. `scan --rank` follows each live `BLOCKED` directory's blockers
through other blocked synced directories to its root blockers (hand-written
targets, `BUILD.gn` file scopes, `.gni` variables, or synced directories that
stay synced) and lists the roots that block the most directories, alone and
in total.

**Cycle units.** Synced directories that are blocked only by each other's
synced sections (a cycle with no blocker from outside it) can't wait for each
other. `scan` checks them as one unit: their synced sections are removed
together, so references from them don't block, and the dual-test and wiring
checks treat every member's synced targets as leaving GN. If every member
passes, each is `READY` and lists the others (`unit` in `--json`); otherwise
all stay `BLOCKED`. `unsync` only unsyncs a unit whole.

A `READY` directory is unsynced in one of two ways:

*   `DELETE_BUILD_GN`: nothing but `import()`s, `assert()`s, and test groups
    would remain above the sentinel, so `BUILD.gn` is deleted. Entries pointing
    at its test groups in parent test groups are removed.
*   `STRIP_BELOW_SENTINEL`: hand-written targets remain above the sentinel, so
    only the sentinel line and everything below it are removed, along with
    test group entries (in this or any other directory) for its synced tests.

Without the sentinel, `bazel2gn` no longer finds the directory, so the next
`fx bazel2gn` does not recreate the GN targets. `unsync` also strips
`# @bazel2gn:` comment annotations and GN-conversion-only macro attributes
(such as `gn_output_name` and `public_configs`) from the unsynced directory's
`BUILD.bazel`.

`unsync` doesn't clean up everything an unsync leaves behind. It lists these
as follow-ups to review: test groups whose every entry it removed (flagging
bare-directory list callers that may form dynamic `":<name>"` references),
private (`visibility = [ ":*" ]`) targets above a stripped sentinel that only
the stripped targets used, `"//dir:*"` patterns that name a deleted `BUILD.gn`
(annotating generated files with their `DO NOT EDIT` / `@generated` header),
and `BUILD.bazel` prose comments that mention `GN`/`bazel2gn` or sat above a
stripped annotation or attribute.

### Known limits

*   **Direct references in `query` (with dead-GN annotations).** `query` shows
    who directly references a synced target, annotating blockers whose source is
    dead GN code (directly or through dead synced directories) without flagging
    `unsync`-managed test-group cleanup entries. Use `gn refs` for a specific
    build configuration, or query the referencer if it is synced too. `scan`
    (by default, disabled with `--follow=false`) and `scan --rank` follow
    references transitively without `gn gen`: a hand-written target is live if it may
    be built on its own (anything but a library, component,
    `bootfs_files_for_assembly`, or `testonly` group) or a live target,
    file scope, `.gni`/`.gn` file, or template references it. Targets in
    loops, templates, or the root `BUILD.gn`, or without a literal name,
    are always live. Dynamic labels resolve as in `scan`, so strings with an
    empty or too broad static start keep nothing live.
*   **Labels built at evaluation time.** A label written in pieces
    (`"//sdk/lib/$name"`, `"//tools/" + x`, `"//sdk/fidl/fuchsia.$x"`) blocks
    every sentinel directory whose path starts with the static text, up to 50
    directories. All static operands at the start of a `+` chain count
    (`"//a/" + "b/" + x` starts with `//a/b/`). The static text after the
    last dynamic part narrows that, before the 50-directory cap: if it has a
    `:`, the directory must end with the text before the `:` (`"//vendor/" +
    x + "/build/testing/isolated:allowlist"` only blocks
    `//vendor/*/build/testing/isolated`); otherwise, if it has a `/`, the
    directory must contain it after the static start. This assumes the
    dynamic part holds no `:`. If only the target name is dynamic
    (`"//dir:$x"`), it blocks
    that directory. Relative labels with a dynamic part (`"sub/$x:tests"`,
    `"tests/" + name`) are handled the same way, relative to the containing
    file. In those, a variable that the same file definitely assigns before
    the use (on every file-scope path, only with `=`, not in a target,
    template, `declare_args()`, `set_defaults()`, or loop, not with `+=`,
    not as a `foreach` variable, with no `forward_variables_from()` outside
    templates, and for non-`_` variables with no later `import()`) is
    replaced by each of its values, outside templates:
    `crashpad_buildconfig.gni`'s
    `"../../../$_mini_chromium_source_root"` no longer blocks every
    `//third_party` directory. Imports aren't followed. A string that starts with the dynamic part (`"$foo"`,
    `"$dir:bin"`), or that is appended to an existing value (`x += ".$suffix"`,
    `out += "." + ext`, `dir + ":tests"`; absolute labels excepted), can't be
    placed and blocks nothing; when it iterates over a
    list of directories, the list's entries cover it: a bare directory
    (`"efi"`, `"//dir"`) outside a `deps`/`public_deps`/`data_deps` list blocks
    every synced target in that directory, not just its default target, except
    when it is in a file-scope variable in a `BUILD.gn` (not `.gni`) assigned
    once unconditionally to a list of string literals, in a file without
    `forward_variables_from`, whose every use is a variable or `+` list
    expression assigned/appended to a target's `deps`/`public_deps`/`data_deps`
    or `foreach(item, var)` appending the item or static `:target` suffixes
    (with optional trailing `(toolchain)`) to those attributes (allowing `if`
    and nested `foreach` whose condition/list does not mention `item`). Those
    entries resolve to the union of the referenced target names. Any mutation
    (`+=`/`-=`), reassignment, conditional or target-local assignment,
    subtraction (`-`/`-=`), `import()` between assignment and use of a non-`_`
    variable, indexing, interpolation, or other unhandled use keeps the
    all-targets fallback. A
    string like `"//$x"` (empty prefix) or one whose static text matches more than 50 sentinel
    directories blocks nothing either; `scan` prints how many there are
    (`-v` and `--json` list them). Labels starting with a
    variable assigned a `"//..."` literal in `//.gn` (such as pigweed's
    `$dir_pw_third_party_fuchsia`) are substituted.
*   **Relative labels in `.gni` files** are resolved against the `.gni`'s
    own directory. GN evaluates a `.gni` in the importing `BUILD.gn`'s
    directory, which is almost always the same (e.g.
    `//src/developer/ffx/lib/ffx_libraries_list.gni` lists subdirectory names
    that the `BUILD.gn` next to it uses as labels). A `.gni` imported from
    another directory with relative labels in it is not modeled.
*   **References outside GN files** (scripts, JSON manifests) aren't seen. CQ
    on the unsync change catches those.
*   **Chains between synced directories.** If synced directory `A` is used
    only by synced directory `B` (including a test group bazel2gn generated
    from a Bazel `test_suite`), `A` is `BLOCKED` in a single `scan` pass until
    `B` is unsynced: `gn2gone` never edits another directory's below-sentinel
    section, because bazel2gn owns it. Pass `unsync --waves` to peel waves
    repeatedly until no `READY` directories remain, or unsync `B` and run
    `scan` again. Cycles are handled as units (see "Directory states").
    `--dry-run` can't preview later waves, which are planned from the
    previous wave's edits; point `--fuchsia_dir` at a scratch copy instead.
*   **Test wiring is approximate.** A test counts as wired if a
    `bazel_test_suite()`'s `tests` covers it, and no `exclude_tests` entry of
    the same target matches it. A recursive pattern (`//pkg/...`)
    covers every rule in or below `pkg` except those tagged `manual`. A label
    (`//pkg:name`) covers that rule and what it names in the same package.
    `fx gen` only picks `host_test` and `fx_test` rules, but `gn2gone` can't
    see rule kinds behind macros, so any covered rule counts. It also only
    sees a literal `tags = ["manual"]` on the top-level call, and ignores it
    on `host_rustc_test`, `host_go_test`, and `host_cc_test`: those put
    `tags` on the inner test binary, not on their `host_test()`, so `fx gen`
    still runs them. For a GN test group entry that runs on host (see
    below), the covered Bazel rule must be host-only (a `host_*` /
    `wrap_host_*` macro, `golden_test`, `python_mobly_test`, the `<name>_test`
    that `with_host_unit_tests = True` defines, or
    `target_compatible_with = HOST_*`), or a covered host-only rule in the
    same package must name it. The deprecated `host_tests` /
    `target_tests` are followed through `test_suite`s and same-package
    strings in `BUILD.bazel`, and host and device are checked separately: a
    GN test group entry with `($host_toolchain)`, or in or of an
    `if (is_host)` block, needs `host_tests`; any other entry needs
    `target_tests`. A GN test group entry naming an `alias`, or a
    `test_suite` with a literal `tests` list and no `tags`, counts as wired
    if everything behind it is. A test that a reached rule only builds (e.g.
    lists in `data`) also counts as wired, even if no `bazel test` runs it.
*   **Parse errors make results incomplete.** If any GN file fails to parse,
    `scan` and `query` report it and exit non-zero, `scan --json` lists it
    under `parse_errors`, and `unsync` refuses to run.

## Interface

*   [`cmd/main.go`](./cmd/main.go): CLI with `scan`, `query`, `empty-groups`,
    and `unsync`.
    Flags: `--fuchsia_dir` (default `$FUCHSIA_DIR`), `--gn_bin` (default: the
    prebuilt under `--fuchsia_dir`), `--json`, `-o`, `-v`, `--follow` (default
    true), `--rank`, `--waves`, `--dry-run`, `--workers`, `--batch`.
*   [`load.go`](./load.go): `Load()` lists GN files, parses them, and builds
    the `Index`.
*   [`gnast.go`](./gnast.go): `ParseFiles()` runs `gn format --dump-tree=json`
    in parallel batches; `Node` is the parse tree.
*   [`index.go`](./index.go): `IndexFile()` extracts `Target`s and `Literal`s
    (with enclosing target, attribute, and region: above/below the sentinel,
    external `BUILD.gn`, `.gni`, `.gn`).
*   [`baredir.go`](./baredir.go): `analyzeBareDirLists()` and
    `FileIndex.bareDirTargets()` resolve simple same-file bare-directory list
    variables to their referenced target suffixes.
*   [`resolve.go`](./resolve.go): `Resolver` maps literals to sentinel
    directories and targets (`Ref`, with `How` and `Tier`).
*   [`testwiring.go`](./testwiring.go): `TestWiring` computes which Bazel
    targets `bazel_test_suite()`s run.
*   [`scan.go`](./scan.go): `Index.Scan()`, `ScanAll()` (with cycle units),
    `Query()`; `DirReport`, `Reference`, `State`, `Mode`.
*   [`emptygroups.go`](./emptygroups.go): `Index.EmptyGroups()`, `EmptyGroup`
    (read-only discovery of hand-written empty test groups and their callers).
*   [`liveness.go`](./liveness.go): `Index.Follow()` (enabled by default in
    `scan`, disabled with `--follow=false`, plus `--rank`) and dead-blocker chain
    annotation for `Query()`: `DeadTarget`, `GlueTarget`, `RootBlocker`.
*   [`unsync.go`](./unsync.go): `Index.PlanUnsync()`, `Plan.Apply()`,
    `Plan.EditLines()`, and `UnsyncWaves()`.

## Invariants

*   **No false READY over a missed reference.** When a string might name a
    synced target, it blocks. Only these are exempt: references from the
    directory's own below-sentinel section (or its cycle unit's), Bazel labels (`bazel_target`,
    `bazel_targets`, `bazel_test_suite`'s `tests` / `exclude_tests` /
    `host_tests` / `target_tests`), and entries for synced tests in hand-written
    test groups (not below another sentinel) whose tests are wired.
*   **The same directories as bazel2gn's discovery are scanned**
    (`out/`, `prebuilt/`, `.git`, and vendored Go and Rust sources are
    skipped), so sentinel directories are exactly the ones bazel2gn syncs.
    The few `prebuilt/` BUILD.gn files GN loads come from CIPD packages and
    don't reference synced targets.
*   **Keep GN-built code tested in GN.** Following
    `//docs/development/build/bazel_concepts/tests.md` ("Tests in both build
    systems" and "Remove the GN copy with the library"), a directory whose
    synced tests test code that GN still builds stays synced
    (`BLOCKED_DUAL_TESTED`). "Code under test" is approximated as a
    hand-written library above the sentinel in the same directory, or synced
    or hand-written targets the tests depend on in an ancestor directory (or,
    for a directory with only tests, a sibling directory or
    `zircon/system/ulib/<name>` pair), plus non-test synced targets in a
    descendant directory that the tests reach through descendant synced
    sections and that GN references from elsewhere. A directory with
    its own library (a synced non-test library target that isn't
    `visibility = [ ":*" ]`) is assumed to test that library and isn't
    checked, and shared test frameworks (such as gtest_main) don't count.
*   **Never drop tests silently.** CQ catches build breaks but not lost test
    coverage, so a directory is only `READY` if every synced test its GN test
    groups run also runs through a `bazel_test_suite()`, and no synced test
    group it unsyncs is how GN reaches a hand-written GN target.
*   **A `test_suite` only counts as "every test in the package"** when its
    `tests` is missing or a literal `[]` and it has no `tags` filter, and even
    then tests tagged `manual` are excluded, as in Bazel. A non-literal
    `tests` (a variable) reaches only the labels written in it. Such a suite
    in a package that a recursive pattern covers is wired only if no exclude
    of the same target matches anything in that package.
*   **Sentinel handling is shared with `bazel2gn`.** The sentinel string and
    the directories skipped during discovery come from
    `//build/tools/bazel2gn:bazel2gn_lib` (`SentinelComment`,
    `SkipDiscovery`); don't copy them.
*   **Synced target names come from `BUILD.gn`,** not from re-running
    `bazel2gn`'s conversion: the below-sentinel section is what GN sees, and
    `bazel2gn`'s shac check keeps it in sync with `BUILD.bazel`.
*   **Deterministic output.** All reports and references are sorted.

## Side Effects

*   `scan`, `query`, and `empty-groups` only read files. They exit non-zero if
    any GN file fails to parse. They start `gn` subprocesses
    (`--workers` at a time) and read `BUILD.bazel` files for test wiring.
*   `unsync` deletes or rewrites `BUILD.gn` files, removes lines from parent
    test groups, strips `@bazel2gn:` annotations and GN-only macro attributes
    from unsynced `BUILD.bazel` files, and runs `gn format` on the edited GN
    files (`--waves` repeats `Load` + `PlanUnsync` + `Apply` until nothing is
    `READY`). It prints follow-ups it doesn't edit (see "Directory states"). It
    checks every edit before writing any file, and refuses a GN list entry that
    shares its line with other code. It never runs `git`, except
    `git rev-parse --show-toplevel` to group touched files by repository.

## Verification

```bash
fx bazel test --config=host //build/tools/gn2gone:gn2gone_tests
fx bazel run --config=host //build/tools/gn2gone -- --fuchsia_dir "$FUCHSIA_DIR" scan
```
