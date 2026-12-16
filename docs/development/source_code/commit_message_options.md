# Commit message options

When uploading changes to [Fuchsia's Gerrit instance][gerrit-link],
there are various options that can change the behavior of presubmit.
These options are represented by special strings added to the commit message
of a change.

This page documents the options that can be used for Fuchsia presubmit. For
general commit message formatting and content guidelines, see the
[Commit message style guide][commit-message-style-guide].

Important: While only some options (such as Git footers like `Depends-on`,
`Build-Only`, and `No-Test-Exoneration`) *need* to be placed in the last
paragraph of the commit message (with no blank lines between them and the
`Change-Id` line or other trailers), it is safe and recommended to place all
options there. If there is a blank line separating those that require it from
`Change-Id` or other trailers, they will not be parsed and will have no effect.

## Buganizer issue options

These options control associated bugs in [Buganizer][buganizer].

### Bug

`Bug: #` adds a comment on the given [Buganizer][buganizer] issue
when a change is submitted.

For example:

```none {:.devsite-disable-click-to-copy}
Bug: 372314445
```

The above line resulted in [this
comment](https://issues.fuchsia.dev/issues/372314445#comment11).

### Fixed / Fixes

`Fixed: #` (or `Fixes: #`) adds a comment, **and marks as "Fixed"**, the given
[Buganizer][buganizer] issue when a change is submitted.

For example:

```none {:.devsite-disable-click-to-copy}
Fixed: 297456438
```

The above line resulted in
[this comment](https://issues.fuchsia.dev/issues/297456438#comment3)
and status change on the issue.

## Dependent changes options

### Depends-on

`Depends-on: <other-change-id>` marks the change as depending on another change,
possibly in a separate repository.

The change with the `Depends-on` footer will
not be submittable until all dependencies have been submitted, and any
dependencies will also be patched in during presubmit testing.

Important: The `Depends-on` footer must be in the last paragraph of the
commit message (with no blank lines between it and the `Change-Id` line), or
else it will have no effect.

For example:

```none {:.devsite-disable-click-to-copy}
[component] Short summary of change

Longer description of change.

Depends-on: Idc82d1483b4be8480aaa87bb48af8d03cfa45858
Change-Id: I3da1f71fdcd001107b17d959a3d2b46ce300eff3
```

{% dynamic if user.is_googler %}

To make a change in turquoise-internal-review.googlesource.com depend on a
change in fuchsia-review.googlesource.com:

```none {:.devsite-disable-click-to-copy}
Depends-on: fuchsia:I9916ccaa4b95b6e9babdee33014fa6bd3d478f2e
```

To make a change in fuchsia-review.googlesource.com depend on a
change in turquoise-internal-review.googlesource.com:

```none {:.devsite-disable-click-to-copy}
Depends-on: turquoise-internal:I9916ccaa4b95b6e9babdee33014fa6bd3d478f2e
```

{% dynamic endif %}

## Test options

These options control how tests are executed.

### Build-Only

`Build-Only: true` tells builders to exit early before running tests, so
that only builds are run. This is helpful to get preliminary fast feedback on
whether builds succeed without waiting for test execution.

Important: The `Build-Only` footer must be removed from the commit message
before submitting. Gerrit will prevent submission of any changes containing
this footer.

When the `Build-Only` footer is removed, presubmit will correctly rerun any
builders that run tests (along with their tests) rather than reusing the
previous build-only results, ensuring a full test run is executed before the
change is merged.

`Build-Only` must be in the last paragraph of the commit message (with no
blank lines between it and the `Change-Id` line), or else it will have no
effect.

For example:

```none
[component] Short summary of change

Longer description of change.

Build-Only: true
Change-Id: I3da1f71fdcd001107b17d959a3d2b46ce300eff3
```

### Multiply

`Multiply: <test name>` will run the given test multiple times.
This is helpful to confirm that specific tests are not flaky.
This applies to builders triggered by CQ as well as manually-triggered
builders started using the **Choose Tryjobs** dropdown.

For example:

```none {:.devsite-disable-click-to-copy}
Multiply: socket-integration
```

The above line reruns the "socket-integration" test multiple times.

To multiply more than one test, add multiple `Multiply:` lines or list
comma-separated test names on a single line (for example,
`Multiply: foo_tests, bar_tests`). For full details, see
[Testing for flakiness in CQ][testing-for-flakiness].

### Run-All-Tests

`Run-All-Tests: true` runs all tests, even if static analysis
marks them as unaffected by a change. This option is helpful when
making changes that can implicitly affect the entire system, such
as changes to the Zircon kernel, Component Framework, Test Manager,
or Diagnostics.

### No-Test-Exoneration

`No-Test-Exoneration: true` disables automatic LUCI Analysis test exoneration
for the presubmit build so flaky or pre-existing failing tests continue to fail
CQ. Use this when verifying a revert change or fix against a test that is
failing or flaking on `main` (where exoneration would otherwise pass the
failing test even if your change does not fix it). Note that tests multiplied
with `Multiply` already have exoneration disabled automatically;
`No-Test-Exoneration: true` disables exoneration across the entire presubmit
build.

Important: `No-Test-Exoneration` must be in the last paragraph of the commit
message (with no blank lines between it and the `Change-Id` line), or else it
has no effect. Adding, removing, or changing `No-Test-Exoneration`
disables CQ tryjob reuse so presubmit runs fresh tests.

For example:

```none {:.devsite-disable-click-to-copy}
[component] Revert change breaking foo_test

No-Test-Exoneration: true
Change-Id: I3da1f71fdcd001107b17d959a3d2b46ce300eff3
```

### Cq-Include-Trybots

`Cq-Include-Trybots <list>` runs the given builders as part of presubmit
for the change, in addition to the default set of presubmit builders.

For example:

```none {:.devsite-disable-click-to-copy}
Cq-Include-Trybots: luci.fuchsia.try:fuchsia-coverage-absolute
```

The above line forces execution of `fuchsia-coverage-absolute`
along with the other jobs for presubmit.

Use the **Choose Tryjobs** dropdown in Gerrit to see the full set of
available builders.

<!-- Reference links -->

[buganizer]: https://issues.fuchsia.dev
[commit-message-style-guide]: /docs/contribute/commit-message-style-guide.md
[gerrit-link]: https://fuchsia-review.googlesource.com/
[testing-for-flakiness]: /docs/development/testing/testing_for_flakiness_in_cq.md
