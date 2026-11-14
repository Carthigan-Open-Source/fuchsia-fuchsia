#!/usr/bin/env python3
# allow-non-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Status, triage, and retrigger tool for Fuchsia libc rollers.

Dynamically discovers the LLVM-based libc repositories from
//sdk/lib/c/manual-roll.sh alongside companion repositories maintained in
concert with libc (such as linux-syscall-support, used by elfldltl and the
dynamic linker), and resolves their current Buildbucket builders and LUCI
Scheduler job IDs on the fly from roller names via Buildbucket build tags, live
LUCI Scheduler APIs, and //integration/infra/config.
"""

import argparse
import base64
import datetime
import json
import os
import re
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.request
import uuid
import xml.etree.ElementTree as ET
from pathlib import Path
from urllib.parse import quote

# BEGIN AUTO-GENERATED DEFAULT_ROLLERS
DEFAULT_ROLLERS = {
    "llvm-libc-roller": {
        "bucket": "global.roller",
        "manifest_project": "llvm-project/libc",
        "remote": "https://llvm.googlesource.com/llvm-project/libc",
        "path": "third_party/llvm-libc/src",
        "schedule": "with 4h interval",
    },
    "scudo-roller": {
        "bucket": "global.roller",
        "manifest_project": "scudo",
        "remote": "https://llvm.googlesource.com/scudo",
        "path": "third_party/scudo/src",
        "schedule": "0 5 * * *",
    },
    "gwp_asan-roller": {
        "bucket": "global.roller",
        "manifest_project": "gwp-asan",
        "remote": "https://llvm.googlesource.com/gwp-asan",
        "path": "third_party/scudo/gwp_asan",
        "schedule": "0 4 * * *",
    },
    "linux-syscall-support-roller": {
        "bucket": "global.roller",
        "manifest_project": "linux-syscall-support",
        "remote": "https://chromium.googlesource.com/linux-syscall-support",
        "path": "third_party/linux-syscall-support/src",
        "schedule": "triggered",
    },
}
# END AUTO-GENERATED DEFAULT_ROLLERS


MANIFEST_URL = (
    "https://fuchsia.googlesource.com/fuchsia/+/refs/heads/main/"
    "manifests/third_party/all?format=TEXT"
)
README_URL = (
    "https://fuchsia.googlesource.com/fuchsia/+/refs/heads/main/"
    "sdk/lib/c/README.md?format=TEXT"
)
MANUAL_ROLL_URL = (
    "https://fuchsia.googlesource.com/fuchsia/+/refs/heads/main/"
    "sdk/lib/c/manual-roll.sh?format=TEXT"
)
SCHEDULER_PRPC_BASE = (
    "https://luci-scheduler.appspot.com/prpc/scheduler.Scheduler"
)

_REMOTE_TEXT_CACHE: dict[str, str] = {}
_TOOL_OVERRIDES: dict[str, Path | str | None] = {
    "bb": None,
    "luci-auth": None,
    "luci_project": None,
}
_TOOL_ENV_VARS = {
    "bb": "BB_BIN",
    "luci-auth": "LUCI_AUTH_BIN",
}
_TOOL_PREBUILT_DIRS: dict[str, tuple[str, ...]] = {
    "bb": ("prebuilt", "tools", "buildbucket"),
    "luci-auth": ("prebuilt", "tools", "luci-auth"),
}


def resolve_tool_bin(
    fuchsia_root: Path | None,
    tool_name: str,
) -> Path | None:
    """Resolve an external CLI binary from explicit overrides, checkout prebuilts, or PATH."""
    override = _TOOL_OVERRIDES.get(tool_name)
    if not override and tool_name in _TOOL_ENV_VARS:
        override = os.environ.get(_TOOL_ENV_VARS[tool_name])
    if override:
        resolved = Path(override).expanduser().resolve()
        if resolved.is_file() and os.access(resolved, os.X_OK):
            return resolved
        raise FileNotFoundError(
            f"Configured {tool_name} binary is not executable: {resolved}"
        )

    search_dirs: list[str] = []
    prebuilt_dir = _TOOL_PREBUILT_DIRS.get(tool_name)
    if fuchsia_root is not None and prebuilt_dir is not None:
        search_dirs.append(str(fuchsia_root.joinpath(*prebuilt_dir)))
    home = Path.home()
    search_dirs.extend([str(home / ".local" / "bin"), str(home / "bin")])
    env_path = os.environ.get("PATH", "")
    if env_path:
        search_dirs.append(env_path)

    found = shutil.which(tool_name, path=os.pathsep.join(search_dirs))
    return Path(found) if found else None


def require_tool_bin(fuchsia_root: Path | None, tool_name: str) -> Path:
    """Resolve a required external CLI binary or raise FileNotFoundError."""
    resolved = resolve_tool_bin(fuchsia_root, tool_name)
    if resolved is not None:
        return resolved
    env_var = _TOOL_ENV_VARS.get(tool_name, tool_name.upper())
    raise FileNotFoundError(
        f"Executable {tool_name!r} not found in checkout prebuilts, ~/.local/bin, ~/bin, or PATH "
        f"(pass --{tool_name}-bin or set {env_var})"
    )


def _fetch_remote_gob_text(url: str) -> str | None:
    """Fetch and base64-decode a ?format=TEXT file from Gitiles once per process."""
    if url in _REMOTE_TEXT_CACHE:
        return _REMOTE_TEXT_CACHE[url]
    try:
        raw_b64 = _urlopen_bytes(url, timeout=15)
        decoded = base64.b64decode(raw_b64).decode("utf-8")
        _REMOTE_TEXT_CACHE[url] = decoded
        return decoded
    except Exception:
        return None


def parse_default_luci_project(fuchsia_root: Path) -> str:
    """Extract the roller LUCI project name from explicit override or //sdk/lib/c/README.md."""
    explicit_proj = _TOOL_OVERRIDES.get("luci_project") or os.environ.get(
        "LUCI_PROJECT", ""
    )
    if explicit_proj and re.fullmatch(r"[a-z0-9_-]+", explicit_proj.strip()):
        return explicit_proj.strip()

    readme = fuchsia_root / "sdk" / "lib" / "c" / "README.md"
    readme_text: str | None = None
    if readme.exists():
        readme_text = readme.read_text(encoding="utf-8")
    else:
        readme_text = _fetch_remote_gob_text(README_URL)
    if readme_text:
        m = re.search(
            r"\[LUCI\]:\s*https://[^\s]+/p/([^/\s]+)/",
            readme_text,
        )
        if m:
            return m.group(1)
    return "fuchsia"


def find_fuchsia_root(explicit_dir: Path | None = None) -> Path:
    """Locate the Fuchsia source checkout root if present, or fall back to cwd."""
    if explicit_dir is not None:
        return explicit_dir.expanduser().resolve()
    env_dir = os.environ.get("FUCHSIA_DIR")
    if env_dir and (Path(env_dir) / ".jiri_root").exists():
        return Path(env_dir).resolve()
    curr = Path(__file__).resolve().parent
    for parent in [curr, *curr.parents]:
        if (parent / "prebuilt" / "tools" / "buildbucket" / "bb").exists():
            return parent
        if (parent / "sdk" / "lib" / "c" / "manual-roll.sh").exists():
            dot_git = parent / ".git"
            if dot_git.is_file():
                try:
                    git_text = dot_git.read_text(encoding="utf-8").strip()
                    m = re.match(
                        r"^gitdir:\s*(.+)/\.git/worktrees/[^/]+$", git_text
                    )
                    if m:
                        main_checkout = (parent / m.group(1)).resolve()
                        if (
                            main_checkout
                            / "prebuilt"
                            / "tools"
                            / "buildbucket"
                            / "bb"
                        ).exists():
                            return main_checkout
                except OSError:
                    pass
            return parent
    return Path.cwd().resolve()


def parse_manual_roll_repos(fuchsia_root: Path) -> dict[str, str]:
    """Parse REPOS=([path]=manifest_project ...) from //sdk/lib/c/manual-roll.sh (local or Gitiles)."""
    manual_roll = fuchsia_root / "sdk" / "lib" / "c" / "manual-roll.sh"
    if manual_roll.exists():
        text = manual_roll.read_text(encoding="utf-8")
    else:
        text = _fetch_remote_gob_text(MANUAL_ROLL_URL) or ""
    if not text:
        return {
            v["path"]: v["manifest_project"] for v in DEFAULT_ROLLERS.values()
        }
    m = re.search(r"declare\s+-r\s+-A\s+REPOS=\((.*?)\)", text, re.DOTALL)
    if not m:
        return {
            v["path"]: v["manifest_project"] for v in DEFAULT_ROLLERS.values()
        }
    repos = {}
    for entry in re.finditer(r"\[([^\]]+)\]=([^\s\n]+)", m.group(1)):
        repos[entry.group(1).strip()] = entry.group(2).strip()
    return repos or {
        v["path"]: v["manifest_project"] for v in DEFAULT_ROLLERS.values()
    }


def parse_luci_scheduler_configs(fuchsia_root: Path) -> dict[str, dict]:
    """Discover roller jobs/builders by parsing generated luci-scheduler.cfg files."""
    gen_root = fuchsia_root / "integration" / "infra" / "config" / "generated"
    if not gen_root.exists():
        return {}

    # Map gitiles repo URL -> (luci_project, job_id)
    repo_to_job: dict[str, tuple[str, str]] = {}
    # Map (luci_project, job_id) -> job metadata
    jobs_meta: dict[tuple[str, str], dict] = {}

    for cfg_path in sorted(gen_root.glob("*/luci/luci-scheduler.cfg")):
        luci_project = cfg_path.parent.parent.name
        try:
            content = cfg_path.read_text()
        except OSError:
            continue

        for trig_match in re.finditer(
            r"trigger\s*\{(.*?)\n\}", content, re.DOTALL
        ):
            block = trig_match.group(1)
            repos = re.findall(r'repo:\s*"([^"]+)"', block)
            triggers = re.findall(r'triggers:\s*"([^"]+)"', block)
            for r_url in repos:
                for t_job in triggers:
                    if "roller" in t_job and "deployer" not in t_job:
                        repo_to_job[r_url.rstrip("/")] = (luci_project, t_job)

        for job_match in re.finditer(r"job\s*\{(.*?)\n\}", content, re.DOTALL):
            block = job_match.group(1)
            jid_m = re.search(r'^\s*id:\s*"([^"]+)"', block, re.MULTILINE)
            if not jid_m:
                continue
            jid = jid_m.group(1)
            sched_m = re.search(
                r'^\s*schedule:\s*"([^"]+)"', block, re.MULTILINE
            )
            bb_m = re.search(r"buildbucket\s*\{(.*?)\}", block, re.DOTALL)
            if not bb_m:
                continue
            bb_block = bb_m.group(1)
            bucket_m = re.search(r'bucket:\s*"([^"]+)"', bb_block)
            builder_m = re.search(r'builder:\s*"([^"]+)"', bb_block)
            if bucket_m and builder_m:
                jobs_meta[(luci_project, jid)] = {
                    "luci_project": luci_project,
                    "scheduler_job": jid,
                    "schedule": sched_m.group(1) if sched_m else "triggered",
                    "bucket": bucket_m.group(1),
                    "builder_name": builder_m.group(1),
                    "builder": f"{luci_project}/{bucket_m.group(1)}/{builder_m.group(1)}",
                }

    discovered_by_remote = {}
    for r_url, key in repo_to_job.items():
        if key in jobs_meta:
            discovered_by_remote[r_url] = jobs_meta[key]
    return discovered_by_remote


def get_luci_token(fuchsia_root: Path) -> str:
    """Obtain a LUCI OAuth token via luci-auth or LUCI_AUTH_CREDENTIAL_HELPER."""
    luci_auth = resolve_tool_bin(fuchsia_root, "luci-auth")
    luci_auth_err: subprocess.CalledProcessError | None = None
    if luci_auth is not None:
        res = subprocess.run(
            [str(luci_auth), "token"],
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode == 0 and res.stdout.strip():
            return res.stdout.strip()
        luci_auth_err = subprocess.CalledProcessError(
            res.returncode, res.args, output=res.stdout, stderr=res.stderr
        )

    cred_helper = os.environ.get("LUCI_AUTH_CREDENTIAL_HELPER", "").strip()
    if cred_helper:
        helper_path = Path(cred_helper).expanduser()
        if helper_path.is_file() and os.access(helper_path, os.X_OK):
            res = subprocess.run(
                [str(helper_path)],
                capture_output=True,
                text=True,
                check=True,
            )
            raw_out = res.stdout.strip()
            if raw_out.startswith("{"):
                parsed = json.loads(raw_out)
                tok = str(
                    parsed.get("token") or parsed.get("access_token") or ""
                ).strip()
                if tok:
                    return tok
                raise ValueError(
                    f"LUCI_AUTH_CREDENTIAL_HELPER ({helper_path}) JSON output missing non-empty token"
                )
            if raw_out:
                return raw_out.splitlines()[0].strip()
            raise ValueError(
                f"LUCI_AUTH_CREDENTIAL_HELPER ({helper_path}) returned empty output"
            )

    if luci_auth_err is not None:
        raise luci_auth_err
    raise FileNotFoundError(
        "Neither executable luci-auth nor LUCI_AUTH_CREDENTIAL_HELPER is configured"
    )


def scheduler_rpc(token: str, method: str, payload: dict) -> dict:
    """Call a LUCI Scheduler pRPC method."""
    req = urllib.request.Request(
        f"{SCHEDULER_PRPC_BASE}/{method}",
        data=json.dumps(payload).encode("utf-8"),
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
            "Accept": "application/json",
        },
        method="POST",
    )
    raw = urllib.request.urlopen(req, timeout=15).read().decode("utf-8")
    if raw.startswith(")]}"):
        raw = raw.split("\n", 1)[1]
    return json.loads(raw)


def resolve_live_scheduler_jobs(
    fuchsia_root: Path, rollers: dict[str, dict]
) -> None:
    """Query live LUCI Scheduler GetJobs so changing hex suffixes are always fresh."""
    try:
        token = get_luci_token(fuchsia_root)
    except Exception:
        return

    projects = {info["luci_project"] for info in rollers.values()}
    live_jobs_by_project: dict[str, list[str]] = {}
    for proj in projects:
        try:
            data = scheduler_rpc(token, "GetJobs", {"project": proj})
            live_jobs_by_project[proj] = [
                j["jobRef"]["job"]
                for j in data.get("jobs", [])
                if "jobRef" in j and "job" in j["jobRef"]
            ]
        except Exception:
            continue

    for roller_name, info in rollers.items():
        proj = info["luci_project"]
        live_list = live_jobs_by_project.get(proj, [])
        if not live_list or info["scheduler_job"] in live_list:
            continue
        # Match `<bucket>-<roller_name>` with any `-<hex>` suffix
        prefix = f"{info['bucket']}-{roller_name}"
        pattern = re.compile(rf"^{re.escape(prefix)}(?:-[0-9a-f]+)?$")
        matched = False
        for candidate in live_list:
            if pattern.match(candidate):
                info["scheduler_job"] = candidate
                matched = True
                break
        if not matched:
            any_bucket_pat = re.compile(
                rf"^([a-z0-9_.]+)-{re.escape(roller_name)}(?:-[0-9a-f]+)?$"
            )
            for candidate in live_list:
                m = any_bucket_pat.match(candidate)
                if m:
                    info["bucket"] = m.group(1)
                    info["builder"] = f"{proj}/{info['bucket']}/{roller_name}"
                    info["scheduler_job"] = candidate
                    break


def _urlopen_bytes(url: str, timeout: int = 15) -> bytes:
    """Fetch a URL with bounded retries on transient HTTP 429/5xx errors."""
    for attempt in range(3):
        try:
            with urllib.request.urlopen(url, timeout=timeout) as resp:
                return resp.read()
        except urllib.error.HTTPError as exc:
            if exc.code not in (429, 500, 502, 503, 504) or attempt == 2:
                raise
        except urllib.error.URLError:
            if attempt == 2:
                raise
        time.sleep(0.5 * (attempt + 1))
    raise RuntimeError(f"Unreachable retry exhaustion for {url}")


