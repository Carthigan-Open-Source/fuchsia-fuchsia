# Bazel Lint Allowlists

This directory holds optional per-check allowlist files for the Bazel `shac`
lint checks in [`//scripts/shac/bazel_lint/`](/scripts/shac/bazel_lint/README.md).

Note: This directory holds allowlists for `bazel_lint` checks only. Existing
allowlists for non-`bazel_lint` Bazel `shac` checks
(`bazel_no_missing_default_licenses.json`, `bazel_no_glob.json`,
`bazel_no_recursive_glob.json`) live one level up in `build/bazel/shac/`.

**AI agents MUST NOT add entries to allowlists.** AI agents should attempt to
fix the reported issue instead. If an agent cannot easily fix the issue, it
should report this to the user. Agents _may_ temporarily add entries to
allowlists when prototyping or investigating, but they MUST fix the issues and
revert changes to this directory before uploading a change and ideally before
the end of a turn and/or related code is presented to the user.

## When to Add an Entry

Prefer fixing the underlying Bazel file to follow the Fuchsia Bazel style guide.
If an exception is temporarily required (for example, during an incremental
migration) or a finding is a false positive:

1. Reach out to the Build team.
2. File a tracking bug in the Build > Bazel component:
   <https://issues.fuchsia.dev/issues/new?component=1477645>.
3. Add an entry referencing that bug to `<check_name>.json` in this directory.
4. Verify that the check passes across the entire workspace with zero findings
   (errors, warnings, or notices):
   ```sh
   fx host-tool shac check --only <check_name> --all --fail-level warning
   ```
5. Commit the change, including the following footers in the commit message:
   * `Bug:` specifying the tracking bug filed above
   * `Test:` specifying the command in the previous step
6. Send the change to a member of [`/build/OWNERS`](/build/OWNERS) for review.

Permanent by-design exemptions (for example, allowing `//visibility:public`
inside `bazel_sdk/`) belong in `policy_exempt_globs` on the `BazelCheck`
class in [`//scripts/shac/bazel_lint/checks/`](/scripts/shac/bazel_lint/checks/README.md)
rather than in an allowlist file.

## File Naming

Each allowlist file is named `<shac_check_name>.json` (for example,
`bazel_no_public_target_visibility.json`). Only checks that set
`supports_allowlist = True` on their `BazelCheck` class may have an allowlist
file; creating a `.json` file for a check with `supports_allowlist = False`
(such as `bazel_no_disallowed_vendor_paths`) is rejected with an `AllowlistError`. For checks
with `supports_allowlist = True`, the `.json` file is optional: if no
`<shac_check_name>.json` file exists on disk, that check has no allowlisted
exceptions.

## Format

Each allowlist file is a JSON object with a top-level `"entries"` array. It
should also start with a `"_comment"` string that says exactly what an entry in
the file allows, so that reviewers of a change to the file don't have to look up
the check. Entries must be kept in alphabetical order by `path` or
`path_prefix`. Within each entry object, place `path` or `path_prefix` first,
followed by `bug`, then optional `comment` and `targets` (with `targets` sorted
alphabetically).

### Entry Fields

* `path` or `path_prefix` (**exactly one required**):
  * `path`: Repository-relative path to a single file (must not end with `/`).
  * `path_prefix`: Repository-relative directory prefix (must end with `/`).
  * To avoid leaking private paths, entries beginning with `vendor` may only be
    `vendor/BUILD.bazel`, `vendor/google/BUILD.bazel`, `vendor/`, or
    `vendor/google/`.
* `bug` (**required**): Full Fuchsia issue URL of the form
  `https://fxbug.dev/<id>`.
* `comment` (*optional*): Non-empty string explaining why the exception is
  needed.
* `targets` (*optional*): Non-empty list of target names within `path`. Only
  supported for checks with `supports_targets_allowlist = True` and only valid
  when `path` (not `path_prefix`) is specified. Functions and rules without a
  `name` parameter (such as `exports_files()`, `package()`, and
  `expect_includes()`) are not targets and are not covered by target-specific
  allowlists.

### Example

```json
{
    "_comment": "Files and targets that currently use `//visibility:public` instead of visibility scoped to specific packages or subtrees.",
    "entries": [
        {
            "path": "examples/my_component/BUILD.bazel",
            "bug": "https://fxbug.dev/123456789",
            "comment": "Replace with new_component and delete."
        },
        {
            "path_prefix": "examples/tools/",
            "bug": "https://fxbug.dev/567965595",
            "comment": "Migrate tool targets in //examples/tools."
        },
        {
            "path": "tools/fake_host_tool/BUILD.bazel",
            "targets": [
                "host_tests"
            ],
            "bug": "https://fxbug.dev/987654321",
            "comment": "Fix something in the host tool test suite."
        }
    ]
}
```
