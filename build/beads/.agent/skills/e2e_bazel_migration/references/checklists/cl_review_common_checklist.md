# Common CL Review Checklist for Bazel Migration

This checklist defines the universal review criteria and standards for code changes migrating build targets from GN to Bazel across all target types.

---

## 1. File Structure, Copyright & Licensing

* [ ] **Copyright Header (Bazel):** Newly created `BUILD.bazel` files include the standard Fuchsia copyright header with the current year (or the original upload year if applicable).
* [ ] **Copyright Header (GN):** Existing copyright headers in `BUILD.gn` files remain intact and unmodified.
* [ ] **Default Applicable Licenses:** Newly created `BUILD.bazel` files include `package(default_applicable_licenses = ["//:license"])`, placed after all `load(...)` statements to comply with Bazel syntax.
* [ ] **Target Name Parity:** Target names defined in `BUILD.bazel` match the legacy target names in `BUILD.gn`.

---

## 2. Comment & Metadata Preservation

* [ ] **Full Comment Migration:** All comments, inline `TODO` items, and bug links from `BUILD.gn` (except the file copyright block) are preserved and migrated to `BUILD.bazel`.
* [ ] **Relative Placement:** Comments located above or on the same line as an attribute in `BUILD.gn` are placed in the identical relative position with respect to the mapped attribute in `BUILD.bazel` *(e.g., a comment above `excluded_checks = [` sits directly above `excluded_checks = [` in `BUILD.bazel`)*.
* [ ] **Comment Integrity:** Existing comments are not reworded or dropped unless they reference GN-specific mechanisms that are fully decommissioned.

---

## 3. Visibility Scoping

* [ ] **No Package Default Visibility:** Avoid setting package-level default visibility (`package(default_visibility = [...])`).
* [ ] **Restrictive Target Visibility:** Set target-level `visibility` as restrictively as possible on individual targets based on the `determining_bazel_visibility` skill (prefer private/package-local or specific packages over `"//visibility:public"`).
* [ ] **No Redundant SDK Visibility:** Do not add `"//build/sdk:__pkg__"`, `"//build/sdk:__subpackages__"`, or `"//sdk/fidl:__pkg__"` to `visibility` in `BUILD.bazel`. SDK atom rules in Bazel and SDK templates in GN (`sdk_source_set`, `sdk_prebuilt_library_impl`, `sdk_shared_library`, `sdk_static_library`, `fidl_library`, `fidl`) inject required SDK collection visibility automatically (legitimate consumers in subdirectories such as `//sdk/lib/...` are permitted).

---

## 4. Attribute Mapping & Parity

* [ ] **Universal Field Mappings:** Universal attribute mappings are correctly applied:
  - `sources` -> `srcs`
  - `public_deps` -> `deps`
  - `deps` -> `implementation_deps` or `deps`
  - C/C++ dependencies of Rust targets -> `link_deps` (Rust rules only allow Rust targets in `deps`)
* [ ] **Boolean Capitalization:** Boolean values in Starlark are capitalized (`True` / `False`).
* [ ] **Explicit `test_suite()` `tests` Attribute:** `test_suite()` targets always specify explicit test targets in `tests = [...]` (never `tests = []` or omitting `tests`). If an existing `test_suite()` with an empty `tests` attribute was modified, verify that all existing test targets in the package were added to `tests = [...]` in addition to any added tests (or in the case of removal, that it started from the existing list and removed the deleted entries), and ensure the Gerrit comment requesting human verification that all relevant tests have been included remains unresolved (agents must never resolve that comment).
* [ ] **Value Parity:** Mapped attribute values match between GN and Bazel configurations.
* [ ] **No Extra Attributes:** Extra attributes (except for `visibility` and platform compatibility constraints) are not added to `BUILD.bazel` if not present in `BUILD.gn`.
* [ ] **No Disallowed Workspace Root Package Labels:**
  - Do **not** reference files in subdirectories using the workspace root package label (e.g., `//:path/to/sub/file.ext`).
  - Subdirectory files must be referenced from their containing package (e.g., using the colon syntax: `//path/to/sub:file.ext`).
  - If a `BUILD.bazel` does not exist in that subdirectory, create one containing `exports_files(["file.ext"], visibility = [<package using the file>])` and `package(default_applicable_licenses = ["//:license"])`.
  - Avoid adding nested subdirectory files to `exports_files` in `//build/bazel/toplevel.BUILD.bazel`.

---

## 5. Code Formatting & Graph Consistency

* [ ] **Code Formatting:** All modified and created `BUILD.gn` and `BUILD.bazel` files pass buildifier and code formatting (`fx format-code --parallel`).
* [ ] **GN Graph Validation:** `fx gen` executes cleanly without build graph errors or broken dependencies.

---

## 6. Commit Message Requirements

* [ ] **Subject Tag:** Subject line includes the `[bazel_migration]` prefix tag *(e.g., `[bazel_migration] Migrate <target_path> to Bazel`)*.
* [ ] **Subject Line Length:** The first line of the commit message is fewer than 64 characters and uses the imperative mood.
* [ ] **Body Line Length:** Body lines are wrapped at fewer than 70 characters.
* [ ] **Bug Footer (Optional):** A `Bug:`/`Fixed:` footer is not required; omitting it is valid. If present, it references a valid, relevant issue (see [determining_appropriate_bug_footer.md](../../../../../references/migration/commit_message/determining_appropriate_bug_footer.md)), never the former parent tracking bug 571374004. `Bug:`/`Fixed:` footers for the packages' **buganizer ticket numbers** from the **control table** are valid by definition; do not look them up.
* [ ] **Test Footer:** Commit message includes a `Test:` footer documenting how the migration was verified.