def discover_rollers_and_pending(
    fuchsia_root: Path,
) -> tuple[dict[str, dict], dict[str, dict]]:
    """Dynamically discover roller configs and pending upstream commits."""
    manifest_b64 = _urlopen_bytes(MANIFEST_URL, timeout=15)
    manifest_xml = base64.b64decode(manifest_b64).decode("utf-8")
    root = ET.fromstring(manifest_xml)

    path_to_proj = parse_manual_roll_repos(fuchsia_root)
    proj_to_path = {
        v["manifest_project"]: v["path"] for v in DEFAULT_ROLLERS.values()
    }
    proj_to_path.update({proj: path for path, proj in path_to_proj.items()})
    sched_by_remote = parse_luci_scheduler_configs(fuchsia_root)

    default_proj = parse_default_luci_project(fuchsia_root)
    # Index fallback defaults by manifest_project
    fallback_by_proj = {
        v["manifest_project"]: (
            k,
            {
                **v,
                "luci_project": default_proj,
                "builder": f"{default_proj}/{v['bucket']}/{k}",
                "scheduler_job": f"{v['bucket']}-{k}",
            },
        )
        for k, v in DEFAULT_ROLLERS.items()
    }

    raw_rollers: dict[str, dict] = {}
    raw_pending: dict[str, dict] = {}

    for proj_el in root.findall("./projects/project"):
        proj_name = proj_el.attrib.get("name")
        if proj_name not in proj_to_path:
            continue
        rev = proj_el.attrib["revision"]
        remote = proj_el.attrib["remote"].rstrip("/")
        rel_path = proj_el.attrib.get("path", proj_to_path[proj_name])

        short_name = f"{proj_name.split('/')[-1]}-roller"
        fb_name, fb_info = fallback_by_proj.get(
            proj_name,
            (
                short_name,
                {
                    "luci_project": default_proj,
                    "bucket": "global.roller",
                    "builder": f"{default_proj}/global.roller/{short_name}",
                    "scheduler_job": f"global.roller-{short_name}",
                    "manifest_project": proj_name,
                    "remote": remote,
                    "path": rel_path,
                    "schedule": "triggered",
                },
            ),
        )

        cfg_meta = sched_by_remote.get(remote, {})
        roller_name = cfg_meta.get("builder_name", fb_name)
        raw_rollers[roller_name] = {
            "luci_project": cfg_meta.get(
                "luci_project", fb_info["luci_project"]
            ),
            "bucket": cfg_meta.get("bucket", fb_info["bucket"]),
            "builder": cfg_meta.get("builder", fb_info["builder"]),
            "scheduler_job": cfg_meta.get(
                "scheduler_job", fb_info["scheduler_job"]
            ),
            "manifest_project": proj_name,
            "remote": remote,
            "path": rel_path,
            "schedule": cfg_meta.get("schedule", fb_info["schedule"]),
        }

        log_url = f"{remote}/+log/{rev}..refs/heads/main?format=JSON"
        raw = _urlopen_bytes(log_url, timeout=15).decode("utf-8")
        if raw.startswith(")]}"):
            raw = raw.split("\n", 1)[1]
        data = json.loads(raw)
        commits = data.get("log", [])
        head_rev = commits[0]["commit"] if commits else rev
        parsed_commits = []
        commit_epochs: list[float] = []
        for c in commits:
            t_str = c.get("committer", {}).get("time", "")
            c_epoch: float | None = None
            if t_str:
                try:
                    c_epoch = datetime.datetime.strptime(
                        t_str, "%a %b %d %H:%M:%S %Y %z"
                    ).timestamp()
                    commit_epochs.append(c_epoch)
                except ValueError:
                    pass
            parsed_commits.append(
                {
                    "commit": c["commit"],
                    "short_sha": c["commit"][:12],
                    "subject": c["message"].splitlines()[0],
                    "author": c.get("author", {}).get("email", ""),
                    "time": t_str,
                    "epoch": c_epoch,
                }
            )
        raw_pending[roller_name] = {
            "project": proj_name,
            "remote": remote,
            "pinned_revision": rev,
            "upstream_head": head_rev,
            "pending_count": len(commits),
            "oldest_pending_epoch": (
                commit_epochs[-1] if commit_epochs else None
            ),
            "newest_pending_epoch": (
                commit_epochs[0] if commit_epochs else None
            ),
            "pending_commits": parsed_commits,
        }

    ordered_names = [k for k in DEFAULT_ROLLERS if k in raw_rollers] + [
        k for k in raw_rollers if k not in DEFAULT_ROLLERS
    ]
    rollers = {k: raw_rollers[k] for k in ordered_names}
    pending = {k: raw_pending[k] for k in ordered_names}

    resolve_live_scheduler_jobs(fuchsia_root, rollers)
    return rollers, pending


def _decode_json_stream(raw: str) -> list[dict]:
    """Decode newline/whitespace-delimited JSON objects emitted by bb ls -json."""
    items = []
    decoder = json.JSONDecoder()
    raw = raw.strip()
    pos = 0
    while pos < len(raw):
        while pos < len(raw) and raw[pos].isspace():
            pos += 1
        if pos >= len(raw):
            break
        try:
            obj, idx = decoder.raw_decode(raw[pos:])
            items.append(obj)
            pos += idx
        except json.JSONDecodeError:
            break
    return items


