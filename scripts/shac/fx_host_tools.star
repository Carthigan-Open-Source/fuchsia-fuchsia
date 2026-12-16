# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""SHAC checks validating fx_host_tools.json registries."""

load("./common.star", "cipd_platform_name", "get_fuchsia_dir", "os_exec")

def check_fx_host_tools_registry(ctx):
    """Validates fx_host_tools.json schema, sorting, and script/package paths.

    Args:
      ctx: A SHAC ctx instance.
    """
    fuchsia_dir = get_fuchsia_dir(ctx)
    is_core = ctx.scm.root == fuchsia_dir
    devshell_dir = "tools/devshell" if is_core else "scripts/devshell"
    reg_rel = "%s/fx_host_tools.json" % devshell_dir

    if (
        not is_core and
        not ctx.scm.all_files(glob = "/" + reg_rel) and
        not ctx.scm.affected_files(glob = "/" + reg_rel, include_deleted = True)
    ):
        return

    if not ctx.scm.affected_files(
        glob = [
            "fx_host_tools.json",
            "BUILD.bazel",
            "*.bzl",
            "/%s/**" % devshell_dir,
        ],
        include_deleted = True,
    ):
        return

    python_bin = "%s/prebuilt/third_party/python3/%s/bin/python3" % (
        fuchsia_dir,
        cipd_platform_name(ctx),
    )
    registry_py = "%s/tools/devshell/fx_cli/registry.py" % fuchsia_dir
    cmd = [
        python_bin,
        registry_py,
        "check",
        "--fuchsia-dir",
        fuchsia_dir,
    ]
    if not is_core:
        vendor_name = ctx.scm.root.rsplit("/", 1)[-1]
        cmd += ["--vendor", vendor_name]
    cmd += ["--registry-file", "%s/%s" % (ctx.scm.root, reg_rel)]

    res = os_exec(
        ctx,
        cmd,
        ok_retcodes = (0, 1, 2),
    ).wait()

    if res.retcode != 0:
        found_errors = False
        for line in res.stderr.splitlines():
            line = line.strip()
            if not line.startswith("ERROR: "):
                continue
            found_errors = True
            line = line[len("ERROR: "):]
            filepath = None
            msg = line
            if ": " in line:
                cand_path, rest = line.split(": ", 1)
                prefix = ctx.scm.root + "/"
                if cand_path.startswith(prefix):
                    rel_path = cand_path[len(prefix):]
                    if rel_path and not rel_path.startswith("../"):
                        filepath = rel_path
                        msg = rest
            if filepath and not ctx.scm.all_files(glob = "/" + filepath):
                msg = "%s: %s" % (filepath, msg)
                filepath = None
            if filepath:
                ctx.emit.finding(
                    level = "error",
                    filepath = filepath,
                    message = msg,
                )
            else:
                ctx.emit.finding(
                    level = "error",
                    message = msg,
                )
        if not found_errors:
            ctx.emit.finding(
                level = "error",
                message = "fx registry check failed (exit code %d):\n%s" % (
                    res.retcode,
                    res.stderr or res.stdout or "Unknown error",
                ),
            )

_NON_COMMAND_BASENAMES = (
    "BUILD",
    "LICENSE",
    "OWNERS",
    "README",
)

_SKIP_MIGRATION_FOOTER = "Skip-Fx-Migration-Check:"

def _has_skip_migration_footer(ctx):
    """Returns True if any commit has a column-0 Skip-Fx-Migration-Check: <reason> footer."""
    for commit in ctx.scm.commits():
        for line in commit.message.splitlines():
            if line.startswith(_SKIP_MIGRATION_FOOTER):
                reason = line[len(_SKIP_MIGRATION_FOOTER):].strip()
                if reason:
                    return True
    return False

