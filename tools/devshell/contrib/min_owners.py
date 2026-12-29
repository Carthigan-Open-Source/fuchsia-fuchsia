#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Suggests the smallest set of code owners that covers every file in a commit.

Gets each changed file's owners from the Gerrit code-owners plugin, then
searches for the fewest owners who together cover every file. When several
sets are equally small, it prefers owners from closer OWNERS files. Pass --all
to see every smallest set.

If more than 5 reviewers are needed, it points to the docs for asking for an
owners override.

Ties between equally good owners are broken randomly to spread out review
load. The randomness is seeded by today's date and the commit author, so
repeated runs on the same day give the same answer. (Very large changes fall
back to a simpler search that doesn't do this.)

Root OWNERS members can approve anything, so they'd always be picked. To avoid
that, they're only used for files that have no other owners, unless you pass
--include-root. Owners whose calendar says they're out of office, and who won't
be back within 4 hours, are skipped the same way. That check uses the prebuilt
`luci-auth` (or one on PATH), which works without logging in on cloudtops and
needs `luci-auth login -scopes-gerrit` elsewhere; without it, the check is
skipped with a note.
"""

import argparse
import collections
import concurrent.futures
import dataclasses
import datetime
import json
import os
import random
import re
import shutil
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Callable, Mapping, Set
from typing import Any, TypeVar

# Gerrit prefixes JSON responses with this to prevent XSSI.
XSSI_PREFIX = ")]}'"

# A nonexistent top-level path only matches root OWNERS, so its owners are
# exactly the root owners.
ROOT_PROBE_PATH = "__min_owners_nonexistent__"

HTTP_TIMEOUT_SECS = 30
MAX_WORKERS = 8
MAX_RETRIES = 6
INITIAL_BACKOFF_SECS = 1.0
MAX_BACKOFF_SECS = 30.0
RETRYABLE_HTTP_CODES = frozenset({429, 502, 503, 504})

SHORTLINK_HOSTS = {
    "fxr": "https://fuchsia-review.googlesource.com",
    "fxrev.dev": "https://fuchsia-review.googlesource.com",
    "tqr": "https://turquoise-internal-review.googlesource.com",
}

GERRIT_OAUTH_SCOPE = "https://www.googleapis.com/auth/gerritcodereview"

# Pinned in //manifests/prebuilts. This file is in //tools/devshell/contrib.
PREBUILT_LUCI_AUTH = os.path.join(
    os.path.dirname(os.path.abspath(__file__)),
    "../../../prebuilt/tools/luci-auth/luci-auth",
)

# Keeps availability request URLs well under Gerrit's URL length limit.
AVAILABILITY_BATCH_SIZE = 100

# Short OOO blocks (appointments, errands) shouldn't stop someone from getting
# a review they'll see later the same day.
OOO_GRACE_SECS = 4 * 60 * 60

# Past this many reviewers, collecting approvals is enough of a burden that an
# owners override is worth considering, per the OWNERS docs.
OVERRIDE_SUGGESTION_THRESHOLD = 5
OWNERS_OVERRIDE_DOCS = (
    "https://fuchsia.dev/fuchsia-src/development/source_code/owners"
    "#owners-override"
)

Getter = Callable[[str], Any]
T = TypeVar("T")


def git(*args: str) -> str:
    return subprocess.check_output(["git", *args], text=True).strip()


def parse_name_status(out: str) -> list[str]:
    """Returns the paths in `git diff --name-status -z` output."""
    files: set[str] = set()
    fields = iter(out.split("\0"))
    for status in fields:
        if not status:
            continue
        files.add(next(fields))
        # Renames and copies list a second path. Both need owner approval.
        if status[0] in "RC":
            files.add(next(fields))
    return sorted(files)


def diff_args(rev: str) -> list[str]:
    """Returns the `git diff` revision args for a commit or range."""
    if ".." not in rev:
        # Gerrit diffs a commit against its first parent, which also gives
        # a useful file list for merge commits (unlike `rev^!`).
        return [f"{rev}^1", rev]
    # Use the merge base so that `main..HEAD` only counts this branch's
    # changes, even if local main has moved on since the branch was cut.
    base, tip = re.split(r"\.\.\.?", rev, maxsplit=1)
    return [f"{base or 'HEAD'}...{tip or 'HEAD'}"]


def changed_files(rev: str) -> list[str]:
    out = subprocess.check_output(
        ["git", "diff", "--name-status", "-M", "-z", *diff_args(rev)], text=True
    )
    return parse_name_status(out)


def parse_remote_url(url: str) -> tuple[str, str]:
    """Returns the Gerrit review host URL and project for a git remote URL."""
    # Matches e.g. https://fuchsia.googlesource.com/fuchsia and the short
    # sso://turquoise-internal/vendor/google form.
    m = re.match(
        r"(?:https?|sso|rpc)://([\w-]+)"
        r"(?:\.(?:git\.corp\.google|googlesource)\.com)?"
        r"/(?:a/)?(.+?)(?:\.git)?/?$",
        url,
    )
    if not m:
        raise ValueError(f"Can't figure out the Gerrit host from {url!r}")
    return f"https://{m.group(1)}-review.googlesource.com", m.group(2)


@dataclasses.dataclass(frozen=True)
class GerritChange:
    host: str
    change: str
    patchset: int | None = None


@dataclasses.dataclass(frozen=True)
class ChangeInfo:
    project: str
    branch: str
    author: str
    files: list[str]
    is_current: bool


def parse_change_ref(ref: str) -> GerritChange | None:
    """Parses a Gerrit CL URL or shortlink, or returns None for a git rev."""
    clean = re.split(r"[?#]", ref, maxsplit=1)[0].rstrip("/")
    m = re.match(
        r"^(?:https?://)?(fxr|fxrev\.dev|tqr)/(\d+)"
        r"(?:/(?:\d+\.\.)?(\d+)(?=/|$))?(?:/.*)?$",
        clean,
    )
    if m:
        return GerritChange(
            host=SHORTLINK_HOSTS[m.group(1)],
            change=m.group(2),
            patchset=int(m.group(3)) if m.group(3) else None,
        )
    m = re.match(
        r"^https?://([\w-]+-review)\.(?:git\.corp\.google|googlesource)\.com"
        r"/(?:c/(?:.+?/\+/)?)?(\d+)"
        r"(?:/(?:\d+\.\.)?(\d+)(?=/|$))?(?:/.*)?$",
        clean,
    )
    if m:
        return GerritChange(
            host=f"https://{m.group(1)}.googlesource.com",
            change=m.group(2),
            patchset=int(m.group(3)) if m.group(3) else None,
        )
    return None


def parse_json(body: str) -> Any:
    if not body.startswith(XSSI_PREFIX):
        raise RuntimeError(f"Unexpected Gerrit response: {body[:200]}")
    return json.loads(body[len(XSSI_PREFIX) :])


def _retry_delay(attempt: int, retry_after: str | None = None) -> float:
    if retry_after is not None:
        try:
            return max(0.0, min(float(retry_after), MAX_BACKOFF_SECS))
        except ValueError:
            pass
    base = INITIAL_BACKOFF_SECS * (2**attempt)
    return min(base + random.uniform(0, base * 0.25), MAX_BACKOFF_SECS)


def gerrit_getter(host: str, token: str | None = None) -> Getter:
    """Returns a function that GETs a Gerrit REST path and returns its JSON.

    Uses a Bearer token on /a/ when available because authenticated requests get
    much higher rate limits than anonymous ones and avoid spawning a gob-curl
    subprocess per file on private hosts. Falls back to anonymous requests on
    public hosts and gob-curl on private hosts. Retries HTTP 429 and transient
    5xx responses with shared backoff across worker threads.
    """
    cooldown_lock = threading.Lock()
    cooldown_until = 0.0

    def wait_for_cooldown() -> None:
        waited = False
        while True:
            with cooldown_lock:
                delay = cooldown_until - time.monotonic()
            if delay <= 0:
                break
            time.sleep(delay)
            waited = True
        if waited:
            # Stagger wakeups so worker threads don't slam Gerrit in lockstep.
            time.sleep(random.uniform(0, 0.5))

    def extend_cooldown(delay: float) -> None:
        nonlocal cooldown_until
        deadline = time.monotonic() + delay
        with cooldown_lock:
            if deadline > cooldown_until:
                cooldown_until = deadline

    def fetch_urllib(url: str, headers: dict[str, str]) -> Any:
        for attempt in range(MAX_RETRIES + 1):
            wait_for_cooldown()
            req = urllib.request.Request(url, headers=headers)
            try:
                with urllib.request.urlopen(
                    req, timeout=HTTP_TIMEOUT_SECS
                ) as resp:
                    return parse_json(resp.read().decode())
            except urllib.error.HTTPError as e:
                retry_after = (
                    e.headers.get("Retry-After") if e.headers else None
                )
                e.close()
                if e.code in RETRYABLE_HTTP_CODES and attempt < MAX_RETRIES:
                    extend_cooldown(_retry_delay(attempt, retry_after))
                    continue
                raise RuntimeError(f"GET {url} failed: {e}") from e
            except TimeoutError as e:
                if attempt < MAX_RETRIES:
                    extend_cooldown(_retry_delay(attempt))
                    continue
                raise RuntimeError(f"GET {url} failed: {e}") from e
            except urllib.error.URLError as e:
                raise RuntimeError(f"GET {url} failed: {e}") from e
        raise AssertionError("unreachable")

    def authenticated(path: str) -> Any:
        url = f"{host}/a{path}"
        for attempt in range(MAX_RETRIES + 1):
            wait_for_cooldown()
            proc = subprocess.run(
                ["gob-curl", "--silent", "--show-error", "--fail", url],
                capture_output=True,
                text=True,
            )
            if not proc.returncode:
                return parse_json(proc.stdout)
            m = re.search(r"error: (\d{3})\b", proc.stderr)
            if (
                m
                and int(m.group(1)) in RETRYABLE_HTTP_CODES
                and attempt < MAX_RETRIES
            ):
                extend_cooldown(_retry_delay(attempt))
                continue
            raise RuntimeError(f"gob-curl {url} failed: {proc.stderr[:200]}")
        raise AssertionError("unreachable")

    def probe_ok(url: str, headers: dict[str, str] | None = None) -> bool:
        for attempt in range(MAX_RETRIES + 1):
            wait_for_cooldown()
            req: str | urllib.request.Request = (
                urllib.request.Request(url, headers=headers) if headers else url
            )
            try:
                with urllib.request.urlopen(
                    req, timeout=HTTP_TIMEOUT_SECS
                ) as resp:
                    # Hosts that need auth redirect anonymous requests to a
                    # login page.
                    return bool(resp.url == url)
            except urllib.error.HTTPError as e:
                retry_after = (
                    e.headers.get("Retry-After") if e.headers else None
                )
                e.close()
                if e.code in (401, 403):
                    return False
                if e.code in RETRYABLE_HTTP_CODES and attempt < MAX_RETRIES:
                    extend_cooldown(_retry_delay(attempt, retry_after))
                    continue
                raise
            except TimeoutError as e:
                if attempt < MAX_RETRIES:
                    extend_cooldown(_retry_delay(attempt))
                    continue
                raise RuntimeError(f"GET {url} failed: {e}") from e
        raise AssertionError("unreachable")

    if token:
        auth_headers = {"Authorization": f"Bearer {token}"}
        if probe_ok(f"{host}/a/config/server/version", auth_headers):
            return lambda path: fetch_urllib(f"{host}/a{path}", auth_headers)

    if probe_ok(host + "/config/server/version"):
        return lambda path: fetch_urllib(host + path, {})
    if not shutil.which("gob-curl"):
        sys.exit(f"{host} needs auth, but gob-curl isn't on PATH")
    return authenticated


def gerrit_files(files_map: Mapping[str, Mapping[str, Any]]) -> list[str]:
    """Returns the changed file paths from a Gerrit revision's files map."""
    files: set[str] = set()
    for path, info in files_map.items():
        # Gerrit includes magic entries like /COMMIT_MSG and /MERGE_LIST.
        if path.startswith("/"):
            continue
        files.add(path)
        # Renames (but not copies) need owner approval for the old path too.
        if info.get("status") == "R" and "old_path" in info:
            files.add(info["old_path"])
    return sorted(files)


def fetch_change(get: Getter, change: GerritChange) -> ChangeInfo:
    """Returns project, branch, author, files, and current-ness for a CL."""
    if change.patchset is None:
        data = get(
            f"/changes/{change.change}"
            "?o=DETAILED_ACCOUNTS&o=CURRENT_REVISION&o=CURRENT_FILES"
        )
        rev_info = data["revisions"][data["current_revision"]]
        files = gerrit_files(rev_info.get("files", {}))
        is_current = True
    else:
        data = get(
            f"/changes/{change.change}"
            "?o=DETAILED_ACCOUNTS&o=ALL_REVISIONS&o=CURRENT_FILES"
        )
        current_rev = data["revisions"][data["current_revision"]]
        is_current = current_rev.get("_number") == change.patchset
        if is_current:
            rev_info = current_rev
            files = gerrit_files(rev_info.get("files", {}))
        else:
            rev_info = next(
                (
                    r
                    for r in data["revisions"].values()
                    if r.get("_number") == change.patchset
                ),
                None,
            )
            if rev_info is None:
                raise RuntimeError(
                    f"Patchset {change.patchset} not found on change "
                    f"{change.change}"
                )
            files = gerrit_files(
                get(
                    f"/changes/{change.change}/revisions/{change.patchset}/files"
                )
            )
    # Gerrit's code-owners plugin only grants implicit approval when the
    # patchset uploader is the change owner.
    owner_email = data.get("owner", {}).get("email") or ""
    uploader_email = rev_info.get("uploader", {}).get("email") or ""
    author = (
        owner_email if owner_email and owner_email == uploader_email else ""
    )
    return ChangeInfo(
        project=data["project"],
        branch=data["branch"],
        author=author,
        files=files,
        is_current=is_current,
    )


def fetch_approved_files(get: Getter, change_id: str) -> set[str]:
    """Returns paths already marked APPROVED in Gerrit's code_owners.status."""
    approved: set[str] = set()
    unapproved: set[str] = set()
    start = 0
    while True:
        query = f"?start={start}" if start else ""
        data = get(f"/changes/{change_id}/code_owners.status{query}")
        entries = data.get("file_code_owner_statuses", [])
        for entry in entries:
            for key in ("new_path_status", "old_path_status"):
                path_status = entry.get(key)
                if not path_status:
                    continue
                if path_status.get("status") == "APPROVED":
                    approved.add(path_status["path"])
                else:
                    unapproved.add(path_status["path"])
        if not data.get("more") or not entries:
            break
        start += len(entries)
    return approved - unapproved


def fetch_owners(
    get: Getter,
    project: str,
    branch: str,
    path: str,
    account_ids: dict[str, int] | None = None,
) -> dict[str, int] | None:
    """Returns {owner email: distance} for a path, or None if anyone owns it.

    Also adds each owner's Gerrit account ID to `account_ids`, if given.
    """
    data = get(
        "/projects/{}/branches/{}/code_owners/{}?o=DETAILS&limit=1000".format(
            urllib.parse.quote(project, safe=""),
            urllib.parse.quote(branch, safe=""),
            urllib.parse.quote(path, safe=""),
        )
    )
    if data.get("owned_by_all_users"):
        return None
    owners: dict[str, int] = {}
    for o in data.get("code_owners", []):
        account = o["account"]
        if "email" not in account:
            continue
        owners[account["email"]] = o.get("scorings", {}).get("DISTANCE", 0)
        if account_ids is not None and "_account_id" in account:
            account_ids[account["email"]] = account["_account_id"]
    return owners


def luci_auth_token() -> str:
    # Fall back to PATH for checkouts that haven't fetched the prebuilt yet.
    luci_auth = (
        PREBUILT_LUCI_AUTH
        if os.path.exists(PREBUILT_LUCI_AUTH)
        else shutil.which("luci-auth")
    )
    if not luci_auth:
        raise RuntimeError("luci-auth isn't in prebuilt/tools or on PATH")
    proc = subprocess.run(
        [luci_auth, "token", "-scopes", GERRIT_OAUTH_SCOPE],
        capture_output=True,
        text=True,
    )
    if proc.returncode:
        msg = proc.stderr.strip().splitlines()[-1:] or ["unknown error"]
        raise RuntimeError(f"luci-auth token failed: {msg[0]}")
    return proc.stdout.strip()


def out_of_office(
    host: str,
    account_ids: Mapping[str, int],
    token: str,
    now: float | None = None,
) -> set[str]:
    """Returns the emails of accounts whose calendar says they're OOO.

    People who'll be back within OOO_GRACE_SECS don't count. This uses
    Gerrit's Google-only availability plugin, which needs a Gaia OAuth token.
    gob-curl's credentials don't work for it.
    """
    if now is None:
        now = time.time()
    emails = {i: e for e, i in account_ids.items()}
    ids = sorted(emails)
    ooo: set[str] = set()
    for start in range(0, len(ids), AVAILABILITY_BATCH_SIZE):
        query = urllib.parse.urlencode(
            [("id", i) for i in ids[start : start + AVAILABILITY_BATCH_SIZE]]
        )
        req = urllib.request.Request(
            f"{host}/a/plugins/availability/statuses/?{query}",
            headers={"Authorization": f"Bearer {token}"},
        )
        try:
            with urllib.request.urlopen(req, timeout=HTTP_TIMEOUT_SECS) as resp:
                statuses = parse_json(resp.read().decode())
            for s in statuses:
                # OUTSIDE_WORKING_HOURS is ignored on purpose: it's often just
                # a different time zone, and they'll be back within a day.
                if s["status"] != "OUT_OF_OFFICE":
                    continue
                back = s.get("return_time", {}).get("seconds")
                if back is not None and back - now < OOO_GRACE_SECS:
                    continue
                ooo.add(emails[s["account_id"]])
        # This check is best-effort, so any failure (including timeouts,
        # which aren't URLErrors, and odd responses) just turns it off.
        except (OSError, RuntimeError, ValueError, LookupError, TypeError) as e:
            raise RuntimeError(f"availability lookup failed: {e!r}") from e
    return ooo


def prefer(
    owners: dict[str, int], keep: Callable[[str], bool]
) -> dict[str, int]:
    """Returns the owners that pass `keep`, or all of them if none do."""
    return {o: d for o, d in owners.items() if keep(o)} or owners


def owners_to_cover(
    file_owners: Mapping[str, Mapping[str, int] | None],
    root_owners: set[str],
    author: str,
    include_root: bool,
    unavailable: Set[str] = frozenset(),
) -> dict[str, dict[str, int]]:
    """Drops files that need no extra approval, and owners we'd rather skip.

    Unavailable owners, and root owners unless `include_root` is set, are
    only kept for files that nobody else can approve.
    """
    result: dict[str, dict[str, int]] = {}
    for f, owners in file_owners.items():
        # None means anyone can approve, and the author implicitly approves
        # files they own, so neither needs another reviewer.
        if owners is None or (author and author in owners):
            continue
        # Availability is checked first because an available root owner is a
        # better pick than one who's out of office.
        kept = prefer(dict(owners), lambda o: o not in unavailable)
        if not include_root:
            kept = prefer(kept, lambda o: o not in root_owners)
        result[f] = kept
    return result


def plural(n: int, noun: str) -> str:
    return f"{n} {noun}" if n == 1 else f"{n} {noun}s"


def owner_distances(file_owners: dict[str, dict[str, int]]) -> dict[str, int]:
    """Returns each owner's total distance over the files they own."""
    distance: dict[str, int] = collections.defaultdict(int)
    for owners in file_owners.values():
        for owner, dist in owners.items():
            distance[owner] += dist
    return distance


def greedy_cover(
    file_owners: dict[str, dict[str, int]],
) -> tuple[list[tuple[str, list[str]]], list[str]]:
    """Picks owners until every file is covered.

    Returns the picked owners with the files each one covers, plus any files
    that have no owners at all.
    """
    uncovered = set(file_owners)
    picks = []
    while uncovered:
        covers: dict[str, list[str]] = collections.defaultdict(list)
        distance: dict[str, int] = collections.defaultdict(int)
        for f in uncovered:
            for owner, dist in file_owners[f].items():
                covers[owner].append(f)
                distance[owner] += dist
        if not covers:
            break
        owner = min(covers, key=lambda o: (-len(covers[o]), distance[o], o))
        picks.append((owner, sorted(covers[owner])))
        uncovered -= set(covers[owner])
    return picks, sorted(uncovered)


# A group of interchangeable owners (they cover exactly the same files), and
# the files they cover.
OwnerGroup = tuple[list[str], list[str]]


def all_min_covers(
    file_owners: dict[str, dict[str, int]],
    max_steps: int = 200_000,
) -> list[list[OwnerGroup]] | None:
    """Returns every smallest set of owners that covers all ownable files.

    Owners who cover exactly the same files are interchangeable, so they're
    merged into one group. Otherwise a few directories with several owners
    each would multiply into hundreds of near-identical answers. Each answer
    is a list of groups; picking any one owner from each group gives a
    minimal set.

    Finding the minimum is NP-hard, so this gives up and returns None after
    `max_steps` search steps. That only happens for very large changes.
    """
    covers: dict[str, set[str]] = collections.defaultdict(set)
    for f, owners in file_owners.items():
        for owner in owners:
            covers[owner].add(f)
    distance = owner_distances(file_owners)

    group_owners: dict[frozenset[str], list[str]] = collections.defaultdict(
        list
    )
    for owner, owned in covers.items():
        group_owners[frozenset(owned)].append(owner)
    groups = list(group_owners)
    groups_for_file: dict[str, list[int]] = collections.defaultdict(list)
    for i, group in enumerate(groups):
        for f in group:
            groups_for_file[f].append(i)

    # The greedy answer is an upper bound on the minimum size, which prunes
    # most of the search.
    best = len(greedy_cover(file_owners)[0])
    found: set[frozenset[int]] = set()
    largest = max((len(g) for g in groups), default=1)
    steps = 0

    class TooBig(Exception):
        pass

    def search(uncovered: frozenset[str], chosen: frozenset[int]) -> None:
        nonlocal best, steps
        steps += 1
        if steps > max_steps:
            raise TooBig()
        if not uncovered:
            if len(chosen) < best:
                best = len(chosen)
                found.clear()
            found.add(chosen)
            return
        # Each extra group covers at most `largest` files.
        if len(chosen) + -(-len(uncovered) // largest) > best:
            return
        # Branch on the file with the fewest options to keep the tree small.
        f = min(uncovered, key=lambda f: len(groups_for_file[f]))
        for i in groups_for_file[f]:
            search(uncovered - groups[i], chosen | {i})

    ownable = frozenset(f for f, owners in file_owners.items() if owners)
    try:
        search(ownable, frozenset())
    # The recursion depth is bounded by the greedy answer's size, so it only
    # gets too deep for changes that would need hundreds of reviewers.
    except (TooBig, RecursionError):
        return None

    def owner_key(o: str) -> tuple[int, str]:
        return distance[o], o

    results = [
        sorted(
            (sorted(group_owners[groups[i]], key=owner_key), sorted(groups[i]))
            for i in cover
        )
        for cover in found
    ]
    # Show answers with closer owners first.
    results.sort(
        key=lambda cover: (
            sum(distance[owners[0]] for owners, _ in cover),
            cover,
        )
    )
    return results


def pick_reviewers(
    covers: list[list[OwnerGroup]],
    distance: Mapping[str, int],
    rng: random.Random,
) -> list[tuple[str, list[str]]]:
    """Picks one owner from each group of one of the smallest covers.

    Closer owners still win, but ties are broken randomly so the same few
    people (e.g. whoever sorts first alphabetically) don't get every review.
    """

    def closest(items: list[T], dist: Callable[[T], int]) -> T:
        best = min(dist(x) for x in items)
        return rng.choice([x for x in items if dist(x) == best])

    cover = closest(
        covers, lambda c: sum(distance[owners[0]] for owners, _ in c)
    )
    picks = [
        (closest(owners, lambda o: distance[o]), covered)
        for owners, covered in cover
    ]
    return sorted(picks, key=lambda p: (-len(p[1]), p[0]))


def seeded_rng(author: str) -> random.Random:
    # Seeding with the date keeps reruns stable within a day, and the author
    # stops everyone's changes from going to the same people on a given day.
    return random.Random(f"{datetime.date.today().isoformat()} {author}")


def suggest(
    file_owners: dict[str, dict[str, int]], author: str
) -> tuple[list[tuple[str, list[str]]], list[list[OwnerGroup]] | None]:
    """Returns the suggested owners, plus every smallest cover if known."""
    covers = all_min_covers(file_owners)
    if covers is None:
        return greedy_cover(file_owners)[0], None
    rng = seeded_rng(author)
    return pick_reviewers(covers, owner_distances(file_owners), rng), covers


def main() -> None:
    parser = argparse.ArgumentParser(
        prog="fx min-owners",
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "target",
        nargs="?",
        default="HEAD",
        help="git commit/range (default: HEAD), Gerrit CL URL, or shortlink "
        "(e.g. fxr/1234, tqr/1234)",
    )
    parser.add_argument(
        "--branch",
        help="branch whose OWNERS files to use (default: main for local "
        "commits, or the CL's target branch for Gerrit CLs)",
    )
    parser.add_argument(
        "--include-root",
        action="store_true",
        help="consider root OWNERS members for every file, not just as a fallback",
    )
    parser.add_argument(
        "--author",
        help="email that gets implicit approval (default: the commit author or "
        "CL uploader); set this if your git email differs from your Gerrit "
        "account's",
    )
    parser.add_argument(
        "-v",
        "--verbose",
        action="store_true",
        help="list the files each owner covers",
    )
    parser.add_argument(
        "--all",
        action="store_true",
        help="list every smallest set of owners instead of just one",
    )
    args = parser.parse_args()

    try:
        run(args)
    except (
        RuntimeError,
        ValueError,
        urllib.error.URLError,
        subprocess.CalledProcessError,
    ) as e:
        sys.exit(f"Error: {e}")


def run(args: argparse.Namespace) -> None:
    def get_token() -> tuple[str | None, RuntimeError | None]:
        try:
            return luci_auth_token(), None
        except RuntimeError as e:
            return None, e

    change = parse_change_ref(args.target)
    if change is not None:
        token, token_error = get_token()
        host = change.host
        get = gerrit_getter(host, token=token)
        info = fetch_change(get, change)
        project = info.project
        branch = args.branch if args.branch is not None else info.branch
        author = args.author if args.author is not None else info.author
        files = info.files
        is_current = info.is_current
    else:
        files = changed_files(args.target)
        if not files:
            sys.exit("No changed files.")
        host, project = parse_remote_url(git("remote", "get-url", "origin"))
        branch = args.branch if args.branch is not None else "main"
        tip = re.split(r"\.\.\.?", args.target)[-1] or "HEAD"
        author = (
            args.author
            if args.author is not None
            else git("log", "-1", "--format=%ae", tip)
        )
        token, token_error = get_token()
        get = gerrit_getter(host, token=token)
        is_current = False

    if not files:
        sys.exit("No changed files.")
    if any(f == "OWNERS" or f.endswith("/OWNERS") for f in files):
        print(
            f"Warning: owners come from OWNERS files on the '{branch}' "
            "branch, so this change's own OWNERS changes aren't taken into "
            "account.\n",
            file=sys.stderr,
        )

    files_to_fetch = files
    used_change_status = False
    if (
        change is not None
        and is_current
        and args.author is None
        and args.branch is None
    ):
        try:
            approved = fetch_approved_files(get, change.change)
            files_to_fetch = [f for f in files if f not in approved]
            used_change_status = True
        except RuntimeError as e:
            print(
                f"Note: couldn't check code owner status ({e}); "
                "checking all files.\n",
                file=sys.stderr,
            )

    # Written from several threads, which is fine because each email always
    # maps to the same ID.
    account_ids: dict[str, int] = {}
    root_owners: set[str] = set()
    file_owners: dict[str, dict[str, int] | None] = {}
    if files_to_fetch:
        with concurrent.futures.ThreadPoolExecutor(
            max_workers=MAX_WORKERS
        ) as pool:
            results = list(
                pool.map(
                    # pyrefly: ignore[implicit-any-lambda]
                    lambda p: fetch_owners(
                        get, project, branch, p, account_ids
                    ),
                    files_to_fetch + [ROOT_PROBE_PATH],
                )
            )
        *results, root = results
        root_owners = set(root or {})
        file_owners = dict(zip(files_to_fetch, results))

    # When code_owners.status was used, Gerrit already evaluated implicit
    # approvals for the CL, so don't drop remaining files owned by `author`.
    implicit_author = "" if used_change_status else author
    to_cover = owners_to_cover(
        file_owners, root_owners, implicit_author, args.include_root
    )
    # Check everyone who could approve, not just the preferred owners, since
    # root owners become the fallback if all the others are out.
    to_check = {
        o: account_ids[o]
        for f in to_cover
        for o in file_owners[f] or {}
        if o in account_ids
    }
    ooo: set[str] = set()
    if to_check:
        if token is None:
            print(
                f"Note: couldn't check who's out of office: {token_error}\n",
                file=sys.stderr,
            )
        else:
            try:
                ooo = out_of_office(host, to_check, token)
            except RuntimeError as e:
                print(
                    f"Note: couldn't check who's out of office: {e}\n",
                    file=sys.stderr,
                )
    skipped_ooo: list[str] = []
    if ooo:
        before, _ = suggest(to_cover, author)
        to_cover = owners_to_cover(
            file_owners, root_owners, implicit_author, args.include_root, ooo
        )
        listed = {o for owners in to_cover.values() for o in owners}
        skipped_ooo = sorted(
            o for o, _ in before if o in ooo and o not in listed
        )
    picks, covers = suggest(to_cover, author)
    unowned = sorted(f for f, owners in to_cover.items() if not owners)

    skipped = len(files) - len(to_cover)
    if skipped:
        verb = "needs" if skipped == 1 else "need"
        if used_change_status:
            approved_skipped = len(files) - len(files_to_fetch)
            wildcard_skipped = len(files_to_fetch) - len(to_cover)
            if approved_skipped and wildcard_skipped:
                reason = "already approved on the CL or owned by everyone"
            elif approved_skipped:
                reason = "already approved on the CL"
            else:
                reason = "owned by everyone"
        elif author:
            reason = f"owned by {author} or by everyone"
        else:
            reason = "owned by everyone"
        print(f"({plural(skipped, 'file')} {verb} no extra owner: {reason})\n")

    def describe(owner: str) -> str:
        if owner in root_owners:
            owner += " [root]"
        if owner in ooo:
            owner += " [OOO]"
        return owner

    if covers is None:
        print(
            "Note: too many files to find the true minimum, so this list may "
            "have more reviewers than needed.\n",
            file=sys.stderr,
        )
    if covers is not None and args.all:
        if covers[0]:
            print(f"The minimum number of owners is {len(covers[0])}.")
            if len(covers) == 1:
                print("Pick one owner from each group.")
            else:
                print(
                    f"There are {len(covers)} options; pick one owner from "
                    "each group of any option."
                )
        for n, cover in enumerate(covers, 1):
            if not cover:
                continue
            print(f"\nOption {n}:" if len(covers) > 1 else "")
            for owners, covered in cover:
                if len(owners) == 1:
                    print(f"  - {plural(len(covered), 'file')}:")
                else:
                    print(f"  - {plural(len(covered), 'file')}, any one of:")
                for owner in owners:
                    print(f"      {describe(owner)}")
                if args.verbose:
                    print("    Files:")
                    for f in covered:
                        print(f"      {f}")
    else:
        for owner, covered in picks:
            print(f"{describe(owner)}: {plural(len(covered), 'file')}")
            if args.verbose:
                for f in covered:
                    print(f"    {f}")
    if unowned:
        print("\nNo owners found for:")
        for f in unowned:
            print(f"    {f}")
    if skipped_ooo:
        print("\nSkipped because they're out of office:")
        for owner in skipped_ooo:
            print(f"    {owner}")
    if len(picks) > OVERRIDE_SUGGESTION_THRESHOLD:
        print(
            f"\nThat's {plural(len(picks), 'reviewer')}. If this change is "
            "mostly mechanical, consider\nasking for an owners override "
            "instead. See:\n"
            f"    {OWNERS_OVERRIDE_DOCS}"
        )


if __name__ == "__main__":
    main()
