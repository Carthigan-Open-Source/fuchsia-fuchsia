# `gn2gone` AI Agent Guide (`//build/tools/gn2gone`)

Read [`README.md`](./README.md) first: it defines the commands, the directory
states, the known limits, and the invariants. This file is for agents changing
the tool.

## 1. Design Principles

-   **Conservative by default.** A string that might name a synced target
    blocks the directory. Add an exemption only when data from a real `scan`
    shows a recurring false blocker, and add a fixture for it.
-   **Parse, don't evaluate.** All GN input comes from
    `gn format --dump-tree=json`. Don't add `gn gen`, `gn desc`, or anything
    else tied to a build configuration: the point is to cover every
    configuration.
-   **Reuse `bazel2gn`, don't fork it.** Sentinel string and discovery skips
    come from `//build/tools/bazel2gn:bazel2gn_lib`. If you need more from
    `bazel2gn`, export it there.
-   **YAGNI.** These were deliberately left out of v1 and need data before
    being added: disposable test wrapper classification, passive-attribute
    exemptions (`visibility`, `assert_no_deps`), multi-config
    `gn gen` checks, and automatic commits. The design history is in the
    `gn2gone` concept brief (Revision 4) linked from the change that added
    this tool. Later additions and the data behind them (2026-12-20 tip, 59
    READY before them, 72 after): cycle units (9
    directories in 4 cycles READY; `--waves` can't break a cycle), trailing
    literals and same-file substitution (35 `//third_party` directories lost
    a false blocker from `crashpad_buildconfig.gni`, 3 became READY, and
    `test_spec.gni`'s 2 `//vendor/` strings are no longer unattributed),
    `-tests` groups (see Pitfalls), and `unsync --dry-run` / `-o` (trying waves
    needed a scratch tree, and `fx bazel run` output broke JSON parsing).
    The read-only `scan --follow` / `--rank` came from a prototype that
    predicted 25 unsyncable directories behind dead GN code, all READY after
    removing it; at the tip `--follow` finds 34 (8 high, all stale bootfs
    glue, and 26 medium), `--rank` puts `//src/developer/ffx/tools`
    first (sole root of 73 directories), and 19 directories are blocked only
    by glue that BUILD.bazel already defines. `unsync --delete-dead` (also
    deleting the dead code) is not built: deleting hand-written code needs a
    human check of infra and `--with` uses.

## 2. Pipeline

1.  `ListGNFiles` ([`load.go`](./load.go)) walks the checkout with
    `bazel2gn.SkipDiscovery`.
2.  `ParseFiles` ([`gnast.go`](./gnast.go)) parses files in batches. If any
    file in a batch can't be read or parsed, gn fails the whole batch with no
    output, so the batch is retried one file at a time.
3.  `IndexFile` ([`index.go`](./index.go)) records targets and string
    literals, then runs `analyzeBareDirLists` ([`baredir.go`](./baredir.go))
    to resolve simple same-file bare-directory list variables. A target is a
    call with a block, at any depth of `if`/`else`, outside another target. A
    scope literal (`foo = { ... }`) is not a target.
4.  `Resolver.Resolve` ([`resolve.go`](./resolve.go)) handles toolchain
    suffixes, absolute / relative / `:local` labels, `//.gn` variable
    substitution, and dynamic prefixes (matched by plain string prefix, so a
    dynamic part may continue a path component). A `+` chain is read from
    `Literal.Expr` (the whole chain rendered on its leftmost literal), and the
    static text after the last dynamic part narrows the directories
    (`tailMatches`). Relative dynamic strings substitute same-file variables
    (`FileIndex.VarAssigns` / `DefAssignLine` / `NoSubst`,
    `expandString`). Relative and `:local` labels
    in a `.gni` are resolved against the `.gni`'s own directory: GN really
    evaluates them in the importer's directory, but that is almost always the
    same one, and the approximation can only add blockers.
5.  `Index.ScanAll` ([`scan.go`](./scan.go)) runs `Index.scan` per directory,
    which classifies each reference as an
    exemption, cleanup, or blocker, checks test wiring
    ([`testwiring.go`](./testwiring.go)), and picks the unsync `Mode`. Then
    `cycleUnits` finds cycles of synced directories, and each is rescanned
    with the whole unit as "own synced section" (the `unit` set threaded
    through the dual-test helpers).
    `Index.EmptyGroups` ([`emptygroups.go`](./emptygroups.go)) separately finds
    hand-written empty `IsTestGroup` targets outside `RegionBelow` and their
    static/dynamic callers.
6.  `PlanUnsync` / `Apply` / `UnsyncWaves` ([`unsync.go`](./unsync.go)) edit
    `BUILD.gn` and `BUILD.bazel` files.
7.  `Index.Follow` ([`liveness.go`](./liveness.go)), run by `scan` by default
    (disabled with `--follow=false`), for `--rank`, and by `Index.Query` to
    annotate dead blockers, resolves every literal again over all BUILD.gn
    directories (`newResolver(files, true)`), computes the least fixpoint of
    liveness over hand-written targets, file scopes, and synced directories
    (edges into synced directories are the scan's blockers, through
    `Reference.lit`), and reads the result back into the reports or queried
    references.

## 3. Pitfalls

-   **Batch failures are silent.** `gn format` exits 1 without a message when
    a file is missing. Keep the per-file fallback in `ParseFiles`.
-   **Line numbers shift.** `Apply` truncates at the sentinel before removing
    entries above it, and removes entries bottom-up. Keep that order.
-   **Bazel labels look like GN labels.** `bazel_target` and
    `bazel_test_suite`'s `tests` / `exclude_tests` / `host_tests` /
    `target_tests` often name the exact synced target's Bazel twin; they must
    not block (see `IsBazelLabel`).
-   **Test patterns are per target.** An `exclude_tests` entry only cancels
    the `tests` of the same `bazel_test_suite()`, so `patternGroup` keeps
    them together.
    Patterns are matched lazily in `Wired` rather than expanded, because
    expanding `//src/...` would mean reading every `BUILD.bazel` below it.
-   **Never edit a below-sentinel section of another directory.** bazel2gn
    owns it and regenerates it, so such references (including test groups
    bazel2gn generates from Bazel `test_suite`s) are always blockers, and
    they keep a referenced BUILD.gn from being deleted.
-   **`prebuilt/` is skipped on purpose** (via `bazel2gn.SkipDiscovery`). The
    only sentinel references there are in the Go toolchain's unloaded copy of
    Fuchsia BUILD.gn files, which produced false blockers. Revisit if a CIPD
    package's BUILD.gn starts depending on synced targets.
-   **Bare directory labels** (`"//dir"`, `"dir"`) mean the default target
    only directly in `deps` / `public_deps` / `data_deps`. Elsewhere they
    block every synced target in the directory (`bareDirName`), except when
    the literal is an entry of a simple, single-assignment, file-scope
    literal-list variable in a `BUILD.gn` (`FileIndex.bareDirTargets` /
    `Resolver.resolveBareDir`, populated by `analyzeBareDirLists` in
    [`baredir.go`](./baredir.go) reusing `VarAssigns`, `DefAssignLine`,
    `NoSubst`, `FileScopeForward`, and `ImportLines`) whose every use is a `+`
    list expression assigned/appended to a target's `deps` / `public_deps` /
    `data_deps` or `foreach(item, var)` appending the item or static `:target`
    suffixes (with optional trailing `(toolchain)`) to those attributes.
    `.gni` files, target-local variables (including `group(...)`), subtraction
    (`-`/`-=`), files with `forward_variables_from` (including in templates),
    mutations (`+=`/`-=`), `ACCESSOR` assignments, conditional or repeated
    assignments, `import()` between assignment and use of a non-`_` variable,
    and any unhandled use (including indexing and `"$var"` interpolation) fall
    back to `TierDir`.
-   **Test groups with opaque entries** (`deps = [ ... ] + some_list`) force
    `STRIP_BELOW_SENTINEL`: deleting BUILD.gn could drop tests we can't see.
-   **Dual-run decision.** `BLOCKED_DUAL_TESTED` (`gnBuiltUnderTest`) keeps
    tests of still-GN-built code synced, per
    `//docs/development/build/bazel_concepts/tests.md#tests-in-both-build-systems`.
    "Under test" covers a hand-written library above the sentinel in the same
    directory, plus synced or hand-written targets (including behind an
    above-sentinel forwarding `group` or file-scope dependency variable) in an
    ancestor, sibling, or `zircon/system/ulib/<name>` directory, plus non-test
    synced targets reached across descendant directories' synced sections from
    the referenced target (matched per target, not per directory, because
    descendants often hold test helpers), skipped for
    directories with their own synced (non-private) library; widen it only with
    data.
-   **Suffix strings** (`Literal.Suffix`): a string appended to an existing
    value (right-hand side of `+=`, or a non-leftmost `+` operand) can't start
    a label. `//build/test.gni`'s `_output_file += "." + ext` used to block
    every sentinel directory under `//build`.
-   **Synced test groups can hide GN-only tests** (`walkSyncedGroup`): a group
    bazel2gn generated from a Bazel `test_suite` may be the only path from GN
    to hand-written GN test groups (or to the GN group holding a directory's
    `bazel_test_suite()`s). Those leaves block like unwired tests.
-   **Liveness is advisory.** Even though `scan` runs `Follow` by default (and
    `query` annotates dead blockers), `BLOCKED_BY_DEAD_GN` never makes `unsync`
    act: references outside GN (infra, `fx build //x`) are invisible, which is
    why `testonly` groups are only `medium`. Keep `deadKind` narrow; widen it
    only with data.
-   **Test groups are matched strictly** (`IsTestGroup`): a `testonly` group
    named `tests`, `*_tests`, or `*-tests` setting only `deps`, `public_deps`,
    `visibility`. A looser match let `group("all")` through in the prototype
    and produced a false READY. `-tests` was added for groups like
    `hermetic-tests` (11 directories lost a blocker at the 2026-12-20 tip).
    `collectedGroups` (`ctf-tests`, `bootfs-tests`, `kernel-tests`,
    `phys-tests`) stay out: CTF archive manifests, bootfs images, and the
    kernel collect their entries, which Bazel test wiring doesn't replace.
-   **Cycle units are all or nothing.** A unit member's synced targets leave
    GN with the unit, so the dual-test helpers treat them as not GN-built,
    and `PlanUnsync` refuses a partial unit: unsyncing part of one leaves the
    rest referencing deleted targets.
-   **`Literal.Value` stays as written.** Reports, `removeEntry`, and
    `empty-groups` read it; only the `Resolver` reads `Literal.Expr`.
-   **Same-file substitution must see every value.** A variable is only
    substituted when definitely assigned on every file-scope path before the
    use (`DefAssignLine`). Any assignment GN could make outside `VarAssigns`
    (`+=`, a target, template, `declare_args()`, `set_defaults()`, or
    `foreach` body, a `foreach` variable, `forward_variables_from` anywhere
    outside templates, or an `import()` after a non-`_` variable's
    assignment) turns it off, and it never runs inside templates, where
    `invoker` values can arrive.

## 4. Verification

```bash
# Unit tests (run the real prebuilt gn on fixture trees):
fx bazel test --config=host //build/tools/gn2gone:gn2gone_tests

# Full scan of the checkout:
fx bazel run --config=host //build/tools/gn2gone -- --fuchsia_dir "$FUCHSIA_DIR" scan

# If you changed bazel2gn_lib too:
fx bazel test --config=host //build/tools/bazel2gn:bazel2gn_tests //build/tools/bazel2gn:bazel2gn_cmd_tests
```