def fetch_recent_builds(
    fuchsia_root: Path, builder: str, count: int = 3
) -> list[dict]:
    """Run `bb ls` for a single roller builder and return parsed JSON records."""
    bb_bin = require_tool_bin(fuchsia_root, "bb")
    res = subprocess.run(
        [
            str(bb_bin),
            "ls",
            "-n",
            str(count),
            "-json",
            "-fields",
            "id,status,create_time,end_time,summary_markdown,tags",
            builder,
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    return _decode_json_stream(res.stdout)


def fetch_last_failed_build(
    fuchsia_root: Path, builder: str, recent_builds: list[dict]
) -> dict | None:
    """Return the most recent failed build, querying bb ls -status failure if needed."""
    for b in recent_builds:
        if b.get("status") in ("FAILURE", "INFRA_FAILURE"):
            return b
    bb_bin = require_tool_bin(fuchsia_root, "bb")
    res = subprocess.run(
        [
            str(bb_bin),
            "ls",
            "-n",
            "1",
            "-status",
            "failure",
            "-json",
            "-fields",
            "id,status,create_time,end_time,summary_markdown,tags",
            builder,
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        return None
    failed = _decode_json_stream(res.stdout)
    return failed[0] if failed else None


def update_scheduler_job_from_builds(
    roller_info: dict, builds: list[dict]
) -> None:
    """Extract scheduler_job_id tag or Retrigger URL from recent builds if newer."""
    for b in builds:
        for t in b.get("tags", []):
            if t.get("key") == "scheduler_job_id" and "/" in t.get("value", ""):
                proj, job_id = t["value"].split("/", 1)
                roller_info["luci_project"] = proj
                roller_info["scheduler_job"] = job_id
                return
        summary = b.get("summaryMarkdown", "")
        m = re.search(
            r"https://luci-scheduler\.appspot\.com/jobs/([^/\s\)]+)/([^/\s\)]+)",
            summary,
        )
        if m:
            roller_info["luci_project"] = m.group(1)
            roller_info["scheduler_job"] = m.group(2)
            return


def inspect_roll_build_steps(fuchsia_root: Path, build_id: str) -> dict:
    """Inspect build steps for Gerrit CL/patchset, commit count, revision, and whether it restored a prior CL."""
    info: dict = {
        "cl_num": None,
        "patchset": None,
        "commit_count": None,
        "roll_revision": None,
        "restored_previous_attempt": False,
    }
    bb_bin = resolve_tool_bin(fuchsia_root, "bb")
    if bb_bin is None:
        return info
    res = subprocess.run(
        [str(bb_bin), "get", str(build_id), "-steps"],
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        return info

    out = res.stdout
    matches = re.findall(
        r"change%22%3A\+%22(\d+)%22%2C\+%22patchset%22%3A\+%22(\d+)%22",
        out,
    )
    if matches:
        info["cl_num"], info["patchset"] = matches[-1]
    else:
        m_cl = re.findall(
            r"https://fuchsia-review\.googlesource\.com/(?:c/fuchsia/\+/)?(\d+)",
            out,
        )
        if m_cl:
            info["cl_num"] = m_cl[-1]

    m_commits = re.search(
        r'Step "get gerrit change numbers for [^|]+\|(\d+) commits?"',
        out,
    )
    if m_commits:
        info["commit_count"] = int(m_commits.group(1))

    m_rev = re.search(r'Step "roll ([0-9a-f]{12,40})"', out)
    if m_rev:
        info["roll_revision"] = m_rev.group(1)

    has_restore_step = 'Step "restore CL from previous roll attempt"' in out
    ps_int = (
        int(info["patchset"])
        if info["patchset"] and str(info["patchset"]).isdigit()
        else 1
    )
    info["restored_previous_attempt"] = has_restore_step or ps_int > 1
    return info


def describe_roll_attempt(
    step_info: dict, prev_step_info: dict | None = None
) -> str:
    """Format whether a roll run restored a previous roll attempt or is a new roll with more commits."""
    count = step_info.get("commit_count")
    rev = (step_info.get("roll_revision") or "")[:12]
    ps = step_info.get("patchset")
    rev_part = f" to {rev}" if rev else ""

    if step_info.get("restored_previous_attempt"):
        count_part = (
            f"same {count} commit(s){rev_part}"
            if count is not None
            else f"same commit{rev_part}"
        )
        ps_part = f", patchset {ps}" if ps else ""
        return f"restored previous roll attempt ({count_part}{ps_part})"

    prev_count = prev_step_info.get("commit_count") if prev_step_info else None
    if (
        count is not None
        and prev_count is not None
        and count > prev_count
        and step_info.get("roll_revision")
        != prev_step_info.get("roll_revision")
    ):
        delta = count - prev_count
        return (
            f"new roll (+{delta} commit(s) over previous failed run: "
            f"{count} vs {prev_count} commit(s){rev_part})"
        )
    if count is not None:
        return f"new roll ({count} commit(s){rev_part})"
    if rev or step_info.get("cl_num"):
        return f"new roll{rev_part}"
    return ""


def _first_meaningful_summary_line(summary_md: str) -> str:
    """Return a concise single-line summary of a Buildbucket summaryMarkdown, including multi-test bullet items."""
    lines = [
        line.strip() for line in (summary_md or "").splitlines() if line.strip()
    ]
    lines = [line for line in lines if not line.startswith("```")]
    if not lines:
        return ""
    is_false_rejection = any(
        "false rejection" in line.lower() for line in lines[:3]
    )
    for idx, line in enumerate(lines):
        if "original failure continues below" in line.lower() and idx + 1 < len(
            lines
        ):
            lines = lines[idx + 1 :]
            break
    first = lines[0]
    suffix = " [false rejection]" if is_false_rejection else ""
    if re.match(r"^\d+\s+tests?\s+failed:?$", first, re.IGNORECASE):
        bullets = []
        for extra in lines[1:]:
            if extra.startswith(("-", "*")):
                item = extra.lstrip("-* ").strip()
                m_pkg = re.search(
                    r"fuchsia-pkg://[^/\s`]+/([^#\s`]+)(?:#meta/([^\s`]+))?",
                    item,
                )
                if m_pkg:
                    pkg, comp = m_pkg.group(1), m_pkg.group(2)
                    if comp and comp not in (
                        "integration_test.cm",
                        "test-root.cm",
                        "default.cm",
                    ):
                        bullets.append(f"`{comp}`")
                    elif comp:
                        bullets.append(f"`{pkg}#meta/{comp}`")
                    else:
                        bullets.append(f"`{pkg}`")
                else:
                    bullets.append(item)
        if bullets:
            shown = ", ".join(bullets[:3])
            if len(bullets) > 3:
                shown += f", +{len(bullets) - 3} more"
            return f"{first.rstrip(':')}: {shown}{suffix}"
    return f"{first}{suffix}" if suffix not in first else first


def extract_gerrit_url_from_summary(summary_md: str) -> str | None:
    """Extract the fallback Gerrit URL from a roller build's summaryMarkdown."""
    m = re.search(
        r"https://fuchsia-review\.googlesource\.com/[^\s\)]+",
        summary_md or "",
    )
    return m.group(0) if m else None


def fetch_cl_builds(
    fuchsia_root: Path, change_num: str, patchset: str | None = None
) -> tuple[str, list[dict], str | None]:
    """Return (cl_url, builds, error) for a Gerrit CL from Buildbucket."""
    cl_url = f"https://fuchsia-review.googlesource.com/c/fuchsia/+/{change_num}"
    if patchset:
        cl_url += f"/{patchset}"
    else:
        cl_url += "/1"

    bb_bin = resolve_tool_bin(fuchsia_root, "bb")
    if bb_bin is None:
        return cl_url, [], "bb executable not found"

    res = subprocess.run(
        [str(bb_bin), "ls", "-cl", cl_url, "-json"],
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        return cl_url, [], res.stderr.strip()
    return cl_url, _decode_json_stream(res.stdout), None


DOWNSTREAM_WRAPPER_PATTERN = re.compile(
    r"(?:"
    r"\bdownstream presubmits? failed\b|"
    r"\bexternal tryjobs? failed\b|"
    r"\bfailed to roll changes:\s*presubmit failed\b"
    r")",
    re.IGNORECASE,
)


def _resolve_downstream_leaf_builds(
    fuchsia_root: Path,
    build_id: str,
    cache: dict[str, list[dict]] | None = None,
    _depth: int = 0,
) -> list[dict]:
    """Follow linked Buildbucket child IDs in failing steps up to depth 3."""
    bid_key = str(build_id)
    if _depth > 3 or not re.fullmatch(r"[0-9]{15,25}", bid_key):
        return []
    if cache is not None and bid_key in cache:
        return cache[bid_key]
    if cache is not None:
        cache[bid_key] = []

    bb_bin = resolve_tool_bin(fuchsia_root, "bb")
    if bb_bin is None:
        return []
    try:
        with subprocess.Popen(
            [str(bb_bin), "get", "-json", "-steps", bid_key],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        ) as proc:
            assert proc.stdout is not None
            try:
                b_data = json.load(proc.stdout)
            except json.JSONDecodeError:
                b_data = None
            if proc.wait() != 0 or not isinstance(b_data, dict):
                return []
    except OSError:
        return []

    child_ids: list[str] = []
    for step in b_data.get("steps") or []:
        if step.get("status") not in ("FAILURE", "INFRA_FAILURE"):
            continue
        step_md = step.get("summaryMarkdown") or ""
        for m_id in re.finditer(
            r"(?:cr-buildbucket\.appspot\.com/build|ci\.chromium\.org/b)/([0-9]{15,25})",
            step_md,
        ):
            cid = m_id.group(1)
            if cid != bid_key and cid not in child_ids:
                child_ids.append(cid)

    if not child_ids:
        result = [b_data] if _depth > 0 else []
    elif len(child_ids) > 4:
        result = []
    else:
        leaves: list[dict] = []
        for cid in child_ids:
            sub = _resolve_downstream_leaf_builds(
                fuchsia_root, cid, cache=cache, _depth=_depth + 1
            )
            if not sub:
                return []
            leaves.extend(sub)
        result = leaves

    if cache is not None:
        cache[bid_key] = result
    return result


def _format_downstream_leaf_note(leaf_builds: list[dict]) -> str:
    """Format a short bracketed note summarizing leaf child build failures."""
    if not leaf_builds:
        return ""
    parts: list[str] = []
    for lb in leaf_builds[:2]:
        lb_status = lb.get("status", "FAILURE")
        lb_first = _first_meaningful_summary_line(
            lb.get("summaryMarkdown", "") or ""
        )
        parts.append(
            f"leaf {lb_status}: {lb_first}" if lb_first else f"leaf {lb_status}"
        )
    if len(leaf_builds) > 2:
        parts.append(f"+{len(leaf_builds) - 2} more")
    return f" [{'; '.join(parts)}]"


def run_triage_cl(
    fuchsia_root: Path,
    change_num: str,
    patchset: str | None = None,
    builds: list[dict] | None = None,
    subbuild_cache: dict[str, list[dict]] | None = None,
) -> tuple[str, str]:
    """Query Buildbucket for all tryjobs on a Gerrit CL and return (report_md, brief_summary)."""
    if builds is None:
        cl_url, builds, err = fetch_cl_builds(
            fuchsia_root, change_num, patchset
        )
        if err is not None:
            return err, f"CL {cl_url}: {err}"
    else:
        cl_url = (
            f"https://fuchsia-review.googlesource.com/c/fuchsia/+/{change_num}"
            + (f"/{patchset}" if patchset else "/1")
        )

    lines = [f"# CI Triage Report for CL: {cl_url}", ""]
    if not builds:
        lines.append("No builds found for this CL on Buildbucket.")
        return "\n".join(lines), f"CL {cl_url}: no tryjob builds found"

    success = [b for b in builds if b.get("status") == "SUCCESS"]
    failed = [
        b for b in builds if b.get("status") in ("FAILURE", "INFRA_FAILURE")
    ]
    running = [b for b in builds if b.get("status") in ("STARTED", "SCHEDULED")]

    lines.append(
        f"**Summary:** Total Builds: `{len(builds)}` | "
        f"Passed: `{len(success)}` | "
        f"Failed: `{len(failed)}` | "
        f"In-Progress: `{len(running)}`"
    )
    lines.append("")
    if not failed:
        lines.append("### Status: All completed builds passed!")
        if running:
            lines.append(f"> Note: {len(running)} builds are still running.")
        brief = (
            f"{cl_url} ({len(success)}/{len(builds)} passed, "
            f"0 failed, {len(running)} running)"
        )
        return "\n".join(lines), brief

    lines.append(f"## Failing Tryjobs ({len(failed)})")
    lines.append("")
    lines.append("| Builder | Status | Build ID | Summary |")
    lines.append("| :--- | :--- | :--- | :--- |")
    failed_names = {b.get("builder", {}).get("builder", "") for b in failed}
    brief_items = []
    for b in sorted(
        failed, key=lambda x: x.get("builder", {}).get("builder", "")
    ):
        bid = b.get("id", "unknown")
        b_name = b.get("builder", {}).get("builder", "unknown")
        st = b.get("status", "FAILURE")
        raw_summary = b.get("summaryMarkdown", "") or ""
        first_line = _first_meaningful_summary_line(raw_summary)
        if DOWNSTREAM_WRAPPER_PATTERN.search(raw_summary):
            leaf_builds = _resolve_downstream_leaf_builds(
                fuchsia_root, str(bid), cache=subbuild_cache
            )
            first_line += _format_downstream_leaf_note(leaf_builds)
        lines.append(f"| **{b_name}** | `{st}` | `{bid}` | {first_line} |")
        if (
            b_name == "run-postsubmit-tryjobs"
            or f"{b_name}-subbuild" in failed_names
        ):
            continue
        display_name = b_name.removesuffix("-subbuild")
        brief_items.append(
            f"{display_name} ({first_line})" if first_line else display_name
        )
    if not brief_items:
        brief_items = [
            b.get("builder", {}).get("builder", "unknown") for b in failed
        ]
    shown = "; ".join(brief_items[:3])
    if len(brief_items) > 3:
        shown += f"; +{len(brief_items) - 3} more"
    brief = f"{cl_url} ({len(failed)}/{len(builds)} failed: {shown})"
    return "\n".join(lines), brief


REAL_FAILURE_PATTERNS = re.compile(
    r"(?:"
    r"sdk/lib/c(?:/|\b)|"
    r"sdk/lib/ld(?:/|\b)|"
    r"src/lib/elfldltl|"
    r"third_party/llvm-libc|"
    r"third_party/scudo|"
    r"third_party/linux-syscall-support|"
    r"llvm-libc|"
    r"gwp[_-]asan|"
    r"linux[_-]syscall[_-]support|"
    r"\bscudo\b|"
    r"zircon/system/ulib/c(?:/|\b)|"
    r"zircon/third_party/ulib/musl|"
    r"zircon/system/utest/core|"
    r"(?<![A-Za-z0-9_-])(?:boot[_-])?libc[_-]unittests\b|"
    r"(?<![A-Za-z0-9_-])libc[_-](?:sanitizer[_-])?tests?\b|"
    r"(?<![A-Za-z0-9_-])c[_-]ulib[_-]tests?\b|"
    r"(?<![A-Za-z0-9_-])scudo[_-]unittests\b|"
    r"(?<![A-Za-z0-9_-])gwp[_-]asan[_-]tests?\b|"
    r"(?<![A-Za-z0-9_-])core[_-]tests\b|"
    r"\buserboot\b|"
    r"(?<![A-Za-z0-9_-])ld[_-](?:unittests|tests)\b|"
    r"(?<![A-Za-z0-9_-])dl[_-](?:unittests|tests)\b|"
    r"elfldltl|"
    r"\.ifs\b|"
    r"ifs_shared_library|"
    r"golden.*(?:sdk/lib/c|libc)|"
    r"undefined symbol|"
    r"duplicate symbol|"
    r"ld\.lld:\s*error:"
    r")",
    re.IGNORECASE,
)

UNRELATED_FLAKE_PATTERNS = re.compile(
    r"(?:"
    r"Fastboot_error|"
    r"Timeout_attempting_to_reach_target|"
    r"Target_specification_.*_was_not_found|"
    r"botanist_ERROR|"
    r"could_not_resolve_target_IP_address|"
    r"failed to establish ssh|"
    r"sys_config:\s*ERROR|"
    r"astro_[a-z]+_release_to_canary|"
    r"fx_script_tests\.sh|"
    r"compare built artifacts in gen/build/bazel|"
    r"verify_bazel2gn|"
    r"out of sync with BUILD\.bazel|"
    r"bazel_target_can_only_be_referenced_by_one_bazel_action|"
    r"FAILED:\s*\[code=\d+\]\s*\S+\.clippy\b|"
    r"This failure may be a false rejection|"
    r"bot_died|"
    r"timed out|"
    r"mypy_checked|"
    r"bazel_tests_utils\.py|"
    r"screen-capture|"
    r"obj/vendor/"
    r")",
    re.IGNORECASE,
)

_NINJA_AUX_SUFFIXES = (
    ".stamp",
    ".rmeta",
    ".d",
    ".rsp",
    ".debug_symbols.json",
    ".sym",
    ".map",
    ".toc",
)


def _extract_ninja_failed_targets(summary_md: str) -> list[str]:
    """Extract normalized Ninja output target names from FAILED lines."""
    targets: list[str] = []
    for m in re.finditer(
        r"^[ \t]*FAILED:[ \t]*(?:\[code=\d+\][ \t]+)?([^\r\n]+)",
        summary_md or "",
        re.MULTILINE,
    ):
        line_rest = m.group(1).strip()
        if not line_rest or re.match(
            r"^(?:Build\s+did\s+not\b|Streaming\s+build\b)",
            line_rest,
            re.IGNORECASE,
        ):
            continue
        raw_tokens = line_rest.split()
        line_targets: list[str] = []
        fallback_targets: list[str] = []
        for tok in raw_tokens:
            tok = tok.strip("`'\",;")
            if (
                not tok
                or tok.startswith(("-", "../../", "/"))
                or "=" in tok
                or tok in ("&&", "||", ";", "|")
            ):
                break
            if not re.fullmatch(r"[A-Za-z0-9_./+-]+", tok):
                continue
            if tok.endswith(".clippy") and tok.startswith("gen/"):
                norm = tok.removeprefix("gen/")
            else:
                norm = tok.rsplit("/", 1)[-1]
            if not norm:
                continue
            if norm.endswith(_NINJA_AUX_SUFFIXES):
                fallback_targets.append(norm)
            else:
                line_targets.append(norm)
        for cand in line_targets or fallback_targets[:1]:
            if cand not in targets:
                targets.append(cand)
    return targets


def _extract_failure_signatures(builder: str, summary_md: str) -> list[str]:
    """Extract normalized failure signatures for tracking persistent unrelated failures across builds/rollers."""
    sigs: list[str] = []
    for m in re.finditer(
        r"fuchsia-pkg://[^/\s`]+/([^#\s`]+)(?:#meta/([^\s`]+))?",
        summary_md or "",
    ):
        pkg, comp = m.group(1), m.group(2)
        if comp and comp not in (
            "integration_test.cm",
            "test-root.cm",
            "default.cm",
        ):
            sigs.append(f"test:{comp}")
        else:
            sigs.append(f"test:{pkg}")

    for ninja_target in _extract_ninja_failed_targets(summary_md or ""):
        sigs.append(f"target:{ninja_target}")

    for m_host in re.finditer(
        r"(?:host_x64|linux_x64|host_arm64)/(?!obj/)[^\s`]+/([A-Za-z0-9_.-]+)",
        summary_md or "",
    ):
        host_bin = m_host.group(1)
        if not host_bin.endswith(
            (*_NINJA_AUX_SUFFIXES, ".json", ".o", ".a", ".so")
        ):
            sigs.append(f"test:{host_bin}")

    for m_task in re.finditer(
        r"failed to process test results for \d+ tasks?:\s*([^\s`\[]+)",
        summary_md or "",
        re.IGNORECASE,
    ):
        task_name = re.sub(r"-\(\d+\)$", "", m_task.group(1).strip())
        sigs.append(f"task:{task_name}")

    for tok in (
        "bazel_tests_utils.py",
        "verify_bazel2gn",
        "bazel_target_can_only_be_referenced_by_one_bazel_action",
        "mypy_checked",
        "Fastboot_error",
        "Timeout_attempting_to_reach_target",
        "botanist_ERROR",
        "sys_config",
        "compare built artifacts in gen/build/bazel",
    ):
        if tok.lower() in (summary_md or "").lower():
            sigs.append(f"step:{tok}")

    if not sigs:
        norm_builder = re.sub(r"-rust(?=-|$)", "", builder)
        sigs.append(f"builder:{norm_builder}")

    seen = set()
    unique_sigs = []
    for s in sigs:
        if s not in seen:
            seen.add(s)
            unique_sigs.append(s)
    return unique_sigs


# Path components too generic to identify a component in a revert subject.
_GENERIC_DIRS = frozenset(
    (
        "core",
        "main",
        "test",
        "tests",
        "util",
        "utils",
        "common",
        "impl",
        "fuchsia",
        "commit",
        "change",
        "revert",
        "reverts",
        "review",
        "reason",
        "original",
    )
)


def _extract_failure_keywords(signatures: list[str]) -> list[str]:
    """Extract search keywords from failure signatures to match against gardener reverts/fixes on main."""
    keywords: list[str] = []
    for sig in signatures:
        kind, _, val = sig.partition(":")
        if kind == "builder" or not val:
            continue
        if val in (
            "verify_bazel2gn",
            "bazel_target_can_only_be_referenced_by_one_bazel_action",
        ) or val.endswith(
            ".bazel_target_can_only_be_referenced_by_one_bazel_action"
        ):
            keywords.extend(["bazel2gn", "bazel_migration"])
        clean = val
        if "/" in clean:
            clean = re.sub(r"^(?:src|zircon|sdk|tools|vendor)/", "", clean)
            clean = re.sub(
                r"/(?:bin|lib)(?:_(?:test|unittests))?(?:\.clippy)?$",
                "",
                clean,
            )
        clean = re.sub(
            r"\.(?:cm|py|sh|cc|rs|clippy|bazel_target_can_only_be_referenced_by_one_bazel_action)(?:\.host)?$",
            "",
            clean,
        )
        clean = re.sub(r"\.host$", "", clean)
        clean = re.sub(
            r"[-_](?:(?:bin|lib|integration|unit)[-_])?tests?$",
            "",
            clean,
            flags=re.IGNORECASE,
        )
        low = clean.lower()
        if len(low) >= 4 and low not in _GENERIC_DIRS:
            keywords.append(low)
            norm_sep = low.replace("/", "_").replace("-", "_")
            if norm_sep not in _GENERIC_DIRS:
                keywords.append(norm_sep)
                keywords.append(norm_sep.replace("_", "-"))
            # Gardener reverts name the component (e.g. `[pkg-resolver]`),
            # not its source directory, so key on the last path component.
            base = low.rsplit("/", 1)[-1]
            if base != low and len(base) >= 4 and base not in _GENERIC_DIRS:
                base_sep = base.replace("-", "_")
                keywords.extend([base, base_sep, base_sep.replace("_", "-")])
            else:
                base_sep = norm_sep
            parts = [p for p in base_sep.split("_") if p]
            if len(parts) >= 2:
                keywords.append("".join(f"[{p}]" for p in parts[:3]))
    return sorted(set(keywords))


def _parse_iso_utc(ts_str: str | None) -> datetime.datetime | None:
    """Parse an ISO-8601 UTC timestamp string from Buildbucket or LUCI."""
    if not ts_str:
        return None
    try:
        if "." in ts_str:
            main_p, frac = ts_str.split(".", 1)
            frac_digits = frac.rstrip("Z")[:6]
            clean = f"{main_p}.{frac_digits}+00:00"
        else:
            clean = ts_str.rstrip("Z") + "+00:00"
        return datetime.datetime.fromisoformat(clean)
    except Exception:
        return None


def _is_unrelated_leaf_build(leaf_build: dict) -> bool:
    """Return True when a resolved leaf child build is an unrelated infra/test flake."""
    lb_status = leaf_build.get("status", "FAILURE")
    lb_summary = leaf_build.get("summaryMarkdown", "") or ""
    if REAL_FAILURE_PATTERNS.search(lb_summary):
        return False
    lb_first = _first_meaningful_summary_line(lb_summary)
    return (
        lb_status == "INFRA_FAILURE"
        or bool(UNRELATED_FLAKE_PATTERNS.search(lb_summary))
        or bool(re.search(r"^\d+\s+tests?\s+failed:", lb_first, re.IGNORECASE))
    )


def classify_roll_failures(
    roller_name: str,
    latest_build: dict,
    latest_steps: dict,
    cl_builds: list[dict],
    fuchsia_root: Path | None = None,
    subbuild_cache: dict[str, list[dict]] | None = None,
    luci_project: str = "fuchsia",
) -> dict:
    """Classify a roller build's failures into unrelated flakes vs actionable issues."""
    failed = [
        b for b in cl_builds if b.get("status") in ("FAILURE", "INFRA_FAILURE")
    ]
    failed_names = {b.get("builder", {}).get("builder", "") for b in failed}
    leaf_failed = [
        b
        for b in sorted(
            failed, key=lambda x: x.get("builder", {}).get("builder", "")
        )
        if b.get("builder", {}).get("builder", "") != "run-postsubmit-tryjobs"
        and f"{b.get('builder', {}).get('builder', '')}-subbuild"
        not in failed_names
    ]

    actionable: list[dict] = []
    flakes: list[dict] = []
    flake_signatures: list[str] = []
    exonerated_targets: set[str] = set()

    def _record_flake(flake_entry: dict, note: str = "") -> None:
        if note and note not in flake_entry["first_line"]:
            flake_entry[
                "first_line"
            ] = f"{flake_entry['first_line']} {note}".strip()
        flakes.append(flake_entry)
        for s in flake_entry.get("signatures", []):
            if s not in flake_signatures:
                flake_signatures.append(s)

    for b in leaf_failed:
        b_name = (
            b.get("builder", {})
            .get("builder", "unknown")
            .removesuffix("-subbuild")
        )
        summary = b.get("summaryMarkdown", "") or ""
        first_line = _first_meaningful_summary_line(summary)
        sigs = _extract_failure_signatures(b_name, summary)
        ninja_targets = _extract_ninja_failed_targets(summary)
        entry = {
            "build_id": b.get("id", "unknown"),
            "builder": b_name,
            "status": b.get("status", "FAILURE"),
            "first_line": first_line,
            "summary": summary,
            "signatures": sigs,
            "ninja_targets": ninja_targets,
            "matched_real_pattern": False,
        }
        if REAL_FAILURE_PATTERNS.search(summary):
            entry["matched_real_pattern"] = True
            actionable.append(entry)
        elif (
            b.get("status") == "INFRA_FAILURE"
            or UNRELATED_FLAKE_PATTERNS.search(summary)
            or re.search(r"^\d+\s+tests?\s+failed:", first_line, re.IGNORECASE)
        ):
            if "false rejection" in summary.lower():
                exonerated_targets.update(ninja_targets)
            _record_flake(entry)
        elif fuchsia_root is not None and DOWNSTREAM_WRAPPER_PATTERN.search(
            summary
        ):
            leaf_builds = _resolve_downstream_leaf_builds(
                fuchsia_root, str(b.get("id", "")), cache=subbuild_cache
            )
            entry["first_line"] += _format_downstream_leaf_note(leaf_builds)
            if leaf_builds and all(
                _is_unrelated_leaf_build(lb) for lb in leaf_builds
            ):
                _record_flake(entry)
            else:
                actionable.append(entry)
        else:
            actionable.append(entry)

    # Propagate LUCI [false rejection] exonerations across sibling builders on
    # the same CL that failed on the exact same non-libc Ninja target(s).
    if exonerated_targets and actionable:
        still_actionable: list[dict] = []
        for entry in actionable:
            entry_targets = set(entry.get("ninja_targets") or [])
            if (
                not entry.get("matched_real_pattern")
                and entry_targets
                and entry_targets <= exonerated_targets
            ):
                _record_flake(entry, "[sibling false rejection]")
            else:
                still_actionable.append(entry)
        actionable = still_actionable

    # For remaining fallback failures that did not match REAL_FAILURE_PATTERNS,
    # check whether the exact same non-builder signature is also failing on
    # global.ci or was reverted on fuchsia.git main after the roll started.
    fallback_entries = [
        e for e in actionable if not e.get("matched_real_pattern")
    ]
    if fuchsia_root is not None and fallback_entries:
        specific_sigs = sorted(
            {
                s
                for e in fallback_entries
                for s in e.get("signatures", [])
                if not s.startswith("builder:")
            }
        )
        if specific_sigs:
            since_dt = _parse_iso_utc(latest_build.get("createTime"))
            ci_check = check_ci_builders_for_flakes(
                fuchsia_root,
                luci_project,
                fallback_entries,
                specific_sigs,
                since_dt,
            )
            matched_ci_sigs = set(ci_check.get("matched_signatures", []))
            gardener_check = fetch_gardener_and_main_fixes(
                since_dt, _extract_failure_keywords(specific_sigs)
            )
            revert_subjects = [
                r.get("subject", "").lower()
                for r in gardener_check.get("reverts_since_roll", [])
            ]
            still_actionable = []
            for entry in actionable:
                if entry.get("matched_real_pattern"):
                    still_actionable.append(entry)
                    continue
                entry_sigs = [
                    s
                    for s in entry.get("signatures", [])
                    if not s.startswith("builder:")
                ]
                entry_kws = _extract_failure_keywords(entry_sigs)
                if set(entry_sigs) & matched_ci_sigs:
                    _record_flake(entry, "[also failing on global.ci]")
                elif (
                    entry_kws
                    and revert_subjects
                    and any(
                        kw in r_subj
                        for kw in entry_kws
                        for r_subj in revert_subjects
                    )
                ):
                    _record_flake(entry, "[reverted on main]")
                else:
                    still_actionable.append(entry)
            actionable = still_actionable

    # Also detect when the roller build itself failed before/outside CQ tryjobs
    latest_status = latest_build.get("status", "UNKNOWN")
    if (
        latest_status in ("FAILURE", "INFRA_FAILURE")
        and not actionable
        and not flakes
    ):
        roller_summary = latest_build.get("summaryMarkdown", "") or ""
        first_line = _first_meaningful_summary_line(roller_summary)
        if "tryjobs failed" not in roller_summary.lower():
            actionable.append(
                {
                    "build_id": latest_build.get("id", "unknown"),
                    "builder": roller_name,
                    "status": latest_status,
                    "first_line": first_line or "roller recipe step failed",
                    "summary": roller_summary,
                    "signatures": [],
                }
            )

    cl_num = latest_steps.get("cl_num")
    roll_rev = (latest_steps.get("roll_revision") or "")[:12]
    issue_key = None
    issue_title = None
    if actionable:
        primary = actionable[0]
        safe_roller = (
            roller_name
            if re.fullmatch(r"[A-Za-z0-9_.-]+", str(roller_name))
            else "roller"
        )
        safe_builder = (
            primary["builder"]
            if re.fullmatch(r"[A-Za-z0-9_.-]+", str(primary.get("builder", "")))
            else "builder"
        )
        safe_cl = (
            str(cl_num)
            if cl_num and re.fullmatch(r"[0-9]+", str(cl_num))
            else None
        )
        safe_bid = (
            str(latest_build.get("id", ""))
            if re.fullmatch(r"[0-9]+", str(latest_build.get("id", "")))
            else "unknown"
        )
        safe_rev = roll_rev if re.fullmatch(r"[0-9a-f]{7,40}", roll_rev) else ""
        sig_token = "build_failure"
        for cand_sig in primary.get("signatures") or []:
            if re.fullmatch(r"[A-Za-z0-9_./:-]{1,64}", str(cand_sig)):
                sig_token = str(cand_sig)
                break
        target_label = f"fxr/{safe_cl}" if safe_cl else f"build {safe_bid}"
        rev_suffix = f" ({safe_rev})" if safe_rev else ""
        issue_title = (
            f"[{safe_roller}] {target_label}: "
            f"{safe_builder} ({sig_token}){rev_suffix}"
        )
        issue_key = (
            f"{safe_roller}:{safe_cl or safe_bid}:{safe_rev or sig_token}"
        )

    return {
        "actionable": actionable,
        "flakes": flakes,
        "flake_signatures": flake_signatures,
        "issue_key": issue_key,
        "issue_title": issue_title,
    }


def fetch_tree_status(
    fuchsia_root: Path, tree_name: str = "fuchsia-stem"
) -> dict:
    """Query LUCI TreeStatus for current state and recent closure/reopen history."""
    info = {
        "tree": tree_name,
        "general_state": "OPEN",
        "message": "",
        "create_time": "",
        "create_user": "",
        "last_reopened_at": None,
        "last_reopened_message": None,
        "last_closed_at": None,
        "last_closed_message": None,
    }
    try:
        token = get_luci_token(fuchsia_root)
        req = urllib.request.Request(
            "https://treestatus.api.luci.app/prpc/luci.tree_status.v1.TreeStatus/ListStatus",
            data=json.dumps(
                {"parent": f"trees/{tree_name}/status", "pageSize": 25}
            ).encode("utf-8"),
            headers={
                "Authorization": f"Bearer {token}",
                "Content-Type": "application/json",
                "Accept": "application/json",
            },
            method="POST",
        )
        raw = urllib.request.urlopen(req, timeout=15).read().decode("utf-8")
        if raw.startswith(")]}"):
            raw = raw.split("\n", 1)[1]
        statuses = json.loads(raw).get("status", [])
        if statuses:
            latest = statuses[0]
            info["general_state"] = latest.get("generalState", "OPEN")
            info["message"] = latest.get("message", "")
            info["create_time"] = latest.get("createTime", "")
            info["create_user"] = latest.get("createUser", "")
            for idx in range(len(statuses) - 1):
                curr = statuses[idx]
                older = statuses[idx + 1]
                if (
                    curr.get("generalState") == "OPEN"
                    and older.get("generalState") != "OPEN"
                    and not info["last_reopened_at"]
                ):
                    info["last_reopened_at"] = curr.get("createTime")
                    info["last_reopened_message"] = curr.get("message", "")
                    info["last_closed_at"] = older.get("createTime")
                    info["last_closed_message"] = older.get("message", "")
                    break
    except Exception:
        pass
    return info


def fetch_gardener_and_main_fixes(
    since_dt: datetime.datetime | None, keywords: list[str]
) -> dict:
    """Inspect recent commits on fuchsia.git main for gardener reverts or fixes matching failure keywords."""
    result: dict = {
        "reverts_since_roll": [],
        "matching_fixes_since_roll": [],
    }
    try:
        url = "https://fuchsia.googlesource.com/fuchsia/+log/refs/heads/main?n=40&format=JSON"
        raw = _urlopen_bytes(url, timeout=15).decode("utf-8")
        if raw.startswith(")]}"):
            raw = raw.split("\n", 1)[1]
        commits = json.loads(raw).get("log", [])
        for c in commits:
            t_str = c.get("committer", {}).get("time", "")
            try:
                c_dt = datetime.datetime.strptime(
                    t_str, "%a %b %d %H:%M:%S %Y %z"
                ).astimezone(datetime.timezone.utc)
            except ValueError:
                continue
            if since_dt and c_dt <= since_dt:
                continue
            msg = c.get("message", "")
            subj = msg.splitlines()[0] if msg else ""
            if re.search(r"^(?:Reland\b|\[reland\])", subj, re.IGNORECASE):
                continue
            msg_lower = msg.lower()
            entry = {
                "short_sha": c.get("commit", "")[:12],
                "subject": subj,
                "time": c_dt.isoformat(),
                "message_lower": msg_lower,
            }
            is_revert = bool(
                re.search(r"^(?:Revert\b|\[revert\])", subj, re.IGNORECASE)
            )
            if is_revert:
                result["reverts_since_roll"].append(entry)
            if keywords and any(kw in msg_lower for kw in keywords):
                if is_revert or re.search(
                    r"\b(?:fix|disable|flake|flaky|skip|workaround|revert)\b",
                    msg_lower,
                ):
                    result["matching_fixes_since_roll"].append(
                        {
                            "short_sha": entry["short_sha"],
                            "subject": entry["subject"],
                            "time": entry["time"],
                        }
                    )
    except (OSError, ValueError, urllib.error.URLError, RuntimeError):
        pass
    return result


def check_ci_builders_for_flakes(
    fuchsia_root: Path,
    luci_project: str,
    flakes: list[dict],
    flake_signatures: list[str],
    since_dt: datetime.datetime | None,
) -> dict:
    """Check corresponding global.ci builders to see if the failure is also happening on CI or has recovered."""
    unique_builders = sorted(
        {f["builder"] for f in flakes if f.get("builder")}
    )[:4]
    sig_set = set(flake_signatures)
    now = datetime.datetime.now(datetime.timezone.utc)

    ci_streams: dict[str, dict] = {}
    matched_signatures: set[str] = set()
    ci_also_failed = False
    ci_still_failing = False
    ci_persistently_failing = False
    all_streams_green_since_roll = True
    all_streams_two_green_since_roll = True
    checked_any = False

    projects = [luci_project]
    if "fuchsia" not in projects:
        projects.append("fuchsia")

    for b_name in unique_builders:
        for proj in projects:
            ci_builder = f"{proj}/global.ci/{b_name}"
            try:
                builds = fetch_recent_builds(fuchsia_root, ci_builder, count=5)
            except (OSError, subprocess.SubprocessError):
                continue
            if not builds:
                continue
            latest_dt = _parse_iso_utc(builds[0].get("createTime"))
            if latest_dt and (now - latest_dt).total_seconds() > 7 * 86400:
                continue

            completed = [
                b
                for b in builds
                if b.get("status") in ("SUCCESS", "FAILURE", "INFRA_FAILURE")
            ]
            if not completed:
                continue

            checked_any = True
            stream_failed_matching = False
            consec_matching_failures = 0
            counting_consec = True
            for b in completed:
                if b.get("status") in ("FAILURE", "INFRA_FAILURE"):
                    b_sigs = set(
                        _extract_failure_signatures(
                            b_name, b.get("summaryMarkdown", "")
                        )
                    )
                    overlap = b_sigs & sig_set
                    if overlap:
                        matched_signatures.update(overlap)
                        stream_failed_matching = True
                        ci_also_failed = True
                        if counting_consec:
                            consec_matching_failures += 1
                    else:
                        counting_consec = False
                else:
                    counting_consec = False

            latest_comp = completed[0]
            latest_comp_status = latest_comp.get("status")
            latest_comp_dt = _parse_iso_utc(latest_comp.get("createTime"))
            latest_comp_sigs = set(
                _extract_failure_signatures(
                    b_name, latest_comp.get("summaryMarkdown", "")
                )
            )
            stream_still_failing = latest_comp_status in (
                "FAILURE",
                "INFRA_FAILURE",
            ) and bool(latest_comp_sigs & sig_set)
            if stream_still_failing:
                ci_still_failing = True
            if consec_matching_failures >= 2:
                ci_persistently_failing = True

            green_since_roll = latest_comp_status == "SUCCESS" and (
                since_dt is None
                or (latest_comp_dt and latest_comp_dt > since_dt)
            )
            two_green_since_roll = (
                len(completed) >= 2
                and completed[0].get("status") == "SUCCESS"
                and completed[1].get("status") == "SUCCESS"
                and green_since_roll
            )
            if not green_since_roll:
                all_streams_green_since_roll = False
            if not two_green_since_roll:
                all_streams_two_green_since_roll = False

            ci_streams[ci_builder] = {
                "latest_completed_id": latest_comp.get("id"),
                "latest_completed_status": latest_comp_status,
                "latest_completed_create_time": latest_comp.get("createTime"),
                "latest_completed_summary": _first_meaningful_summary_line(
                    latest_comp.get("summaryMarkdown", "")
                ),
                "failed_with_same_signature": stream_failed_matching,
                "still_failing_with_same_signature": stream_still_failing,
                "consecutive_matching_failures": consec_matching_failures,
                "green_since_roll": green_since_roll,
                "two_green_since_roll": two_green_since_roll,
            }

    return {
        "streams": ci_streams,
        "matched_signatures": sorted(matched_signatures),
        "ci_also_failed": ci_also_failed,
        "ci_still_failing": ci_still_failing,
        "ci_persistently_failing": ci_persistently_failing,
        "ci_green_after_roll": checked_any and all_streams_green_since_roll,
        "ci_two_green_after_roll": checked_any
        and all_streams_two_green_since_roll,
    }


# Backoff schedule (in seconds) by streak count for persistent unrelated failures:
# streak 1 (non-persistent): 0s; streak 2: 2h; streak 3: 4h; streak 4+: 8h.
PERSISTENT_BACKOFF_SECONDS = {
    1: 0,
    2: 2 * 3600,
    3: 4 * 3600,
}
MAX_PERSISTENT_BACKOFF_SECONDS = 8 * 3600


def evaluate_flake_retrigger_policy(
    fuchsia_root: Path,
    roller_name: str,
    roller_data: dict,
    all_reports: dict[str, dict],
    tree_info: dict,
    state: dict,
) -> dict:
    """Evaluate whether to retrigger immediately or back off due to a persistent unrelated failure."""
    builds = roller_data.get("recent_builds", [])
    latest = builds[0] if builds else {}
    latest_id = latest.get("id", "unknown")
    latest_status = latest.get("status", "UNKNOWN")
    classification = roller_data.get("failure_classification") or {}
    flakes = classification.get("flakes", [])
    current_sigs = set(classification.get("flake_signatures", []))

    # 1. Count consecutive runs of this roller with overlapping unrelated failure signatures
    same_roller_streak = 1 if current_sigs else 0
    for older in builds[1:]:
        older_sigs = set(older.get("flake_signatures", []))
        if older_sigs and (older_sigs & current_sigs):
            same_roller_streak += 1
        elif older.get("status") in ("SUCCESS", "FAILURE", "INFRA_FAILURE"):
            break

    # 2. Check if any other libc roller is currently hitting the same unrelated failure signature
    cross_roller_matches: list[str] = []
    for other_name, other_data in all_reports.items():
        if other_name == roller_name:
            continue
        other_builds = other_data.get("recent_builds", [])
        other_latest = other_builds[0] if other_builds else {}
        if other_latest.get("status") not in (
            "FAILURE",
            "INFRA_FAILURE",
            "STARTED",
        ):
            continue
        other_cls = other_data.get("failure_classification") or {}
        other_sigs = set(other_cls.get("flake_signatures", []))
        if current_sigs & other_sigs:
            cross_roller_matches.append(other_name)

    # 3. Check persisted streak state from monitor_state.json (only extending
    # beyond `same_roller_streak` when the consecutive streak fills the recent
    # builds window).
    roller_streak_state = state.get("flake_streaks", {}).get(roller_name, {})
    prev_sigs = set(roller_streak_state.get("signatures", []))
    prev_last_build = roller_streak_state.get("last_build_id")
    prev_roller_streak = roller_streak_state.get(
        "same_roller_streak", max(1, same_roller_streak)
    )
    if (
        current_sigs
        and (current_sigs & prev_sigs)
        and same_roller_streak >= max(2, len(builds))
    ):
        if prev_last_build and prev_last_build != latest_id:
            state_streak = max(prev_roller_streak + 1, same_roller_streak)
        else:
            state_streak = max(prev_roller_streak, same_roller_streak)
    else:
        state_streak = same_roller_streak

    since_dt = _parse_iso_utc(latest.get("createTime"))
    keywords = _extract_failure_keywords(sorted(current_sigs))
    gardener_info = fetch_gardener_and_main_fixes(since_dt, keywords)
    ci_info = check_ci_builders_for_flakes(
        fuchsia_root,
        roller_data.get("luci_project", "fuchsia"),
        flakes,
        sorted(current_sigs),
        since_dt,
    )

    is_persistent = (
        state_streak >= 2
        or bool(cross_roller_matches)
        or ci_info["ci_persistently_failing"]
    )
    streak_count = max(
        state_streak + (len(cross_roller_matches) if state_streak >= 2 else 0),
        2 if is_persistent else 1,
    )

    # 4. Evaluate recovery / gardener fix signals since the failing roll started
    fix_signals: list[str] = []
    for fix in gardener_info.get("matching_fixes_since_roll", []):
        fix_signals.append(
            f"matching fix/revert on main ({fix['short_sha']} {fix['subject']})"
        )

    reopened_dt = _parse_iso_utc(tree_info.get("last_reopened_at"))
    if (
        reopened_dt
        and since_dt
        and reopened_dt > since_dt
        and tree_info.get("general_state") == "OPEN"
        and not ci_info["ci_still_failing"]
    ):
        fix_signals.append(
            f"tree reopened after roll start ({tree_info['last_reopened_at']}: "
            f"{tree_info.get('last_reopened_message', '')})"
        )

    if not ci_info["ci_still_failing"]:
        if (streak_count <= 2 or not ci_info["ci_also_failed"]) and ci_info[
            "ci_green_after_roll"
        ]:
            fix_signals.append(
                "affected global.ci builder(s) passed on a newer build after roll start"
            )
        elif streak_count >= 3 and ci_info["ci_two_green_after_roll"]:
            fix_signals.append(
                "affected global.ci builder(s) passed 2 consecutive builds after roll start"
            )

    likely_fixed = bool(fix_signals)

    cooldown_sec = (
        0
        if not is_persistent
        else PERSISTENT_BACKOFF_SECONDS.get(
            streak_count, MAX_PERSISTENT_BACKOFF_SECONDS
        )
    )
    if (
        is_persistent
        and ci_info["ci_still_failing"]
        and not gardener_info.get("matching_fixes_since_roll")
    ):
        cooldown_sec = MAX_PERSISTENT_BACKOFF_SECONDS

    now = datetime.datetime.now(datetime.timezone.utc)
    ref_timestamps = [
        _parse_iso_utc(latest.get("endTime")),
        _parse_iso_utc(latest.get("createTime")),
        _parse_iso_utc(roller_streak_state.get("last_retrigger_at")),
    ]
    valid_refs = [dt for dt in ref_timestamps if dt is not None]
    last_attempt_dt = max(valid_refs) if valid_refs else now
    elapsed_sec = max(0, int((now - last_attempt_dt).total_seconds()))

    already_retriggered = (
        state.get("retriggered_builds", {}).get(roller_name) == latest_id
    )
    backoff_reasons: list[str] = []
    should_retrigger = True

    if already_retriggered:
        should_retrigger = False
        backoff_reasons.append(f"build {latest_id} already retriggered")
    if tree_info.get("general_state", "OPEN") != "OPEN":
        should_retrigger = False
        backoff_reasons.append(
            f"tree {tree_info.get('tree', 'fuchsia-stem')} is "
            f"{tree_info.get('general_state')} ({tree_info.get('message', '')})"
        )
    if is_persistent and latest_status == "STARTED":
        should_retrigger = False
        backoff_reasons.append(
            f"persistent failure (streak={streak_count}); waiting for STARTED build {latest_id} to finish"
        )
    if is_persistent and not likely_fixed and elapsed_sec < cooldown_sec:
        should_retrigger = False
        rem_min = max(1, (cooldown_sec - elapsed_sec) // 60)
        backoff_reasons.append(
            f"persistent failure backoff (streak={streak_count}, "
            f"elapsed={elapsed_sec // 60}m / cooldown={cooldown_sec // 60}m, "
            f"{rem_min}m remaining; no fix signal yet)"
        )
    if (
        is_persistent
        and ci_info["ci_still_failing"]
        and not gardener_info.get("matching_fixes_since_roll")
        and elapsed_sec < max(cooldown_sec, 2 * 3600)
    ):
        should_retrigger = False
        backoff_reasons.append(
            "corresponding global.ci builder latest completed build is still failing with the same signature"
        )

    return {
        "should_retrigger": should_retrigger,
        "already_retriggered": already_retriggered,
        "is_persistent": is_persistent,
        "same_roller_streak": state_streak,
        "streak_count": streak_count,
        "signatures": sorted(current_sigs),
        "cross_roller_matches": cross_roller_matches,
        "cooldown_seconds": cooldown_sec,
        "elapsed_seconds": elapsed_sec,
        "likely_fixed": likely_fixed,
        "fix_signals": fix_signals,
        "backoff_reasons": backoff_reasons,
        "tree": tree_info,
        "ci_health": ci_info,
        "gardener_activity": gardener_info,
    }


def load_monitor_state(state_file: Path) -> dict:
    """Load persistent flake-retrigger state from disk, preserving any caller-managed keys."""
    state: dict = {
        "retriggered_builds": {},
        "flake_streaks": {},
    }
    if state_file.exists():
        try:
            loaded = json.loads(state_file.read_text(encoding="utf-8"))
            if isinstance(loaded, dict):
                state.update(loaded)
        except (OSError, json.JSONDecodeError):
            pass
    return state


def save_monitor_state(state_file: Path, state: dict) -> None:
    """Write persistent flake-retrigger state to disk."""
    state_file.parent.mkdir(parents=True, exist_ok=True)
    state_file.write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")


def run_monitor_actions(
    fuchsia_root: Path,
    rollers: dict[str, dict],
    report: dict[str, dict],
    state: dict,
    state_file: Path,
    disable_retrigger: bool = False,
) -> dict[str, list[dict]]:
    """Evaluate flake auto-retrigger policy with persistent-failure backoff and return structured actionable issues."""
    now_iso = datetime.datetime.now(datetime.timezone.utc).isoformat()
    state_dirty = False
    summary: dict[str, list[dict]] = {
        "retriggered": [],
        "retrigger_errors": [],
        "held_flakes": [],
        "actionable_issues": [],
    }

    for name, data in report.items():
        builds = data.get("recent_builds", [])
        if not builds:
            print(f"[MONITOR] {name}: no builds found")
            continue
        latest = builds[0]
        latest_id = latest.get("id", "unknown")
        latest_status = latest.get("status", "UNKNOWN")
        if latest_status == "SUCCESS":
            if name in state.get("flake_streaks", {}):
                state["flake_streaks"].pop(name, None)
                state_dirty = True
            print(f"[MONITOR] {name}: latest build {latest_id} succeeded")
            continue

        classification = data.get("failure_classification") or {}
        actionable = classification.get("actionable", [])
        flakes = classification.get("flakes", [])

        if not actionable and not flakes:
            print(
                f"[MONITOR] {name}: build {latest_id} is {latest_status} with 0 failures so far"
            )
            continue

        if not actionable and flakes:
            policy = data.get("retrigger_policy") or {}
            flake_desc = "; ".join(
                f"{f['builder']} ({f['first_line']})" for f in flakes[:3]
            )
            streak_entry = state.setdefault("flake_streaks", {}).setdefault(
                name, {}
            )
            streak_entry["signatures"] = policy.get(
                "signatures", classification.get("flake_signatures", [])
            )
            streak_entry["same_roller_streak"] = policy.get(
                "same_roller_streak", 1
            )
            streak_entry["streak_count"] = policy.get("streak_count", 1)
            streak_entry["last_build_id"] = latest_id
            streak_entry["is_persistent"] = policy.get("is_persistent", False)
            state_dirty = True

            if policy.get("should_retrigger") and not disable_retrigger:
                fix_note = (
                    f" (fix signals: {'; '.join(policy['fix_signals'])})"
                    if policy.get("fix_signals")
                    else ""
                )
                try:
                    resp = retrigger_roller(
                        fuchsia_root,
                        rollers,
                        name,
                        f"Auto-retrigger after unrelated Fuchsia flake on {latest_id}{fix_note}",
                    )
                    state.setdefault("retriggered_builds", {})[name] = latest_id
                    streak_entry["last_retrigger_at"] = now_iso
                    save_monitor_state(state_file, state)
                    state_dirty = False
                    summary["retriggered"].append(
                        {
                            "roller": name,
                            "build_id": str(latest_id),
                            "flakes": flake_desc,
                        }
                    )
                    print(
                        f"[MONITOR] {name}: auto-retriggered after unrelated flake(s) [{flake_desc}] "
                        f"on build {latest_id}{fix_note}: {json.dumps(resp)}"
                    )
                except Exception as exc:
                    summary["retrigger_errors"].append(
                        {
                            "roller": name,
                            "build_id": str(latest_id),
                            "error": str(exc),
                        }
                    )
                    print(
                        f"[MONITOR] {name}: failed to auto-retrigger build {latest_id}: {exc}"
                    )
            else:
                reasons = (
                    ["retrigger disabled (--disable-retrigger)"]
                    if policy.get("should_retrigger") and disable_retrigger
                    else (
                        policy.get("backoff_reasons")
                        or ["holding off retrigger"]
                    )
                )
                reason_text = "; ".join(reasons)
                summary["held_flakes"].append(
                    {
                        "roller": name,
                        "build_id": str(latest_id),
                        "reasons": reasons,
                    }
                )
                print(
                    f"[MONITOR] {name}: holding off retrigger on build {latest_id} "
                    f"for unrelated flake(s) [{flake_desc}] -- {reason_text}"
                )
            continue

        if latest_status in ("STARTED", "SCHEDULED"):
            print(
                f"[MONITOR] {name}: build {latest_id} is still {latest_status} "
                f"with {len(actionable)} candidate actionable failure(s); "
                "waiting for build completion"
            )
            continue

        safe_name = (
            name if re.fullmatch(r"[A-Za-z0-9_.-]+", str(name)) else "roller"
        )
        safe_latest_id = (
            str(latest_id)
            if re.fullmatch(r"[0-9]+", str(latest_id))
            else "unknown"
        )
        safe_status = (
            str(latest_status)
            if re.fullmatch(r"[A-Z_]+", str(latest_status))
            else "UNKNOWN"
        )
        raw_issue_key = (
            classification.get("issue_key") or f"{safe_name}:{safe_latest_id}"
        )
        safe_issue_key = (
            str(raw_issue_key)
            if re.fullmatch(r"[A-Za-z0-9_./:-]{1,160}", str(raw_issue_key))
            else f"{safe_name}:{safe_latest_id}"
        )
        raw_issue_title = (
            classification.get("issue_title")
            or f"[{safe_name}] Issue on build {safe_latest_id}"
        )
        safe_issue_title = (
            str(raw_issue_title)
            if re.fullmatch(
                r"[A-Za-z0-9_./:() \[\]-]{1,200}", str(raw_issue_title)
            )
            else f"[{safe_name}] Issue on build {safe_latest_id}"
        )

        raw_cl_url = str(data.get("active_or_failed_cl") or "")
        safe_cl_url = (
            raw_cl_url
            if re.fullmatch(
                r"https://fuchsia-review\.googlesource\.com/c/fuchsia/\+/[0-9]+(?:/[0-9]+)?",
                raw_cl_url,
            )
            else ""
        )
        m_cl_num = re.search(r"/\+/([0-9]+)", safe_cl_url)
        safe_cl_num = m_cl_num.group(1) if m_cl_num else ""
        lf = data.get("last_failed_run") or {}
        lf_bid = str(lf.get("build_id") or "")
        safe_lf_url = (
            f"https://cr-buildbucket.appspot.com/build/{lf_bid}"
            if re.fullmatch(r"[0-9]+", lf_bid)
            else ""
        )
        p_info = data.get("pending") or {}
        pending_commits = p_info.get("pending_commits", [])
        safe_shas = [
            str(c.get("short_sha", ""))
            for c in pending_commits[:15]
            if re.fullmatch(r"[0-9a-f]{7,40}", str(c.get("short_sha", "")))
        ]
        raw_pinned = str(p_info.get("pinned_revision", ""))
        safe_pinned = (
            raw_pinned if re.fullmatch(r"[0-9a-f]{7,40}", raw_pinned) else ""
        )
        raw_head = str(p_info.get("upstream_head", ""))
        safe_head = (
            raw_head if re.fullmatch(r"[0-9a-f]{7,40}", raw_head) else ""
        )
        failing_builders = []
        for f in actionable[:10]:
            f_builder = str(f.get("builder", ""))
            f_bid = str(f.get("build_id", ""))
            if re.fullmatch(r"[A-Za-z0-9_.-]+", f_builder) and re.fullmatch(
                r"[0-9]+", f_bid
            ):
                failing_builders.append(
                    {
                        "builder": f_builder,
                        "build_id": f_bid,
                        "build_url": f"https://cr-buildbucket.appspot.com/build/{f_bid}",
                    }
                )
        roller_build_url = (
            f"https://cr-buildbucket.appspot.com/build/{safe_latest_id}"
        )
        raw_remote = str(data.get("remote", ""))
        safe_remote = (
            raw_remote
            if re.fullmatch(r"https://[A-Za-z0-9_./-]+", raw_remote)
            else ""
        )
        raw_path = str(data.get("path", ""))
        safe_path = (
            raw_path if re.fullmatch(r"[A-Za-z0-9_./-]+", raw_path) else ""
        )
        safe_proj = (
            str(data.get("luci_project", ""))
            if re.fullmatch(r"[a-z0-9_-]+", str(data.get("luci_project", "")))
            else "fuchsia"
        )
        safe_bucket = (
            str(data.get("bucket", ""))
            if re.fullmatch(r"[A-Za-z0-9_.-]+", str(data.get("bucket", "")))
            else "global.roller"
        )
        safe_job = (
            str(data.get("scheduler_job", ""))
            if re.fullmatch(
                r"[A-Za-z0-9_.-]+", str(data.get("scheduler_job", ""))
            )
            else ""
        )

        summary["actionable_issues"].append(
            {
                "roller": safe_name,
                "luci_project": safe_proj,
                "bucket": safe_bucket,
                "builder": f"{safe_proj}/{safe_bucket}/{safe_name}",
                "scheduler_job": safe_job,
                "issue_key": safe_issue_key,
                "issue_title": safe_issue_title,
                "roller_build_id": safe_latest_id,
                "roller_build_url": roller_build_url,
                "roller_status": safe_status,
                "roll_cl_num": safe_cl_num,
                "roll_cl_url": safe_cl_url,
                "last_failed_url": safe_lf_url,
                "failing_builders": failing_builders,
                "pending_shas": safe_shas,
                "pending_count": int(
                    p_info.get("pending_count", len(pending_commits))
                ),
                "pinned_revision": safe_pinned,
                "upstream_head": safe_head,
                "upstream_remote": safe_remote,
                "target_path": safe_path,
            }
        )
        print(
            f"[MONITOR] {safe_name}: actionable failure '{safe_issue_title}' "
            f"on build {safe_latest_id}"
        )

    if state_dirty:
        save_monitor_state(state_file, state)
    return summary


def retrigger_roller(
    fuchsia_root: Path,
    rollers: dict[str, dict],
    roller_name: str,
    reason: str,
) -> dict:
    """Emit a Buildbucket trigger to LUCI Scheduler for the specified roller."""
    if roller_name not in rollers:
        raise ValueError(
            f"Unknown roller '{roller_name}'. Discovered rollers: {list(rollers)}"
        )
    info = rollers[roller_name]
    if not re.search(r"-[0-9a-f]{6,}$", info["scheduler_job"]):
        update_scheduler_job_from_builds(
            info, fetch_recent_builds(fuchsia_root, info["builder"], count=3)
        )
    token = get_luci_token(fuchsia_root)
    trigger_id = f"manual-{uuid.uuid4()}"
    payload = {
        "batches": [
            {
                "jobs": [
                    {
                        "project": info["luci_project"],
                        "job": info["scheduler_job"],
                    }
                ],
                "trigger": {
                    "id": trigger_id,
                    "title": reason,
                    "buildbucket": {},
                },
            }
        ]
    }
    return scheduler_rpc(token, "EmitTriggers", payload)


def _validate_roller_config_value(key: str, val: str) -> str:
    """Validate discovered roller metadata before writing to SKILL.md or DEFAULT_ROLLERS."""
    patterns = {
        "name": r"[A-Za-z0-9_.-]{1,64}",
        "bucket": r"[A-Za-z0-9_.-]{1,64}",
        "manifest_project": r"[A-Za-z0-9_./-]{1,128}",
        "remote": r"https://[A-Za-z0-9_./-]+",
        "path": r"[A-Za-z0-9_./-]{1,128}",
        "schedule": r"[A-Za-z0-9_.* /:-]{1,64}",
    }
    pat = patterns.get(key, r"[A-Za-z0-9_./:-]{1,128}")
    if not re.fullmatch(pat, val):
        raise ValueError(f"Refusing to write invalid {key} value: {val!r}")
    return val


def render_skill_table(rollers: dict[str, dict]) -> str:
    """Render the Markdown table of target rollers for SKILL.md (without volatile hex job hashes)."""
    lines = [
        "<!-- BEGIN AUTO-GENERATED ROLLERS TABLE -->",
        "| Roller Builder | LUCI Bucket | Upstream Mirror | Target Path in `fuchsia.git` | Schedule |",
        "| :--- | :--- | :--- | :--- | :--- |",
    ]
    for name, info in rollers.items():
        s_name = _validate_roller_config_value("name", str(name))
        s_bucket = _validate_roller_config_value("bucket", str(info["bucket"]))
        s_remote = _validate_roller_config_value("remote", str(info["remote"]))
        s_path = _validate_roller_config_value("path", str(info["path"]))
        s_sched = _validate_roller_config_value(
            "schedule", str(info["schedule"])
        )
        lines.append(
            f"| `{s_name}` | `{s_bucket}` | "
            f"`{s_remote}` | `{s_path}` | `{s_sched}` |"
        )
    lines.append("<!-- END AUTO-GENERATED ROLLERS TABLE -->")
    return "\n".join(lines)


def render_default_rollers_block(rollers: dict[str, dict]) -> str:
    """Render the DEFAULT_ROLLERS Python dict block for check_libc_rollers.py (without hex job hashes)."""
    lines = [
        "# BEGIN AUTO-GENERATED DEFAULT_ROLLERS",
        "DEFAULT_ROLLERS = {",
    ]
    for name, info in rollers.items():
        s_name = _validate_roller_config_value("name", str(name))
        lines.append(f"    {json.dumps(s_name)}: {{")
        for k in (
            "bucket",
            "manifest_project",
            "remote",
            "path",
            "schedule",
        ):
            s_val = _validate_roller_config_value(k, str(info[k]))
            lines.append(f"        {json.dumps(k)}: {json.dumps(s_val)},")
        lines.append("    },")
    lines.append("}")
    lines.append("# END AUTO-GENERATED DEFAULT_ROLLERS")
    return "\n".join(lines)


def _replace_delimited_section(
    text: str, begin_marker: str, end_marker: str, replacement: str
) -> str:
    """Replace a marker-delimited section using string slicing (never re.sub)."""
    start_idx = text.find(begin_marker)
    if start_idx == -1:
        return text
    end_idx = text.find(end_marker, start_idx)
    if end_idx == -1:
        return text
    end_idx += len(end_marker)
    return text[:start_idx] + replacement + text[end_idx:]


def sync_skill_files(
    rollers: dict[str, dict],
    force_write: bool = False,
    worktree_dir: Path | None = None,
) -> list[str]:
    """Check if SKILL.md or DEFAULT_ROLLERS drifted from discovered LUCI config and self-update."""
    updates = []
    if (
        worktree_dir is not None
        and (
            worktree_dir / "sdk" / "lib" / "c" / "skills" / "libc-rollers"
        ).is_dir()
    ):
        skill_dir = (
            worktree_dir / "sdk" / "lib" / "c" / "skills" / "libc-rollers"
        )
        script_path = skill_dir / "scripts" / "check_libc_rollers.py"
        skill_md_path = skill_dir / "SKILL.md"
    else:
        script_path = Path(__file__).resolve()
        skill_md_path = script_path.parent.parent / "SKILL.md"
    if skill_md_path.exists():
        old_text = skill_md_path.read_text()
        new_table = render_skill_table(rollers)
        new_text = _replace_delimited_section(
            old_text,
            "<!-- BEGIN AUTO-GENERATED ROLLERS TABLE -->",
            "<!-- END AUTO-GENERATED ROLLERS TABLE -->",
            new_table,
        )
        if new_text != old_text:
            if force_write and os.access(skill_md_path, os.W_OK):
                skill_md_path.write_text(new_text)
                updates.append(f"Self-updated LUCI table in {skill_md_path}")
            else:
                updates.append(
                    f"Detected LUCI config drift in {skill_md_path} (run with --update-skill to write)"
                )

    if script_path.exists():
        old_py = script_path.read_text()
        new_block = render_default_rollers_block(rollers)
        new_py = _replace_delimited_section(
            old_py,
            "# BEGIN AUTO-GENERATED DEFAULT_ROLLERS",
            "# END AUTO-GENERATED DEFAULT_ROLLERS",
            new_block,
        )
        if new_py != old_py:
            if force_write and os.access(script_path, os.W_OK):
                script_path.write_text(new_py)
                updates.append(f"Self-updated DEFAULT_ROLLERS in {script_path}")
            else:
                updates.append(
                    f"Detected LUCI config drift in {script_path} (run with --update-skill to write)"
                )
    return updates


def _iso_to_epoch(ts: str | None) -> float | None:
    """Convert an ISO-8601 timestamp string to UTC epoch seconds."""
    dt = _parse_iso_utc(ts or "")
    return dt.timestamp() if dt else None


def _gerrit_date_to_epoch(ts: str | None) -> float | None:
    """Convert a Gerrit timestamp 'YYYY-MM-DD HH:MM:SS.000000000' (UTC) to epoch."""
    if not ts:
        return None
    s = ts.strip()
    if "." in s:
        s = s.split(".", 1)[0]
    try:
        dt = datetime.datetime.strptime(s, "%Y-%m-%d %H:%M:%S").replace(
            tzinfo=datetime.timezone.utc
        )
        return dt.timestamp()
    except ValueError:
        return _iso_to_epoch(ts)


def format_approx_local_time(
    epoch_sec: float | None, now_sec: float | None = None
) -> str:
    """Format an epoch timestamp as an approximate local time (e.g., '~1:40pm', 'Jul 14')."""
    if not epoch_sec:
        return ""
    now = now_sec if now_sec is not None else time.time()
    diff_sec = max(0.0, now - epoch_sec)
    local_dt = datetime.datetime.fromtimestamp(epoch_sec).astimezone()
    if diff_sec > 3 * 86400:
        return f"{local_dt.strftime('%b')} {local_dt.day}"
    rounded_ts = round(epoch_sec / 300.0) * 300.0
    r_dt = datetime.datetime.fromtimestamp(rounded_ts).astimezone()
    hour = r_dt.hour % 12 or 12
    ampm = "pm" if r_dt.hour >= 12 else "am"
    if r_dt.minute == 0:
        return f"~{hour}{ampm}"
    return f"~{hour}:{r_dt.minute:02d}{ampm}"


def format_relative_ago(
    epoch_sec: float | None, now_sec: float | None = None
) -> str:
    """Format an epoch timestamp in relative terms ('just now', '~35m ago', '~1.5h ago')."""
    if not epoch_sec:
        return ""
    now = now_sec if now_sec is not None else time.time()
    diff_sec = max(0.0, now - epoch_sec)
    if diff_sec < 90:
        return "just now"
    mins = round(diff_sec / 60.0)
    if mins < 60:
        r_mins = round(mins / 5) * 5 if mins >= 10 else mins
        return f"~{r_mins}m ago"
    hours = diff_sec / 3600.0
    if hours < 36:
        if hours < 4:
            r_hours = round(hours * 2) / 2
            h_str = (
                f"{int(r_hours)}"
                if r_hours == int(r_hours)
                else f"{r_hours:.1f}"
            )
            return f"~{h_str}h ago"
        return f"~{round(hours)}h ago"
    days = diff_sec / 86400.0
    if days < 30:
        return f"~{round(days)}d ago"
    months = round((days / 30.44) * 2) / 2
    m_str = f"{int(months)}" if months == int(months) else f"{months:.1f}"
    return f"~{m_str}mo ago"


def format_time_pair(
    epoch_sec: float | None, now_sec: float | None = None
) -> str:
    """Format an epoch timestamp as '<relative> (<approx local>)'."""
    if not epoch_sec:
        return ""
    rel = format_relative_ago(epoch_sec, now_sec)
    loc = format_approx_local_time(epoch_sec, now_sec)
    return f"{rel} ({loc})" if loc else rel


def fetch_last_landed_roll(
    fuchsia_root: Path,
    roller_name: str,
    manifest_project: str,
    pinned_rev: str,
    cache: dict[tuple[str, str], dict] | None = None,
) -> dict:
    """Resolve when the current pinned revision landed in fuchsia.git."""
    cache_key = (roller_name, pinned_rev)
    if cache is not None and cache_key in cache:
        return cache[cache_key]

    try:
        query = quote(
            f'project:fuchsia status:merged message:"[roll] Roll {manifest_project}"'
        )
        url = (
            "https://fuchsia-review.googlesource.com/changes/"
            f"?q={query}&n=1&o=CURRENT_REVISION"
        )
        req = urllib.request.Request(
            url, headers={"Accept": "application/json"}
        )
        with urllib.request.urlopen(req, timeout=10) as resp:
            raw = resp.read().decode("utf-8")
        if raw.startswith(")]}'"):
            raw = raw.split("\n", 1)[1]
        data = json.loads(raw)
        if data:
            entry = data[0]
            cl_num = str(entry.get("_number", "")) or None
            epoch = _gerrit_date_to_epoch(
                entry.get("submitted") or entry.get("updated")
            )
            info = {
                "commit": (entry.get("current_revision") or "")[:12] or None,
                "epoch": epoch,
                "subject": entry.get("subject", ""),
                "cl_num": cl_num,
                "cl_url": (
                    f"https://fuchsia-review.googlesource.com/c/fuchsia/+/{cl_num}"
                    if cl_num
                    else None
                ),
            }
            if cache is not None:
                cache[cache_key] = info
            return info
    except Exception:
        pass

    if (fuchsia_root / ".git").exists():
        try:
            res = subprocess.run(
                [
                    "git",
                    "-C",
                    str(fuchsia_root),
                    "log",
                    "-n",
                    "1",
                    "--format=%H|%ct|%B",
                    "-S",
                    pinned_rev[:12],
                    "--",
                    "manifests/third_party/all",
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=15,
            )
            out = res.stdout.strip()
            if out and "|" in out:
                parts = out.split("|", 2)
                commit_sha = parts[0][:12]
                epoch = float(parts[1]) if parts[1].isdigit() else None
                body = parts[2] if len(parts) > 2 else ""
                first_line = body.splitlines()[0] if body else ""
                cl_match = re.search(
                    r"Reviewed-on:\s*https://fuchsia-review\.googlesource\.com/c/fuchsia/\+/(\d+)",
                    body,
                )
                cl_num = cl_match.group(1) if cl_match else None
                info = {
                    "commit": commit_sha,
                    "epoch": epoch,
                    "subject": first_line,
                    "cl_num": cl_num,
                    "cl_url": (
                        f"https://fuchsia-review.googlesource.com/c/fuchsia/+/{cl_num}"
                        if cl_num
                        else None
                    ),
                }
                if cache is not None:
                    cache[cache_key] = info
                return info
        except Exception:
            pass

    return {
        "commit": None,
        "epoch": None,
        "subject": None,
        "cl_num": None,
        "cl_url": None,
    }


def fetch_watched_cl_status(fuchsia_root: Path, cl_num: str) -> dict | None:
    """Fetch live Gerrit and CQ status for an optionally watched CL."""
    if not re.fullmatch(r"[0-9]+", str(cl_num)):
        return None
    url = (
        f"https://fuchsia-review.googlesource.com/changes/{cl_num}"
        "?o=CURRENT_REVISION&o=LABELS&o=DETAILED_ACCOUNTS"
    )
    req = urllib.request.Request(url, headers={"Accept": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            raw = resp.read().decode("utf-8")
        if raw.startswith(")]}'"):
            raw = raw.split("\n", 1)[1]
        data = json.loads(raw)
    except Exception:
        return None

    status = data.get("status", "UNKNOWN")
    ps_num = data.get("current_revision_number")
    curr_rev = data.get("current_revision", "")
    rev_info = data.get("revisions", {}).get(curr_rev, {})
    ps_created = _gerrit_date_to_epoch(
        rev_info.get("created") or data.get("updated")
    )
    updated_epoch = _gerrit_date_to_epoch(data.get("updated"))

    labels_raw = data.get("labels", {})
    labels_summary = {}
    for lname in (
        "Code-Review",
        "Presubmit-Verified",
        "Commit-Queue",
        "Fuchsia-Auto-Submit",
    ):
        lobj = labels_raw.get(lname, {})
        val = 0
        if "approved" in lobj:
            val = 2
        elif "recommended" in lobj:
            val = 1
        elif "rejected" in lobj:
            val = -2
        elif "disliked" in lobj:
            val = -1
        elif "value" in lobj:
            val = lobj.get("value") or 0
        labels_summary[lname] = val

    cq_counts = None
    if ps_num and status == "NEW":
        try:
            _, builds, cl_err = fetch_cl_builds(
                fuchsia_root, str(cl_num), str(ps_num)
            )
            if cl_err is None and builds:
                total = len(builds)
                passed = sum(1 for b in builds if b.get("status") == "SUCCESS")
                failed = sum(
                    1
                    for b in builds
                    if b.get("status")
                    in ("FAILURE", "INFRA_FAILURE", "CANCELED")
                )
                running = sum(
                    1
                    for b in builds
                    if b.get("status") in ("STARTED", "SCHEDULED")
                )
                cq_counts = {
                    "total": total,
                    "passed": passed,
                    "failed": failed,
                    "running": running,
                }
        except Exception:
            pass

    return {
        "cl_num": str(cl_num),
        "patchset": ps_num,
        "cl_url": (
            f"https://fuchsia-review.googlesource.com/c/fuchsia/+/{cl_num}/{ps_num}"
            if ps_num
            else f"https://fuchsia-review.googlesource.com/c/fuchsia/+/{cl_num}"
        ),
        "subject": data.get("subject", f"fxr/{cl_num}"),
        "status": status,
        "ps_created_epoch": ps_created,
        "updated_epoch": updated_epoch,
        "unresolved_comment_count": data.get("unresolved_comment_count", 0),
        "total_comment_count": data.get("total_comment_count", 0),
        "labels": labels_summary,
        "cq": cq_counts,
    }


def _summarize_cq_builds(
    fuchsia_root: Path,
    cl_num: str,
    patchset: str | None,
    builds: list[dict],
) -> dict:
    """Summarize passing, failing, and running tryjobs for a roll CL."""
    total = len(builds)
    passed = sum(1 for b in builds if b.get("status") == "SUCCESS")
    failed_builds = [
        b
        for b in builds
        if b.get("status") in ("FAILURE", "INFRA_FAILURE", "CANCELED")
    ]
    running = sum(
        1 for b in builds if b.get("status") in ("STARTED", "SCHEDULED")
    )
    failure_summary = None
    if failed_builds:
        _, failure_summary = run_triage_cl(
            fuchsia_root, cl_num, patchset, builds=builds
        )
    return {
        "total": total,
        "passed": passed,
        "failed": len(failed_builds),
        "running": running,
        "failure_summary": failure_summary,
    }


DEFAULT_SLO_CONFIG: dict[str, dict] = {
    "llvm-libc-roller": {
        "target_hours": 12.0,
        "breach_hours": 24.0,
        "target_compliance_pct": 80.0,
        "cadence_note": "4h interval + Gitiles trigger (1-2 attempts <= 12h, breach > 24h)",
    },
    "scudo-roller": {
        "target_hours": 18.0,
        "breach_hours": 36.0,
        "target_compliance_pct": 80.0,
        "cadence_note": "Gitiles trigger + daily 05:00 UTC fallback (1-2 attempts <= 18h, breach > 36h)",
    },
    "gwp_asan-roller": {
        "target_hours": 18.0,
        "breach_hours": 36.0,
        "target_compliance_pct": 80.0,
        "cadence_note": "Gitiles trigger + daily 04:00 UTC fallback (1-2 attempts <= 18h, breach > 36h)",
    },
    "linux-syscall-support-roller": {
        "target_hours": 18.0,
        "breach_hours": 36.0,
        "target_compliance_pct": 80.0,
        "cadence_note": "Gitiles trigger on refs/heads/main (1-2 attempts <= 18h, breach > 36h)",
    },
}


def _default_roller_slo_cfg(roller_name: str, schedule: str = "") -> dict:
    """Return default SLO thresholds for a roller."""
    if roller_name in DEFAULT_SLO_CONFIG:
        return dict(DEFAULT_SLO_CONFIG[roller_name])
    is_frequent = "interval" in schedule
    return {
        "target_hours": 12.0 if is_frequent else 18.0,
        "breach_hours": 24.0 if is_frequent else 36.0,
        "target_compliance_pct": 80.0,
        "cadence_note": f"schedule: {schedule or 'triggered'}",
    }


def fetch_recent_merged_rolls(
    manifest_project: str, limit: int = 15
) -> list[dict]:
    """Fetch recent merged roll CLs from Gerrit with convergence latency and attempt counts."""
    rolls: list[dict] = []
    try:
        query = quote(
            f'project:fuchsia status:merged message:"[roll] Roll {manifest_project}"'
        )
        url = (
            "https://fuchsia-review.googlesource.com/changes/"
            f"?q={query}&n={limit}&o=CURRENT_REVISION"
        )
        req = urllib.request.Request(
            url, headers={"Accept": "application/json"}
        )
        with urllib.request.urlopen(req, timeout=10) as resp:
            raw = resp.read().decode("utf-8")
        if raw.startswith(")]}'"):
            raw = raw.split("\n", 1)[1]
        entries = json.loads(raw)
        for entry in entries:
            subj = entry.get("subject", "")
            if re.search(r"^(?:Revert\b|\[revert\])", subj, re.IGNORECASE):
                continue
            cl_num = str(entry.get("_number", ""))
            created_ep = _gerrit_date_to_epoch(entry.get("created"))
            submitted_ep = _gerrit_date_to_epoch(
                entry.get("submitted") or entry.get("updated")
            )
            if not cl_num or not created_ep or not submitted_ep:
                continue
            conv_h = round(max(0.1, (submitted_ep - created_ep) / 3600.0), 2)
            # Gerrit creates a final rebase patchset on submit, so PS2 = 1 attempt, PS3 = 2 attempts
            rev_num = int(entry.get("current_revision_number") or 2)
            attempts = max(1, rev_num - 1)
            rolls.append(
                {
                    "cl_num": cl_num,
                    "commit": (entry.get("current_revision") or "")[:12],
                    "subject": subj,
                    "created_epoch": created_ep,
                    "submitted_epoch": submitted_ep,
                    "convergence_hours": conv_h,
                    "attempts": attempts,
                }
            )
    except Exception:
        pass
    return rolls


def _percentile(sorted_vals: list[float], pct: float) -> float:
    """Compute a linear-interpolated percentile (0..100) from a non-empty sorted list."""
    if not sorted_vals:
        return 0.0
    if len(sorted_vals) == 1:
        return round(sorted_vals[0], 2)
    idx = (pct / 100.0) * (len(sorted_vals) - 1)
    lo = int(idx)
    hi = min(lo + 1, len(sorted_vals) - 1)
    frac = idx - lo
    return round(sorted_vals[lo] * (1.0 - frac) + sorted_vals[hi] * frac, 2)


def load_health_history(history_file: Path) -> dict:
    """Load persistent roller health telemetry and SLO configuration from disk."""
    history: dict = {
        "schema_version": 1,
        "updated_at": None,
        "slo_config": {k: dict(v) for k, v in DEFAULT_SLO_CONFIG.items()},
        "rollers": {},
    }
    if history_file.exists():
        try:
            loaded = json.loads(history_file.read_text(encoding="utf-8"))
            if isinstance(loaded, dict):
                saved_cfg = loaded.get("slo_config")
                if isinstance(saved_cfg, dict):
                    for r_name, r_cfg in saved_cfg.items():
                        if isinstance(r_cfg, dict):
                            history["slo_config"].setdefault(
                                r_name, _default_roller_slo_cfg(r_name)
                            ).update(r_cfg)
                if isinstance(loaded.get("rollers"), dict):
                    history["rollers"] = loaded["rollers"]
        except Exception:
            pass
    return history


def save_health_history(history_file: Path, history: dict) -> None:
    """Persist roller health telemetry and SLO configuration to disk."""
    history["updated_at"] = datetime.datetime.now(
        datetime.timezone.utc
    ).isoformat()
    history_file.parent.mkdir(parents=True, exist_ok=True)
    history_file.write_text(
        json.dumps(history, indent=2) + "\n", encoding="utf-8"
    )


def apply_slo_overrides(history_file: Path, overrides: list[str]) -> dict:
    """Update per-roller SLO target/breach hours in roller_health_history.json (--set-slo)."""
    history = load_health_history(history_file)
    for spec in overrides:
        m = re.fullmatch(
            r"([A-Za-z0-9_.-]+)=([0-9]+(?:\.[0-9]+)?):([0-9]+(?:\.[0-9]+)?)",
            spec.strip(),
        )
        if not m:
            raise ValueError(
                f"Invalid --set-slo spec {spec!r}; expected <roller>=<target_hours>:<breach_hours> "
                "(e.g. llvm-libc-roller=12:24)"
            )
        r_name, target_s, breach_s = m.group(1), m.group(2), m.group(3)
        target_h = float(target_s)
        breach_h = float(breach_s)
        if target_h <= 0 or breach_h <= target_h:
            raise ValueError(
                f"Invalid SLO thresholds for {r_name}: target_hours ({target_h}) must be > 0 and < breach_hours ({breach_h})"
            )
        cfg = history["slo_config"].setdefault(
            r_name, _default_roller_slo_cfg(r_name)
        )
        cfg["target_hours"] = target_h
        cfg["breach_hours"] = breach_h
        cfg["updated_at"] = datetime.datetime.now(
            datetime.timezone.utc
        ).isoformat()
    save_health_history(history_file, history)
    return history["slo_config"]


def update_and_evaluate_roller_slo(
    history: dict,
    roller_name: str,
    manifest_project: str,
    schedule: str,
    p_info: dict,
    last_landed: dict,
    recent_builds: list[dict],
    failure_classification: dict | None,
    pending_attempt: dict | None,
    now_epoch: float,
) -> dict:
    """Update historical roll/build stats for a roller and evaluate its current SLO health tier."""
    slo_cfg = history.setdefault("slo_config", {}).setdefault(
        roller_name, _default_roller_slo_cfg(roller_name, schedule)
    )
    target_h = float(slo_cfg.get("target_hours", 12.0))
    breach_h = float(slo_cfg.get("breach_hours", 24.0))
    target_comp_pct = float(slo_cfg.get("target_compliance_pct", 80.0))

    r_hist = history.setdefault("rollers", {}).setdefault(
        roller_name,
        {
            "last_gerrit_backfill_epoch": 0.0,
            "merged_rolls": [],
            "builds": [],
            "stats": {},
        },
    )

    existing_rolls: dict[str, dict] = {
        str(r["cl_num"]): r
        for r in r_hist.get("merged_rolls", [])
        if isinstance(r, dict) and r.get("cl_num")
    }
    last_landed_cl = str(last_landed.get("cl_num") or "")
    last_backfill = float(r_hist.get("last_gerrit_backfill_epoch") or 0.0)
    if (
        not existing_rolls
        or (last_landed_cl and last_landed_cl not in existing_rolls)
        or (now_epoch - last_backfill >= 1800.0)
    ):
        fetched_rolls = fetch_recent_merged_rolls(manifest_project, limit=15)
        if fetched_rolls:
            for fr in fetched_rolls:
                existing_rolls[str(fr["cl_num"])] = fr
            r_hist["last_gerrit_backfill_epoch"] = now_epoch

    merged_list = sorted(
        existing_rolls.values(),
        key=lambda x: float(x.get("submitted_epoch") or 0.0),
        reverse=True,
    )[:50]
    r_hist["merged_rolls"] = merged_list

    existing_builds: dict[str, dict] = {
        str(b["build_id"]): b
        for b in r_hist.get("builds", [])
        if isinstance(b, dict) and b.get("build_id")
    }
    for b in recent_builds:
        bid = str(b.get("id") or "")
        st = b.get("status", "")
        if not bid or st not in ("SUCCESS", "FAILURE", "INFRA_FAILURE"):
            continue
        c_ep = _iso_to_epoch(b.get("createTime"))
        e_ep = _iso_to_epoch(b.get("endTime") or b.get("createTime"))
        f_kind = "none"
        if st in ("FAILURE", "INFRA_FAILURE"):
            f_kind = "flake" if b.get("flake_signatures") else "failure"
        existing_builds[bid] = {
            "build_id": bid,
            "status": st,
            "create_epoch": c_ep,
            "end_epoch": e_ep,
            "attempt_kind": b.get("attempt_kind", ""),
            "failure_kind": f_kind,
        }
    builds_list = sorted(
        existing_builds.values(),
        key=lambda x: float(x.get("create_epoch") or 0.0),
        reverse=True,
    )[:100]
    r_hist["builds"] = builds_list

    # Compute empirical convergence & build success statistics
    conv_vals = sorted(
        float(r["convergence_hours"])
        for r in merged_list
        if r.get("convergence_hours") is not None
    )
    sample_rolls = len(conv_vals)
    p50_h = _percentile(conv_vals, 50.0)
    p90_h = _percentile(conv_vals, 90.0)
    max_h = round(conv_vals[-1], 2) if conv_vals else 0.0
    within_target_pct = (
        round(
            100.0 * sum(1 for v in conv_vals if v <= target_h) / sample_rolls,
            1,
        )
        if sample_rolls
        else 100.0
    )
    within_breach_pct = (
        round(
            100.0 * sum(1 for v in conv_vals if v <= breach_h) / sample_rolls,
            1,
        )
        if sample_rolls
        else 100.0
    )
    first_try_pct = (
        round(
            100.0
            * sum(1 for r in merged_list if int(r.get("attempts", 1)) <= 1)
            / sample_rolls,
            1,
        )
        if sample_rolls
        else 100.0
    )
    avg_attempts = (
        round(
            sum(int(r.get("attempts", 1)) for r in merged_list) / sample_rolls,
            2,
        )
        if sample_rolls
        else 1.0
    )
    sample_builds = len(builds_list)
    build_success_pct = (
        round(
            100.0
            * sum(1 for b in builds_list if b.get("status") == "SUCCESS")
            / sample_builds,
            1,
        )
        if sample_builds
        else 100.0
    )

    calibration_advice = "Collecting baseline roll history (<5 rolls)."
    if sample_rolls >= 5:
        suggested_target = max(4.0, round(p90_h * 2.0) / 2.0)
        if within_target_pct < target_comp_pct and avg_attempts >= 1.8:
            calibration_advice = (
                f"{within_target_pct:.0f}% <= {target_h:g}h target (goal >={target_comp_pct:.0f}%) "
                f"due to multi-attempt CQ flake retries (avg {avg_attempts:.1f} tries, P90 {p90_h:.1f}h). "
                f"Keep {target_h:g}h/{breach_h:g}h to highlight flake lag, or widen with "
                f"--set-slo {roller_name}={suggested_target:g}:{max(breach_h, round(suggested_target * 2)):g}."
            )
        elif within_target_pct < target_comp_pct:
            calibration_advice = (
                f"{within_target_pct:.0f}% <= {target_h:g}h target (P90 {p90_h:.1f}h); "
                f"consider loosening via --set-slo {roller_name}={suggested_target:g}:{max(breach_h, round(suggested_target * 2)):g}."
            )
        elif within_target_pct >= 95.0 and p90_h < target_h * 0.65:
            tight_t = max(4.0, round((p90_h * 1.25) * 2.0) / 2.0)
            calibration_advice = (
                f"High compliance ({within_target_pct:.0f}% <= {target_h:g}h, P90 {p90_h:.1f}h); "
                f"can tighten via --set-slo {roller_name}={tight_t:g}:{round(tight_t * 2):g}."
            )
        else:
            calibration_advice = (
                f"Well-calibrated ({within_target_pct:.0f}% <= {target_h:g}h target, "
                f"{within_breach_pct:.0f}% <= {breach_h:g}h breach; P50 {p50_h:.1f}h, P90 {p90_h:.1f}h)."
            )

    stats = {
        "sample_rolls": sample_rolls,
        "p50_hours": p50_h,
        "p90_hours": p90_h,
        "max_hours": max_h,
        "within_target_pct": within_target_pct,
        "within_breach_pct": within_breach_pct,
        "first_try_pct": first_try_pct,
        "avg_attempts": avg_attempts,
        "sample_builds": sample_builds,
        "build_success_pct": build_success_pct,
        "calibration_advice": calibration_advice,
    }
    r_hist["stats"] = stats

    # Evaluate live SLO health state
    pending_count = int(p_info.get("pending_count", 0))
    oldest_ep = p_info.get("oldest_pending_epoch")
    lag_hours = (
        round(max(0.0, (now_epoch - float(oldest_ep)) / 3600.0), 1)
        if (pending_count > 0 and oldest_ep)
        else 0.0
    )

    consec_Build_failures = 0
    if pending_count > 0:
        for b in recent_builds:
            st = b.get("status", "")
            if st in ("STARTED", "SCHEDULED"):
                continue
            if st in ("FAILURE", "INFRA_FAILURE"):
                consec_Build_failures += 1
            elif st == "SUCCESS":
                break

    actionable_list = (
        (failure_classification or {}).get("actionable", [])
        if pending_count > 0
        else []
    )
    actionable_count = len(actionable_list)
    active_cq_failed = (
        int((pending_attempt.get("cq") or {}).get("failed", 0))
        if (pending_count > 0 and pending_attempt)
        else 0
    )

    if pending_count > 0 and (
        actionable_count > 0
        or lag_hours > breach_h
        or consec_Build_failures >= 3
    ):
        status = "breach"
        label = "SLO Breached"
        icon = "🔴"
        reasons = []
        if actionable_count > 0:
            reasons.append(f"{actionable_count} actionable failure(s)")
        if lag_hours > breach_h:
            reasons.append(f"lag ~{lag_hours:.1f}h > {breach_h:g}h breach")
        if consec_Build_failures >= 3:
            reasons.append(
                f"{consec_Build_failures} consecutive failed attempts"
            )
        reason = "; ".join(reasons)
        summary_text = f"Lag ~{lag_hours:.1f}h / {breach_h:g}h max ({reason})"
    elif pending_count > 0 and (
        lag_hours > target_h
        or consec_Build_failures == 2
        or active_cq_failed > 0
    ):
        status = "warning"
        label = "SLO At Risk"
        icon = "🟡"
        reasons = []
        if lag_hours > target_h:
            reasons.append(
                f"lag ~{lag_hours:.1f}h > {target_h:g}h target (breach >{breach_h:g}h)"
            )
        if consec_Build_failures == 2:
            reasons.append("2 consecutive failed attempts")
        if active_cq_failed > 0:
            reasons.append(f"{active_cq_failed} active CQ failure(s)")
        reason = "; ".join(reasons)
        summary_text = f"Lag ~{lag_hours:.1f}h / ≤{target_h:g}h SLO ({reason})"
    else:
        status = "healthy"
        label = "Within SLO"
        icon = "🟢"
        if pending_count == 0:
            reason = f"0 pending commits (target ≤{target_h:g}h)"
            summary_text = f"0h lag / ≤{target_h:g}h SLO"
        else:
            reason = (
                f"unrolled lag ~{lag_hours:.1f}h within ≤{target_h:g}h target"
            )
            summary_text = f"Lag ~{lag_hours:.1f}h / ≤{target_h:g}h SLO"

    return {
        "status": status,
        "label": label,
        "icon": icon,
        "target_hours": target_h,
        "breach_hours": breach_h,
        "target_compliance_pct": target_comp_pct,
        "lag_hours": lag_hours,
        "oldest_pending_epoch": oldest_ep if pending_count > 0 else None,
        "consecutive_failures": consec_Build_failures,
        "actionable_failures": actionable_count,
        "active_cq_failures": active_cq_failed,
        "reason": reason,
        "summary_text": summary_text,
        "stats": stats,
    }


def render_markdown_status_table(
    roller_rows: list[dict],
    watched_cls: list[dict] | None = None,
    now_sec: float | None = None,
) -> str:
    """Render the concise 4-column Markdown status table with SLO indicators and approximate local + relative times."""
    now = now_sec if now_sec is not None else time.time()
    lines = [
        "| Roller / CL & SLO Health | Pinned → Head (Pending) & Last Landed | Pending Attempt | Last Failed Attempt |",
        "| :--- | :--- | :--- | :--- |",
    ]
    for r in roller_rows:
        name = r["name"]
        slo = r.get("slo") or {}
        slo_icon = slo.get("icon", "🟢")
        slo_label = slo.get("label", "Within SLO")
        slo_summary = slo.get("summary_text", "")
        slo_stats = slo.get("stats") or {}
        stats_line = ""
        if slo_stats.get("sample_rolls"):
            stats_line = (
                f"<br>*(P50 {slo_stats['p50_hours']:.1f}h · "
                f"P90 {slo_stats['p90_hours']:.1f}h · "
                f"{slo_stats['within_target_pct']:.0f}% ≤{slo.get('target_hours', 12):g}h)*"
            )
        col1_roller = (
            f"{slo_icon} **`{name}`** -- **{slo_label}**<br>"
            f"{slo_summary}{stats_line}"
        )

        pinned = r["pinned_revision"]
        head = r["head_revision"]
        p_count = r["pending_count"]
        if p_count > 0:
            rev_str = f"`{pinned}` → `{head}` (**{p_count} pending**)"
            if slo.get("oldest_pending_epoch"):
                rev_str += f"<br>Oldest pending: {format_time_pair(slo['oldest_pending_epoch'], now)}"
        else:
            rev_str = f"`{pinned}` (**0 pending**, up to date)"

        landed = r.get("last_landed") or {}
        if landed.get("epoch"):
            t_str = format_time_pair(landed["epoch"], now)
            cl_part = (
                f" via [fxr/{landed['cl_num']}]({landed['cl_url']})"
                if landed.get("cl_url")
                else ""
            )
            sha_part = (
                f" (`{landed['commit']}`)" if landed.get("commit") else ""
            )
            rev_str += f"<br>Landed {t_str}{cl_part}{sha_part}"

        pa = r.get("pending_attempt")
        if pa:
            cl_md = (
                f"[fxr/{pa['cl_num']}/{pa.get('patchset') or '1'}]({pa['cl_url']})"
                if pa.get("cl_url")
                else "*creating CL*"
            )
            b_md = (
                f"[`{pa['build_id']}`]({pa['build_url']})"
                if pa.get("build_url")
                else "build"
            )
            t_md = (
                f" {format_time_pair(pa['start_epoch'], now)}"
                if pa.get("start_epoch")
                else ""
            )
            cq = pa.get("cq")
            cq_md = (
                f", `{cq['passed']}/{cq['total']}` passed, `{cq['failed']}` failed, `{cq['running']}` running"
                if cq and cq.get("total")
                else ""
            )
            col3 = f"{cl_md} ({b_md}): `{pa['status']}`{t_md}, {pa.get('attempt_kind', '')}{cq_md}"
        else:
            col3 = "--"

        lf = r.get("last_failed_attempt")
        if p_count > 0 and lf:
            cl_md = (
                f"[fxr/{lf['cl_num']}/{lf.get('patchset') or '1'}]({lf['cl_url']})"
                if lf.get("cl_url") and lf.get("cl_num")
                else "no CL"
            )
            b_md = (
                f"[`{lf['build_id']}`]({lf['build_url']})"
                if lf.get("build_url")
                else "build"
            )
            t_md = (
                f" {format_time_pair(lf['end_epoch'], now)}"
                if lf.get("end_epoch")
                else ""
            )
            summary_str = (lf.get("failure_summary") or "").replace("|", "\\|")
            col4 = f"{cl_md} ({b_md}): ended{t_md}, {lf.get('attempt_kind', '')} -- {summary_str}"
        else:
            col4 = "-- *(up to date)*"

        lines.append(f"| {col1_roller} | {rev_str} | {col3} | {col4} |")

    for sc in watched_cls or []:
        if not sc:
            continue
        ps_suffix = f"/{sc['patchset']}" if sc.get("patchset") else ""
        col1 = f"**[fxr/{sc['cl_num']}{ps_suffix}]({sc['cl_url']})**<br>({sc.get('subject', '')})"
        up_t = (
            f" (PS{sc['patchset']} uploaded {format_time_pair(sc['ps_created_epoch'], now)})"
            if sc.get("ps_created_epoch")
            else ""
        )
        col2 = f"`{sc.get('status', 'UNKNOWN')}`{up_t}"
        cq = sc.get("cq")
        cq_md = (
            f"`{cq['passed']}/{cq['total']}` CQ tryjobs passed (`{cq['failed']}` failed, `{cq['running']}` running)"
            if cq and cq.get("total")
            else "No active CQ run"
        )
        col3 = cq_md
        col4 = f"`{sc.get('unresolved_comment_count', 0)}` unresolved comments"
        lines.append(f"| {col1} | {col2} | {col3} | {col4} |")

    return "\n".join(lines)


def collect_rollers_snapshot(
    fuchsia_root: Path,
    state_path: Path,
    history_path: Path,
    worktree_dir: Path | None = None,
    watched_cl_nums: list[str] | None = None,
    landed_cache: dict[tuple[str, str], dict] | None = None,
    run_monitor: bool = False,
    update_skill: bool = False,
    disable_retrigger: bool = False,
) -> tuple[dict, dict, list[str]]:
    """Collect full roller report, summary snapshot dict, and skill sync messages."""
    rollers, pending = discover_rollers_and_pending(fuchsia_root)
    monitor_state = load_monitor_state(state_path)
    health_history = load_health_history(history_path)
    tree_info = fetch_tree_status(fuchsia_root)
    now_epoch = time.time()

    report: dict[str, dict] = {}
    roller_rows: list[dict] = []

    for name, info in rollers.items():
        builds = fetch_recent_builds(fuchsia_root, info["builder"], count=3)
        update_scheduler_job_from_builds(info, builds)

        step_cache: dict[str, dict] = {}
        cl_builds_cache: dict[tuple[str, str | None], list[dict]] = {}
        subbuild_cache: dict[str, list[dict]] = {}
        cls_cache: dict[str, dict] = {}
        roller_proj = info.get("luci_project", "fuchsia")
        for b in builds:
            bid = b.get("id")
            if bid and b.get("status") in (
                "STARTED",
                "FAILURE",
                "INFRA_FAILURE",
            ):
                step_cache[bid] = inspect_roll_build_steps(fuchsia_root, bid)

        for idx, b in enumerate(builds):
            bid = b.get("id")
            if bid in step_cache:
                prev_info = None
                for older in builds[idx + 1 :]:
                    older_id = older.get("id")
                    if older_id in step_cache:
                        prev_info = step_cache[older_id]
                        break
                b["attempt_kind"] = describe_roll_attempt(
                    step_cache[bid], prev_info
                )
                b_cl = step_cache[bid].get("cl_num")
                b_ps = step_cache[bid].get("patchset")
                if b_cl:
                    cache_key = (b_cl, b_ps)
                    if cache_key not in cl_builds_cache:
                        _, fetched_builds, cl_err = fetch_cl_builds(
                            fuchsia_root, b_cl, b_ps
                        )
                        cl_builds_cache[cache_key] = (
                            [] if cl_err is not None else fetched_builds
                        )
                    b_cls = classify_roll_failures(
                        name,
                        b,
                        step_cache[bid],
                        cl_builds_cache[cache_key],
                        fuchsia_root=fuchsia_root,
                        subbuild_cache=subbuild_cache,
                        luci_project=roller_proj,
                    )
                    cls_cache[bid] = b_cls
                    b["flake_signatures"] = b_cls.get("flake_signatures", [])

        latest = builds[0] if builds else {}
        latest_id = latest.get("id")
        latest_status = latest.get("status", "UNKNOWN")
        latest_steps = step_cache.get(latest_id, {})
        cl_num = latest_steps.get("cl_num")
        patchset = latest_steps.get("patchset")
        triage_md = None
        cl_builds: list[dict] = []
        if cl_num and latest_status in (
            "STARTED",
            "FAILURE",
            "INFRA_FAILURE",
        ):
            cache_key = (cl_num, patchset)
            if cache_key in cl_builds_cache:
                cl_builds = cl_builds_cache[cache_key]
                triage_md, _ = run_triage_cl(
                    fuchsia_root,
                    cl_num,
                    patchset,
                    builds=cl_builds,
                    subbuild_cache=subbuild_cache,
                )
            else:
                _, cl_builds, cl_err = fetch_cl_builds(
                    fuchsia_root, cl_num, patchset
                )
                if cl_err is not None:
                    triage_md = cl_err
                else:
                    triage_md, _ = run_triage_cl(
                        fuchsia_root,
                        cl_num,
                        patchset,
                        builds=cl_builds,
                        subbuild_cache=subbuild_cache,
                    )

        failure_classification = None
        if latest_status in ("STARTED", "FAILURE", "INFRA_FAILURE"):
            failure_classification = (
                cls_cache[latest_id]
                if latest_id in cls_cache
                else classify_roll_failures(
                    name,
                    latest,
                    latest_steps,
                    cl_builds,
                    fuchsia_root=fuchsia_root,
                    subbuild_cache=subbuild_cache,
                    luci_project=roller_proj,
                )
            )

        last_failed = fetch_last_failed_build(
            fuchsia_root, info["builder"], builds
        )
        last_failed_info = None
        last_failed_attempt = None
        if last_failed:
            f_id = last_failed.get("id")
            f_steps = step_cache.get(f_id) or inspect_roll_build_steps(
                fuchsia_root, f_id
            )
            f_cl = f_steps.get("cl_num")
            f_ps = f_steps.get("patchset")
            f_prev_steps = None
            for idx, b in enumerate(builds):
                if b.get("id") == f_id:
                    for older in builds[idx + 1 :]:
                        if older.get("id") in step_cache:
                            f_prev_steps = step_cache[older["id"]]
                            break
                    break
            f_attempt_kind = describe_roll_attempt(f_steps, f_prev_steps)
            f_gerrit_url = (
                f"https://fuchsia-review.googlesource.com/c/fuchsia/+/{f_cl}"
                + (f"/{f_ps}" if f_ps else "")
                if f_cl
                else extract_gerrit_url_from_summary(
                    last_failed.get("summaryMarkdown", "")
                )
            )
            f_triage_md = None
            f_brief = _first_meaningful_summary_line(
                last_failed.get("summaryMarkdown", "")
            )
            f_flake_sigs: list[str] = []
            if f_cl:
                cache_key = (f_cl, f_ps)
                f_cl_builds = cl_builds_cache.get(cache_key)
                if f_cl_builds is None:
                    _, f_cl_builds, f_err = fetch_cl_builds(
                        fuchsia_root, f_cl, f_ps
                    )
                    if f_err is not None:
                        f_cl_builds = []
                f_triage_md, f_brief = run_triage_cl(
                    fuchsia_root,
                    f_cl,
                    f_ps,
                    builds=f_cl_builds,
                    subbuild_cache=subbuild_cache,
                )
                f_cls = (
                    cls_cache[f_id]
                    if f_id in cls_cache
                    else classify_roll_failures(
                        name,
                        last_failed,
                        f_steps,
                        f_cl_builds,
                        fuchsia_root=fuchsia_root,
                        subbuild_cache=subbuild_cache,
                        luci_project=roller_proj,
                    )
                )
                f_flake_sigs = f_cls.get("flake_signatures", [])
            elif f_gerrit_url:
                f_brief = f"{f_gerrit_url} ({f_brief})"
            last_failed_info = {
                "build_id": f_id,
                "build_url": f"https://cr-buildbucket.appspot.com/build/{f_id}",
                "status": last_failed.get("status"),
                "create_time": last_failed.get("createTime", ""),
                "end_time": last_failed.get("endTime", ""),
                "gerrit_url": f_gerrit_url,
                "attempt_kind": f_attempt_kind,
                "brief_summary": f_brief,
                "triage_report": f_triage_md,
                "flake_signatures": f_flake_sigs,
            }
            last_failed_attempt = {
                "build_id": f_id,
                "build_url": f"https://cr-buildbucket.appspot.com/build/{f_id}",
                "start_epoch": _iso_to_epoch(last_failed.get("createTime")),
                "end_epoch": _iso_to_epoch(
                    last_failed.get("endTime") or last_failed.get("createTime")
                ),
                "cl_num": f_cl,
                "patchset": f_ps,
                "cl_url": f_gerrit_url,
                "attempt_kind": f_attempt_kind,
                "failure_summary": f_brief,
            }

        pending_attempt = None
        if latest_status == "STARTED":
            cl_url = (
                f"https://fuchsia-review.googlesource.com/c/fuchsia/+/{cl_num}/{patchset}"
                if (cl_num and patchset)
                else (
                    f"https://fuchsia-review.googlesource.com/c/fuchsia/+/{cl_num}"
                    if cl_num
                    else None
                )
            )
            cq_summary = (
                _summarize_cq_builds(fuchsia_root, cl_num, patchset, cl_builds)
                if (cl_num and cl_builds)
                else None
            )
            pending_attempt = {
                "build_id": latest_id,
                "build_url": (
                    f"https://cr-buildbucket.appspot.com/build/{latest_id}"
                    if latest_id
                    else None
                ),
                "status": "STARTED",
                "start_epoch": _iso_to_epoch(latest.get("createTime")),
                "cl_num": cl_num,
                "patchset": patchset,
                "cl_url": cl_url,
                "attempt_kind": latest.get("attempt_kind") or "in progress",
                "cq": cq_summary,
            }

        p_info = pending.get(name, {})
        pinned_rev = p_info.get("pinned_revision", "")
        head_rev = p_info.get("upstream_head", "")
        pending_count = p_info.get("pending_count", 0)
        pending_commits = [
            {
                "sha": c["short_sha"],
                "subject": c["subject"],
                "epoch": c.get("epoch"),
            }
            for c in p_info.get("pending_commits", [])
        ]

        last_landed = fetch_last_landed_roll(
            fuchsia_root,
            name,
            info["manifest_project"],
            pinned_rev,
            cache=landed_cache,
        )

        r_state = monitor_state.get("flake_streaks", {}).get(name, {})
        backoff_info = None
        if r_state.get("streak_count", 0) >= 2:
            backoff_info = {
                "streak": r_state.get("streak_count", 0),
                "signatures": r_state.get("signatures", []),
            }

        slo_eval = update_and_evaluate_roller_slo(
            history=health_history,
            roller_name=name,
            manifest_project=info["manifest_project"],
            schedule=info["schedule"],
            p_info=p_info,
            last_landed=last_landed,
            recent_builds=builds,
            failure_classification=failure_classification,
            pending_attempt=pending_attempt,
            now_epoch=now_epoch,
        )

        proj = info.get("luci_project", "fuchsia")
        bucket = info.get("bucket", "global.roller")
        job_id = info.get("scheduler_job", "")

        roller_rows.append(
            {
                "name": name,
                "manifest_project": info["manifest_project"],
                "path": info["path"],
                "schedule": info["schedule"],
                "builder_url": f"https://ci.chromium.org/p/{proj}/builders/{bucket}/{name}",
                "scheduler_url": f"https://luci-scheduler.appspot.com/jobs/{proj}/{job_id}",
                "pinned_revision": pinned_rev[:12],
                "head_revision": head_rev[:12],
                "pending_count": pending_count,
                "pending_commits": pending_commits,
                "last_landed": last_landed,
                "pending_attempt": pending_attempt,
                "last_failed_attempt": last_failed_attempt,
                "backoff": backoff_info,
                "slo": slo_eval,
            }
        )

        report[name] = {
            **info,
            "pending": p_info,
            "last_landed": last_landed,
            "slo": slo_eval,
            "recent_builds": builds,
            "active_or_failed_cl": (
                f"https://fuchsia-review.googlesource.com/c/fuchsia/+/{cl_num}"
                + (f"/{patchset}" if patchset else "")
                if cl_num
                else None
            ),
            "active_attempt_kind": latest.get("attempt_kind"),
            "triage_report": triage_md,
            "failure_classification": failure_classification,
            "last_failed_run": last_failed_info,
        }

    try:
        save_health_history(history_path, health_history)
    except OSError:
        pass

    for name, data in report.items():
        cls = data.get("failure_classification") or {}
        if not cls.get("actionable") and cls.get("flakes"):
            data["retrigger_policy"] = evaluate_flake_retrigger_policy(
                fuchsia_root,
                name,
                data,
                report,
                tree_info,
                monitor_state,
            )
        else:
            data["retrigger_policy"] = None

    skill_updates = sync_skill_files(
        rollers, force_write=update_skill, worktree_dir=worktree_dir
    )

    monitor_summary = None
    if run_monitor:
        monitor_summary = run_monitor_actions(
            fuchsia_root,
            rollers,
            report,
            monitor_state,
            state_path,
            disable_retrigger=disable_retrigger,
        )

    watched_cls = []
    for cl_id in watched_cl_nums or []:
        cl_status = fetch_watched_cl_status(fuchsia_root, cl_id)
        if cl_status:
            watched_cls.append(cl_status)

    markdown_table = render_markdown_status_table(
        roller_rows, watched_cls=watched_cls, now_sec=now_epoch
    )
    snapshot = {
        "updated_epoch": now_epoch,
        "tree_status": {
            "tree": tree_info.get("tree", "fuchsia-stem"),
            "state": tree_info.get("general_state", "UNKNOWN"),
            "message": tree_info.get("message", ""),
            "epoch": _iso_to_epoch(tree_info.get("create_time")),
            "last_reopened_epoch": _iso_to_epoch(
                tree_info.get("last_reopened_at")
            ),
        },
        "rollers": roller_rows,
        "watched_cls": watched_cls,
        "skill_cl": watched_cls[0] if watched_cls else None,
        "markdown_table": markdown_table,
        "monitor_summary": monitor_summary,
    }
    return report, snapshot, skill_updates


_JSON_SCHEMA_EPILOG = """\
JSON Output Schema (--json):
  {
    "tree_status": {"tree": str, "state": str, "message": str, "epoch": float | null},
    "rollers": {
      "<roller_name>": {
        "luci_project": str, "bucket": str, "builder": str, "scheduler_job": str,
        "pending": {"pinned_revision": str, "upstream_head": str, "pending_count": int, "pending_commits": list},
        "last_landed": {"commit": str | null, "epoch": float | null, "cl_num": str | null, "cl_url": str | null},
        "slo": {"status": "healthy" | "warning" | "breach", "lag_hours": float, "stats": dict},
        "recent_builds": list[dict],
        "failure_classification": {"actionable": list[dict], "flakes": list[dict], "issue_key": str | null, "issue_title": str | null} | null,
        "retrigger_policy": {"should_retrigger": bool, "is_persistent": bool, "streak_count": int, "backoff_reasons": list[str]} | null
      }
    },
    "snapshot": {"updated_epoch": float, "rollers": list[dict], "watched_cls": list[dict], "markdown_table": str},
    "markdown_table": str,
    "skill_updates": list[str],
    "monitor_summary": {
      "retriggered": list[{"roller": str, "build_id": str, "flakes": str}],
      "retrigger_errors": list[{"roller": str, "build_id": str, "error": str}],
      "held_flakes": list[{"roller": str, "build_id": str, "reasons": list[str]}],
      "actionable_issues": list[{"roller": str, "builder": str, "issue_key": str, "issue_title": str,
                                 "roller_build_id": str, "roller_build_url": str, "roll_cl_num": str,
                                 "roll_cl_url": str, "failing_builders": list[dict], "pending_shas": list[str],
                                 "pinned_revision": str, "upstream_head": str, "upstream_remote": str, "target_path": str}]
    } | null
  }
"""


def main() -> int:
    default_state_dir = (
        Path(
            os.environ.get(
                "XDG_STATE_HOME", str(Path.home() / ".local" / "state")
            )
        )
        / "fuchsia-libc-rollers"
    )
    parser = argparse.ArgumentParser(
        description="Pure CLI status, triage, flake retrigger, and SLO calibration tool for Fuchsia libc rollers.",
        epilog=_JSON_SCHEMA_EPILOG,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "--fuchsia-dir",
        type=Path,
        help="Optional path to a Fuchsia checkout (auto-detected if present; runs checkout-free via Gitiles if absent).",
    )
    parser.add_argument(
        "--worktree-dir",
        type=Path,
        help="Optional writable Fuchsia worktree path targeted when --update-skill writes drifted config.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Output structured status report (and --monitor summary when enabled) as JSON.",
    )
    parser.add_argument(
        "--table-only",
        action="store_true",
        help="Output only the concise 4-column Markdown status table.",
    )
    parser.add_argument(
        "--retrigger",
        action="append",
        help=(
            "Manually retrigger the specified roller (e.g., llvm-libc-roller, scudo-roller, "
            "gwp_asan-roller, linux-syscall-support-roller)."
        ),
    )
    parser.add_argument(
        "--reason",
        default="Retrigger after unrelated Fuchsia flake",
        help="Reason string recorded when retriggering.",
    )
    parser.add_argument(
        "--update-skill",
        action="store_true",
        help="Self-update SKILL.md and DEFAULT_ROLLERS if any LUCI builder, bucket, URL, or schedule details changed.",
    )
    parser.add_argument(
        "--monitor",
        action="store_true",
        help=(
            "Evaluate automated flake retrigger policy across all rollers (auto-retriggering "
            "transient unrelated flakes with persistent-failure backoff in --state-file) and "
            "populate monitor_summary in --json output."
        ),
    )
    parser.add_argument(
        "--disable-retrigger",
        action="store_true",
        help="Evaluate --monitor flake policy without sending LUCI Scheduler EmitTriggers RPCs.",
    )
    parser.add_argument(
        "--watch-cl",
        action="append",
        default=[],
        help="Optional Gerrit CL number(s) to include in the status table and JSON snapshot.",
    )
    parser.add_argument(
        "--state-file",
        type=Path,
        default=default_state_dir / "monitor_state.json",
        help="Path to persistent JSON file tracking flake retrigger streaks for --monitor.",
    )
    parser.add_argument(
        "--history-file",
        type=Path,
        default=default_state_dir / "roller_health_history.json",
        help="Path to persistent JSON file tracking historical roll convergence and SLO thresholds.",
    )
    parser.add_argument(
        "--bb-bin",
        type=Path,
        help="Explicit path to the Buildbucket (bb) CLI binary (or set BB_BIN).",
    )
    parser.add_argument(
        "--luci-auth-bin",
        type=Path,
        help="Explicit path to the luci-auth CLI binary (optional when LUCI_AUTH_CREDENTIAL_HELPER is set).",
    )
    parser.add_argument(
        "--luci-project",
        help="Explicit LUCI project owning global.roller builders (auto-discovered from //sdk/lib/c/README.md if omitted).",
    )
    parser.add_argument(
        "--set-slo",
        action="append",
        default=[],
        metavar="ROLLER=TARGET_H:BREACH_H",
        help=(
            "Update per-roller SLO thresholds in --history-file "
            "(e.g., --set-slo llvm-libc-roller=12:24 --set-slo scudo-roller=18:36)."
        ),
    )
    args = parser.parse_args()

    _TOOL_OVERRIDES["bb"] = args.bb_bin
    _TOOL_OVERRIDES["luci-auth"] = args.luci_auth_bin
    _TOOL_OVERRIDES["luci_project"] = args.luci_project

    fuchsia_root = find_fuchsia_root(args.fuchsia_dir)
    wt_dir = (
        args.worktree_dir.expanduser().resolve()
        if args.worktree_dir is not None
        else None
    )
    state_path = args.state_file.expanduser().resolve()
    history_path = args.history_file.expanduser().resolve()

    if args.set_slo:
        updated_cfg = apply_slo_overrides(history_path, args.set_slo)
        slo_out = sys.stderr if (args.json or args.table_only) else sys.stdout
        print(f"Updated SLO configuration in {history_path}:", file=slo_out)
        for r_name, cfg in updated_cfg.items():
            print(
                f"  - {r_name}: target <= {cfg['target_hours']:g}h, "
                f"breach > {cfg['breach_hours']:g}h",
                file=slo_out,
            )
        if not args.table_only and not args.json and not args.monitor:
            return 0

    if args.retrigger:
        rollers, _ = discover_rollers_and_pending(fuchsia_root)
        for r in args.retrigger:
            resp = retrigger_roller(fuchsia_root, rollers, r, args.reason)
            print(
                f"Triggered {r} ({rollers[r]['luci_project']}/{rollers[r]['scheduler_job']}): "
                f"{json.dumps(resp)}"
            )
        return 0

    # Redirect [MONITOR] progress lines to stderr when --json is requested
    # alongside --monitor so stdout remains pure parseable JSON.
    orig_stdout = sys.stdout
    if args.json and args.monitor:
        sys.stdout = sys.stderr
    try:
        report, snapshot, skill_updates = collect_rollers_snapshot(
            fuchsia_root,
            state_path,
            history_path,
            worktree_dir=wt_dir,
            watched_cl_nums=args.watch_cl,
            run_monitor=args.monitor,
            update_skill=args.update_skill,
            disable_retrigger=args.disable_retrigger,
        )
    finally:
        sys.stdout = orig_stdout

    if args.json:
        print(
            json.dumps(
                {
                    "tree_status": snapshot["tree_status"],
                    "rollers": report,
                    "snapshot": snapshot,
                    "markdown_table": snapshot["markdown_table"],
                    "skill_updates": skill_updates,
                    "monitor_summary": snapshot.get("monitor_summary"),
                },
                indent=2,
            )
        )
        return 0

    if args.table_only:
        print(snapshot["markdown_table"])
        return 0

    for msg in skill_updates:
        print(f"[SKILL SYNC] {msg}")

    t_info = snapshot["tree_status"]
    print(
        f"=== Tree Status ({t_info['tree']}): {t_info['state']} "
        f"({t_info['message']}) ===\n"
    )
    print(snapshot["markdown_table"])
    print()

    for name, data in report.items():
        p = data["pending"]
        pinned_short = p.get("pinned_revision", "unknown")[:12]
        head_short = p.get("upstream_head", "unknown")[:12]
        p_count = p.get("pending_count", 0)
        print(
            f"=== {name} ({data['manifest_project']}) | "
            f"job: {data['luci_project']}/{data['scheduler_job']} | "
            f"pinned: {pinned_short} | head: {head_short} | "
            f"pending: {p_count} commit(s) ==="
        )
        for c in p.get("pending_commits", []):
            print(f"  {c['short_sha']} {c['subject']}")
        if data.get("slo"):
            slo = data["slo"]
            st = slo.get("stats") or {}
            print(
                f"SLO Health: {slo['icon']} {slo['label']} -- {slo['summary_text']} "
                f"(target <= {slo['target_hours']:g}h, breach > {slo['breach_hours']:g}h)"
            )
            if st.get("sample_rolls"):
                print(
                    f"  Historical Convergence ({st['sample_rolls']} rolls): "
                    f"P50={st['p50_hours']:.1f}h, P90={st['p90_hours']:.1f}h, "
                    f"max={st['max_hours']:.1f}h, <=target={st['within_target_pct']:.0f}%, "
                    f"<=breach={st['within_breach_pct']:.0f}%, "
                    f"1st-try={st['first_try_pct']:.0f}% (avg {st['avg_attempts']:.1f} attempts)"
                )
                print(f"  SLO Calibration: {st.get('calibration_advice', '')}")
        print("Recent builds:")
        for b in data["recent_builds"]:
            bid = b.get("id")
            st = b.get("status")
            ct = b.get("createTime", "")
            et = b.get("endTime", "")
            ak = f" -- {b['attempt_kind']}" if b.get("attempt_kind") else ""
            print(
                f"  - https://cr-buildbucket.appspot.com/build/{bid} [{st}] ({ct} -> {et}){ak}"
            )
        if data.get("last_failed_run"):
            lf = data["last_failed_run"]
            print(
                f"Last failed run: {lf['build_url']} ({lf['end_time']}) "
                f"[{lf['attempt_kind']}] -> {lf['brief_summary']}"
            )
        if data["triage_report"]:
            ak = (
                f" ({data['active_attempt_kind']})"
                if data.get("active_attempt_kind")
                else ""
            )
            print(f"\nActive / Failed CL Triage{ak}:")
            print(data["triage_report"])
        if data.get("retrigger_policy"):
            pol = data["retrigger_policy"]
            persist_label = (
                f"persistent (streak={pol['streak_count']}, "
                f"cooldown={pol['cooldown_seconds'] // 60}m, "
                f"elapsed={pol['elapsed_seconds'] // 60}m)"
                if pol.get("is_persistent")
                else "transient (streak=1)"
            )
            action_label = (
                "RETRIGGER" if pol.get("should_retrigger") else "BACKOFF / HOLD"
            )
            print(
                f"\nRetrigger Policy: {action_label} [{persist_label}] "
                f"signatures={pol.get('signatures', [])}"
            )
            if pol.get("cross_roller_matches"):
                print(
                    f"  Cross-roller matches: {', '.join(pol['cross_roller_matches'])}"
                )
            for stream_name, s_info in (
                pol.get("ci_health", {}).get("streams", {}).items()
            ):
                print(
                    f"  CI {stream_name}: latest completed={s_info['latest_completed_status']} "
                    f"({s_info['latest_completed_id']} at {s_info['latest_completed_create_time']}) "
                    f"same_sig_failed={s_info['failed_with_same_signature']} "
                    f"green_since_roll={s_info['green_since_roll']}"
                )
            if pol.get("fix_signals"):
                print(f"  Fix signals: {'; '.join(pol['fix_signals'])}")
            if pol.get("backoff_reasons"):
                print(
                    f"  Hold/backoff reasons: {'; '.join(pol['backoff_reasons'])}"
                )
        print()

    return 0


if __name__ == "__main__":
    sys.exit(main())
