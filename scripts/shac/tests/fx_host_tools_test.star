# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for the check_fx_host_tools_registry check in //scripts/shac/fx_host_tools.star."""

load(
    "//scripts/shac/fx_host_tools.star",
    "check_fx_host_tools_registry",
    "check_legacy_fx_commands_migration",
)

_CORE_VARS = {"fuchsia_dir": "."}
_VENDOR_VARS = {"fuchsia_dir": "../.."}

_CORE_CMD = [
    testing.any_args,
    testing.root + "/tools/devshell/fx_cli/registry.py",
    "check",
    "--fuchsia-dir",
    testing.root,
    "--registry-file",
    testing.root + "/tools/devshell/fx_host_tools.json",
]

def test_irrelevant_files_skipped():
    """Irrelevant files do not invoke fx registry check."""
    res = testing.run(
        check_fx_host_tools_registry,
        vars = _CORE_VARS,
        files = {
            "README.md": testing.file(action = "M"),
            "src/foo/bar.cc": testing.file(action = "M"),
            "tools/other/baz.py": testing.file(action = "M"),
        },
    )
    asserts.eq(res.findings, ())

def test_tracked_file_finding():
    """ERROR lines referencing a tracked file attach filepath and strip prefix."""
    reg_rel = "tools/devshell/fx_host_tools.json"
    err_msg = "Top-level keys in fx_host_tools.json must be sorted alphabetically."
    res = testing.run(
        check_fx_host_tools_registry,
        vars = _CORE_VARS,
        files = {
            reg_rel: testing.file(action = "M"),
        },
        exec_mocks = [
            testing.exec_mock(
                cmd = _CORE_CMD,
                retcode = 1,
                stderr = "ERROR: %s/%s: %s\n" % (testing.root, reg_rel, err_msg),
            ),
        ],
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            filepath = reg_rel,
            message = err_msg,
        ),
    ))

def test_untracked_file_fallback():
    """ERROR lines referencing an untracked or deleted file omit filepath."""
    deleted_rel = "tools/devshell/fx_host_tools.json"
    untracked_rel = "vendor/acme/scripts/devshell/fx_host_tools.json"
    stderr = "\n".join([
        "ERROR: %s/%s: Registry file does not exist." % (testing.root, deleted_rel),
        "ERROR: %s/%s: Invalid entry." % (testing.root, untracked_rel),
    ]) + "\n"
    res = testing.run(
        check_fx_host_tools_registry,
        vars = _CORE_VARS,
        files = {
            deleted_rel: testing.file(action = "D"),
        },
        exec_mocks = [
            testing.exec_mock(
                cmd = _CORE_CMD,
                retcode = 1,
                stderr = stderr,
            ),
        ],
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = "%s: Registry file does not exist." % deleted_rel,
        ),
        testing.finding(
            level = "error",
            message = "%s: Invalid entry." % untracked_rel,
        ),
    ))

def test_ignores_non_error_stderr_noise():
    """Incidental non-ERROR stderr lines (e.g. mkdir / fx-warn) are ignored when ERROR lines exist."""
    reg_rel = "tools/devshell/fx_host_tools.json"
    err_msg = "Expected top-level JSON object in fx_host_tools.json."
    stderr = "\n".join([
        "mkdir: cannot create directory '/work/.fx': Read-only file system",
        "WARNING: metrics disabled",
        "ERROR: %s/%s: %s" % (testing.root, reg_rel, err_msg),
    ]) + "\n"
    res = testing.run(
        check_fx_host_tools_registry,
        vars = _CORE_VARS,
        files = {
            reg_rel: testing.file(action = "M"),
        },
        exec_mocks = [
            testing.exec_mock(
                cmd = _CORE_CMD,
                retcode = 1,
                stderr = stderr,
            ),
        ],
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            filepath = reg_rel,
            message = err_msg,
        ),
    ))

def test_nonzero_exit_without_error_lines_emits_fallback():
    """Non-zero exit without any ERROR: lines emits a single fallback finding."""
    res = testing.run(
        check_fx_host_tools_registry,
        vars = _CORE_VARS,
        files = {
            "tools/devshell/fx_host_tools.json": testing.file(action = "M"),
        },
        exec_mocks = [
            testing.exec_mock(
                cmd = _CORE_CMD,
                retcode = 2,
                stderr = "Fatal internal error\n",
            ),
        ],
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = "fx registry check failed (exit code 2):\nFatal internal error\n",
        ),
    ))