def _is_legacy_fx_command_path(path, devshell_dir):
    """Returns True if path is a legacy fx executable or .fx wrapper."""
    for prefix in (devshell_dir + "/", devshell_dir + "/contrib/"):
        if path.startswith(prefix):
            rest = path[len(prefix):]
            if "/" in rest:
                continue
            if rest.endswith(".fx"):
                return True
            if "." not in rest and rest not in _NON_COMMAND_BASENAMES:
                return True
    return False

def _is_valid_gn_build_file(value):
    """Returns True if value is a repo-relative path ending in BUILD.gn."""
    if type(value) != "string" or not value:
        return False
    if value.startswith("/") or ".." in value.split("/"):
        return False
    return value == "BUILD.gn" or value.endswith("/BUILD.gn")

def check_legacy_fx_commands_migration(ctx):
    """Enforces the legacy fx command migration ratchet and BUILD.gn guard.

    Args:
      ctx: A SHAC ctx instance.
    """
    fuchsia_dir = get_fuchsia_dir(ctx)
    is_core = ctx.scm.root == fuchsia_dir
    devshell_dir = "tools/devshell" if is_core else "scripts/devshell"
    allowlist_rel = "%s/migration/legacy_commands_allowlist.json" % devshell_dir

    if (
        not is_core and
        not ctx.scm.all_files(glob = "/" + allowlist_rel) and
        not ctx.scm.affected_files(glob = "/" + allowlist_rel, include_deleted = True)
    ):
        return

    affected = ctx.scm.affected_files(
        include_deleted = True,
        include_symlinks = True,
    )
    if not affected:
        return

    has_relevant = False
    has_rename = False
    for path, meta in affected.items():
        if meta.action == "R":
            has_rename = True
            has_relevant = True
        if (
            path == allowlist_rel or
            path.endswith("/BUILD.gn") or
            path == "BUILD.gn" or
            _is_legacy_fx_command_path(path, devshell_dir)
        ):
            has_relevant = True
    if not has_relevant:
        return

    if not ctx.scm.all_files(glob = "/" + allowlist_rel):
        ctx.emit.finding(
            level = "error",
            message = (
                "Missing legacy fx commands allowlist %s. Do not delete the " +
                "allowlist until the migration is complete (see " +
                "tools/devshell/migration/README.md)."
            ) % allowlist_rel,
        )
        return

    allowlist_raw = str(ctx.io.read_file(allowlist_rel))
    allowlist = json.decode(allowlist_raw)
    if type(allowlist) != "dict":
        ctx.emit.finding(
            level = "error",
            filepath = allowlist_rel,
            message = "Expected a top-level JSON object in %s." % allowlist_rel,
        )
        return

    keys = list(allowlist.keys())
    if keys != sorted(keys):
        ctx.emit.finding(
            level = "error",
            filepath = allowlist_rel,
            message = (
                "Keys in %s must be sorted alphabetically. Run " +
                "`scripts/shac/json_format.py %s` or sort the JSON keys."
            ) % (allowlist_rel, allowlist_rel),
        )

    deleted_paths = {}
    for path, meta in affected.items():
        if meta.action == "D":
            deleted_paths[path] = True

    # Guard 1: Block newly added/copied/renamed legacy fx commands (even if
    # added to the allowlist in the same CL) as well as any unallowlisted
    # legacy command on `--all` runs.
    flagged_new_cmds = {}
    for path, meta in affected.items():
        if meta.action == "D":
            continue
        if _is_legacy_fx_command_path(path, devshell_dir) and (
            meta.action in ("A", "C", "R") or path not in allowlist
        ):
            flagged_new_cmds[path] = True
            ctx.emit.finding(
                level = "error",
                filepath = path,
                message = (
                    "Adding new legacy fx commands under %s/ is blocked during " +
                    "the Bazel fx_host_tool migration. Package this command " +
                    "with `fx_host_tool` or `fx_script_host_tool` and register " +
                    "it via `fx registry add` (see " +
                    "tools/devshell/migration/README.md and " +
                    "tools/devshell/.agents/skills/fx-host-tool/SKILL.md)."
                ) % devshell_dir,
            )

    # Guard 2: Require removing deleted legacy commands from the allowlist,
    # and keep the allowlist in exact sync with disk when edited or when any
    # file is renamed (`git mv` only reports the destination with action "R").
    for path in deleted_paths:
        if path in allowlist:
            ctx.emit.finding(
                level = "error",
                filepath = allowlist_rel,
                message = (
                    "Legacy fx command `%s` was deleted, so it must also be " +
                    "removed from %s in the same CL."
                ) % (path, allowlist_rel),
            )

    if (
        (allowlist_rel in affected and affected[allowlist_rel].action != "D") or
        has_rename
    ):
        existing_files = ctx.scm.all_files(
            glob = [
                "/%s/*" % devshell_dir,
                "/%s/contrib/*" % devshell_dir,
            ],
            include_symlinks = True,
        )
        for key in keys:
            if key not in deleted_paths and key not in existing_files:
                ctx.emit.finding(
                    level = "error",
                    filepath = allowlist_rel,
                    message = (
                        "Stale entry `%s` in %s does not exist on disk; remove " +
                        "it from the allowlist."
                    ) % (key, allowlist_rel),
                )
        for existing_path in sorted(existing_files.keys()):
            if (
                _is_legacy_fx_command_path(existing_path, devshell_dir) and
                existing_path not in allowlist and
                existing_path not in flagged_new_cmds
            ):
                ctx.emit.finding(
                    level = "error",
                    filepath = allowlist_rel,
                    message = (
                        "Legacy fx command `%s` still exists on disk and cannot " +
                        "be removed from %s until the legacy file is deleted."
                    ) % (existing_path, allowlist_rel),
                )

    # Guard 3: Block edits to dedicated BUILD.gn files mapped to migrating
    # legacy commands (bypassable via `Skip-Fx-Migration-Check: <reason>`).
    gn_to_cmds = {}
    for cmd_path, entry in allowlist.items():
        if type(entry) == "dict" and "gn_build_file" in entry:
            gn_file = entry["gn_build_file"]
            if not _is_valid_gn_build_file(gn_file):
                ctx.emit.finding(
                    level = "error",
                    filepath = allowlist_rel,
                    message = (
                        "Invalid `gn_build_file` %r for `%s` in %s; expected a " +
                        "repo-relative path ending in BUILD.gn."
                    ) % (gn_file, cmd_path, allowlist_rel),
                )
                continue
            if gn_file not in gn_to_cmds:
                gn_to_cmds[gn_file] = []
            gn_to_cmds[gn_file].append(cmd_path)

    if _has_skip_migration_footer(ctx):
        return

    for path, meta in affected.items():
        if meta.action not in ("A", "M", "R", "C"):
            continue
        if path in gn_to_cmds:
            mapped_cmds = gn_to_cmds[path]
            migrating_in_cl = False
            for cmd_path in mapped_cmds:
                if cmd_path in deleted_paths:
                    migrating_in_cl = True
                    break
            if not migrating_in_cl:
                ctx.emit.finding(
                    level = "error",
                    filepath = path,
                    message = (
                        "Editing `%s` is blocked because it backs legacy fx " +
                        "command(s) (%s) migrating to Bazel `fx_host_tool`. " +
                        "Migrate the target to Bazel (see " +
                        "tools/devshell/migration/README.md), or add " +
                        "`Skip-Fx-Migration-Check: <reason>` to the commit " +
                        "message for a small urgent fix."
                    ) % (path, ", ".join(mapped_cmds)),
                )

def register_fx_host_tools_checks():
    """Registers fx_host_tools.json and legacy migration SHAC checks."""
    shac.register_check(shac.check(check_fx_host_tools_registry))
    shac.register_check(shac.check(check_legacy_fx_commands_migration))