def test_vendor_repo_check():
    """Vendor repository runs fx registry check scoped to --vendor and vendor registry file."""
    vendor_reg = "scripts/devshell/fx_host_tools.json"
    err_msg = "Entry 'foo' references missing Bazel package."
    res = testing.run(
        check_fx_host_tools_registry,
        vars = _VENDOR_VARS,
        files = {
            vendor_reg: testing.file(action = "M"),
        },
        exec_mocks = [
            testing.exec_mock(
                cmd = [
                    testing.any_args,
                    testing.root + "/../../tools/devshell/fx_cli/registry.py",
                    "check",
                    "--fuchsia-dir",
                    testing.root + "/../..",
                    "--vendor",
                    testing.any_args,
                    "--registry-file",
                    testing.root + "/" + vendor_reg,
                ],
                retcode = 1,
                stderr = "ERROR: %s/%s: %s\n" % (testing.root, vendor_reg, err_msg),
            ),
        ],
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            filepath = vendor_reg,
            message = err_msg,
        ),
    ))

def test_vendor_repo_without_registry_skipped():
    """Vendor repository without scripts/devshell/fx_host_tools.json is skipped."""
    res = testing.run(
        check_fx_host_tools_registry,
        vars = _VENDOR_VARS,
        files = {
            "src/foo/BUILD.bazel": testing.file(action = "M"),
        },
    )
    asserts.eq(res.findings, ())

_CORE_ALLOWLIST_REL = "tools/devshell/migration/legacy_commands_allowlist.json"
_VENDOR_ALLOWLIST_REL = "scripts/devshell/migration/legacy_commands_allowlist.json"

def test_legacy_migration_blocks_new_legacy_command():
    """Adding a new legacy fx command not in the allowlist emits an error."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                affected = False,
                content = '{\n    "tools/devshell/existing": {}\n}\n',
            ),
            "tools/devshell/existing": testing.file(affected = False),
            "tools/devshell/new-cmd": testing.file(action = "A"),
        },
    )
    asserts.eq(len(res.findings), 1)
    asserts.eq(res.findings[0].level, "error")
    asserts.eq(res.findings[0].filepath, "tools/devshell/new-cmd")

def test_legacy_migration_blocks_new_contrib_command():
    """Adding a new legacy contrib command is blocked (contrib/ is reachable)."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                affected = False,
                content = '{\n    "tools/devshell/contrib/existing": {}\n}\n',
            ),
            "tools/devshell/contrib/existing": testing.file(affected = False),
            "tools/devshell/contrib/new-contrib": testing.file(action = "A"),
        },
    )
    asserts.eq(len(res.findings), 1)
    asserts.eq(res.findings[0].filepath, "tools/devshell/contrib/new-contrib")

def test_legacy_migration_allows_editing_allowlisted_script():
    """Normal bugfixes to an existing allowlisted legacy script are allowed."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                affected = False,
                content = '{\n    "tools/devshell/existing": {}\n}\n',
            ),
            "tools/devshell/existing": testing.file(action = "M"),
        },
    )
    asserts.eq(res.findings, ())

def test_legacy_migration_requires_allowlist_removal_on_delete():
    """Deleting a legacy command without removing it from the allowlist fails."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                affected = False,
                content = '{\n    "tools/devshell/old-cmd": {}\n}\n',
            ),
            "tools/devshell/old-cmd": testing.file(action = "D"),
        },
    )
    asserts.eq(len(res.findings), 1)
    asserts.eq(res.findings[0].filepath, _CORE_ALLOWLIST_REL)
    asserts.true("old-cmd" in res.findings[0].message)

def test_legacy_migration_requires_allowlist_removal_on_rename():
    """Moving a legacy command out via git mv (action 'R' at destination) catches stale allowlist."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                affected = False,
                content = '{\n    "tools/devshell/moved-cmd": {}\n}\n',
            ),
            "tools/devshell/host_tools/moved_cmd/moved_cmd.sh": testing.file(
                action = "R",
            ),
        },
    )
    asserts.eq(len(res.findings), 1)
    asserts.eq(res.findings[0].filepath, _CORE_ALLOWLIST_REL)
    asserts.true("moved-cmd" in res.findings[0].message)

def test_legacy_migration_blocks_removing_allowlist_entry_while_file_exists():
    """Removing an allowlist entry while leaving its legacy script on disk fails."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                action = "M",
                content = "{}\n",
            ),
            "tools/devshell/still-there": testing.file(affected = False),
        },
    )
    asserts.eq(len(res.findings), 1)
    asserts.eq(res.findings[0].filepath, _CORE_ALLOWLIST_REL)
    asserts.true("still-there" in res.findings[0].message)

def test_legacy_migration_blocks_mapped_build_gn_edit():
    """Editing a BUILD.gn mapped to a migrating legacy command fails."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                affected = False,
                content = '{\n    "tools/devshell/foo.fx": {"gn_build_file": "tools/foo/BUILD.gn"}\n}\n',
            ),
            "tools/devshell/foo.fx": testing.file(affected = False),
            "tools/foo/BUILD.gn": testing.file(action = "M"),
        },
    )
    asserts.eq(len(res.findings), 1)
    asserts.eq(res.findings[0].filepath, "tools/foo/BUILD.gn")
    asserts.true("Skip-Fx-Migration-Check:" in res.findings[0].message)

def test_legacy_migration_validates_gn_build_file_format():
    """Malformed gn_build_file (e.g. //-prefixed) emits an error on the allowlist."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                action = "M",
                content = '{\n    "tools/devshell/foo.fx": {"gn_build_file": "//tools/foo/BUILD.gn"}\n}\n',
            ),
            "tools/devshell/foo.fx": testing.file(affected = False),
        },
    )
    asserts.eq(len(res.findings), 1)
    asserts.eq(res.findings[0].filepath, _CORE_ALLOWLIST_REL)
    asserts.true("Invalid `gn_build_file`" in res.findings[0].message)

def test_legacy_migration_allows_mapped_build_gn_when_cmd_deleted():
    """Editing a mapped BUILD.gn is allowed when deleting the legacy command in the same CL."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                action = "M",
                content = "{}\n",
            ),
            "tools/devshell/foo.fx": testing.file(action = "D"),
            "tools/foo/BUILD.gn": testing.file(action = "M"),
        },
    )
    asserts.eq(res.findings, ())

def test_legacy_migration_allows_mapped_build_gn_on_shac_all():
    """Untouched mapped BUILD.gn (action == '') does not fail under `shac check --all`."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                action = "",
                content = '{\n    "tools/devshell/foo.fx": {"gn_build_file": "tools/foo/BUILD.gn"}\n}\n',
            ),
            "tools/devshell/foo.fx": testing.file(action = ""),
            "tools/foo/BUILD.gn": testing.file(action = ""),
        },
    )
    asserts.eq(res.findings, ())

def test_legacy_migration_skip_footer_bypasses_build_gn_guard_only():
    """Column-0 Skip-Fx-Migration-Check: <reason> bypasses Guard 3, not Guard 1 or indented prose."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        commits = [
            testing.commit(
                hash = "0" * 40,
                message = "Small urgent fix\n\nSkip-Fx-Migration-Check: emergency hotfix\n",
            ),
        ],
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                affected = False,
                content = '{\n    "tools/devshell/foo.fx": {"gn_build_file": "tools/foo/BUILD.gn"}\n}\n',
            ),
            "tools/devshell/foo.fx": testing.file(affected = False),
            "tools/foo/BUILD.gn": testing.file(action = "M"),
        },
    )
    asserts.eq(res.findings, ())

    # Indented Skip-Fx-Migration-Check: must NOT trigger the bypass.
    res_indented = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        commits = [
            testing.commit(
                hash = "0" * 40,
                message = "Revert CL\n\n    Skip-Fx-Migration-Check: quoted\n",
            ),
        ],
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                affected = False,
                content = '{\n    "tools/devshell/foo.fx": {"gn_build_file": "tools/foo/BUILD.gn"}\n}\n',
            ),
            "tools/devshell/foo.fx": testing.file(affected = False),
            "tools/foo/BUILD.gn": testing.file(action = "M"),
        },
    )
    asserts.eq(len(res_indented.findings), 1)
    asserts.eq(res_indented.findings[0].filepath, "tools/foo/BUILD.gn")

    # Guard 1 (new legacy command) is NOT bypassed by Skip-Fx-Migration-Check.
    res_guard1 = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        commits = [
            testing.commit(
                hash = "0" * 40,
                message = "Add cmd\n\nSkip-Fx-Migration-Check: trying to bypass\n",
            ),
        ],
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                affected = False,
                content = "{}\n",
            ),
            "tools/devshell/new-cmd": testing.file(action = "A"),
        },
    )
    asserts.eq(len(res_guard1.findings), 1)
    asserts.eq(res_guard1.findings[0].filepath, "tools/devshell/new-cmd")

def test_legacy_migration_blocks_new_cmd_even_if_added_to_allowlist():
    """Adding a new legacy fx command AND adding it to the allowlist still fails."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _CORE_VARS,
        files = {
            _CORE_ALLOWLIST_REL: testing.file(
                action = "M",
                content = '{\n    "tools/devshell/new-cmd": {}\n}\n',
            ),
            "tools/devshell/new-cmd": testing.file(action = "A"),
        },
    )
    asserts.eq(len(res.findings), 1)
    asserts.eq(res.findings[0].filepath, "tools/devshell/new-cmd")

def test_legacy_migration_enforced_in_vendor_repo():
    """Vendor repository enforces the same ratchet via scripts/devshell/migration/."""
    res = testing.run(
        check_legacy_fx_commands_migration,
        vars = _VENDOR_VARS,
        files = {
            _VENDOR_ALLOWLIST_REL: testing.file(
                affected = False,
                content = "{}\n",
            ),
            "scripts/devshell/new-vendor-cmd": testing.file(action = "A"),
        },
    )
    asserts.eq(len(res.findings), 1)
    asserts.eq(res.findings[0].filepath, "scripts/devshell/new-vendor-cmd")
