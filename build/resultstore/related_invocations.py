#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""ResultStore related invocations, hierarchy, and BES telemetry links."""

import dataclasses
import uuid
from collections.abc import Mapping, Sequence
from typing import Self

# Internal environment variables for related invocations and hierarchy propagation.
_ENV_PARENT_BUILD_ID = "RESULTSTORE_PARENT_BUILD_ID"
_ENV_PARENT_BUILD_LINK = "RESULTSTORE_PARENT_BUILD_LINK"
_ENV_SIBLING_BUILDS_LINK = "RESULTSTORE_SIBLING_BUILDS_LINK"

# Internal environment variables for parent action lineage propagation.
# Callers should interact via ParentLineage rather than using these directly.
_ENV_PARENT_ACTION_ID = "RESULTSTORE_PARENT_ACTION_ID"
_ENV_PARENT_ACTION_IDS_FILE = "RESULTSTORE_PARENT_ACTION_IDS_FILE"

# Set by main_build.py (or inherited from developer environment).
# LINT.IfChange(fx_build_uuid)
ENV_FX_BUILD_UUID = "FX_BUILD_UUID"
# LINT.ThenChange(//build/scripts/main_build.py:fx_build_uuid)

# Propagated in infra environments (LUCI/Buildbucket) to tag ResultStore/BES uploads.
ENV_BUILDBUCKET_ID = "BUILDBUCKET_ID"

# Propagated in infra environments (LUCI/Buildbucket) to identify the builder.
_ENV_BUILDBUCKET_BUILDER = "BUILDBUCKET_BUILDER"

# Exported by RsProfile in main_build.py or inherited from rs_profile configuration.
# Directly influences the rsproxy daemon to format ResultStore web links.
ENV_RESULTS_URL = "RS_results_url"

# Build Event Service (BES) metadata key constants.
_KEY_FX_BUILD_UUID = "FX_BUILD_UUID"
_KEY_BUILDBUCKET_ID = "BUILDBUCKET_ID"
_KEY_BUILDBUCKET_BUILDER = "BUILDBUCKET_BUILDER"
_KEY_PARENT_BUILD_ID = "PARENT_BUILD_ID"
_KEY_PARENT_BUILD_LINK = "PARENT_BUILD_LINK"
_KEY_SIBLING_BUILDS_LINK = "SIBLING_BUILDS_LINK"
_KEY_SUB_BUILDS_LINK = "SUB_BUILDS_LINK"


def _bbid_link(bbid: str) -> str:
    """Formats the web URL for a Buildbucket ID (handling LED builds vs standard infra builds)."""
    if "/led/" in bbid:
        if not bbid.endswith("/+/build.proto"):
            return f"http://go/lucibuild/{bbid}/+/build.proto"
        return f"http://go/lucibuild/{bbid}"
    return f"http://go/bbid/{bbid}"


def _parent_build_link(results_url: str, parent_build_id: str) -> str:
    """Formats the direct web URL to a parent build in ResultStore."""
    return f"{results_url}/{parent_build_id}"


def _sub_builds_query_link(results_url: str, invocation_id: str) -> str:
    """Formats the query web URL that searches for sub-builds of this invocation."""
    return f"{results_url}/?q={_KEY_PARENT_BUILD_ID}:{invocation_id}"


@dataclasses.dataclass(frozen=True)
class ParentLineage:
    """Encapsulates parent invocation and parent action ancestry for tool delegation.

    Whereas InvocationLinkage models the resolved ResultStore UI navigation links
    and BES metadata for an invocation, ParentLineage models the runtime causal
    provenance linking a child invocation back to the delegating parent action(s)
    that triggered it.

    Buildminder and proxy daemons (besproxy, rsproxy) consume this lineage via
    CLI flags (--parent_invocation_id, --parent_action_id, --parent_action_ids_file)
    to stamp InvocationAttributes.lineage on the JobStatus wire protocol. This allows
    Buildminder to fold delegating parent wrapper actions (such as Ninja actions
    requesting delayed Bazel batches or IDK sub-ninja builds) into the root-cause
    sub-build failure.

    Attributes:
        parent_invocation_id: The UUID of the enclosing parent build invocation.
        parent_action_id: A single parent action output path (e.g. stamp file)
            that triggered this child invocation (1:1 relationship).
        parent_action_ids_file: Path to a file listing parent action output paths
            when a batch of parent actions triggers a single child invocation (N:1).
    """

    parent_invocation_id: str | None = None
    parent_action_id: str | None = None
    parent_action_ids_file: str | None = None

    @classmethod
    def from_environ(cls, env: Mapping[str, str]) -> Self:
        """Extracts lineage from environment variables."""
        return cls(
            parent_invocation_id=env.get(_ENV_PARENT_BUILD_ID) or None,
            parent_action_id=env.get(_ENV_PARENT_ACTION_ID) or None,
            parent_action_ids_file=env.get(_ENV_PARENT_ACTION_IDS_FILE) or None,
        )

    def to_proxy_cli_options(self) -> Sequence[str]:
        """Formats proxy CLI options for rsproxy or besproxy."""
        flag_values = (
            ("--parent_invocation_id", self.parent_invocation_id),
            ("--parent_action_id", self.parent_action_id),
            ("--parent_action_ids_file", self.parent_action_ids_file),
        )
        return tuple(f"{flag}={value}" for flag, value in flag_values if value)

    def to_environ(self, clear_unset_actions: bool = False) -> dict[str, str]:
        """Encodes lineage into environment variables for child processes.

        Args:
            clear_unset_actions: When True, sets unset parent action variables
                to empty strings so overlaying onto an existing environment
                clears stale inherited values.
        """
        env: dict[str, str] = {}
        if self.parent_invocation_id:
            env[_ENV_PARENT_BUILD_ID] = self.parent_invocation_id
        if self.parent_action_id:
            env[_ENV_PARENT_ACTION_ID] = self.parent_action_id
        elif clear_unset_actions:
            env[_ENV_PARENT_ACTION_ID] = ""
        if self.parent_action_ids_file:
            env[_ENV_PARENT_ACTION_IDS_FILE] = self.parent_action_ids_file
        elif clear_unset_actions:
            env[_ENV_PARENT_ACTION_IDS_FILE] = ""
        return env


def sanitize_child_environ(
    env: Mapping[str, str],
    child_invocation_id: str | None = None,
) -> dict[str, str]:
    """Returns a sanitized child environment with parent action lineage cleared.

    Args:
        env: The parent or ambient environment mapping.
        child_invocation_id: If non-empty, sets RESULTSTORE_PARENT_BUILD_ID
            to this ID so grandchildren see the child invocation as their parent,
            and updates RESULTSTORE_PARENT_BUILD_LINK and RESULTSTORE_SIBLING_BUILDS_LINK
            if a ResultStore URL is configured (or removes them if stale).

    Returns:
        A new environment dictionary with action variables removed and parent ID updated.
    """
    child_env = dict(env)
    if child_invocation_id:
        parent_changed = (
            child_env.get(_ENV_PARENT_BUILD_ID) != child_invocation_id
        )
        child_env[_ENV_PARENT_BUILD_ID] = child_invocation_id
        results_url = child_env.get(ENV_RESULTS_URL, "").rstrip("/")
        if results_url:
            child_env[_ENV_PARENT_BUILD_LINK] = _parent_build_link(
                results_url, child_invocation_id
            )
            child_env[_ENV_SIBLING_BUILDS_LINK] = _sub_builds_query_link(
                results_url, child_invocation_id
            )
        elif parent_changed:
            child_env.pop(_ENV_PARENT_BUILD_LINK, None)
            child_env.pop(_ENV_SIBLING_BUILDS_LINK, None)
    child_env.pop(_ENV_PARENT_ACTION_ID, None)
    child_env.pop(_ENV_PARENT_ACTION_IDS_FILE, None)
    return child_env


@dataclasses.dataclass(frozen=True)
class InvocationLinkage:
    """The resolved telemetry identity, child environment, and BES metadata for an invocation.

    Whereas ParentLineage tracks causal parent-action provenance for failure folding,
    InvocationLinkage represents the telemetry and navigation state produced by resolve()
    to link this invocation into the ResultStore web UI hierarchy and search index.

    Attributes:
        invocation_id: The canonical UUID established for this invocation.
        child_env: Environment variables prepared for child processes (such as
            RESULTSTORE_PARENT_BUILD_ID, RESULTSTORE_PARENT_BUILD_LINK, and
            RESULTSTORE_SIBLING_BUILDS_LINK) to propagate the web hierarchy downward.
        metadata: Key-value pairs uploaded to the Cloud ResultStore / BES backend
            (via --bes_metadata or --build_metadata) to enable query links, parent
            hyperlinks, and sibling build exploration in the ResultStore UI.
    """

    invocation_id: str
    child_env: dict[str, str]
    metadata: dict[str, str]


def resolve(
    env: Mapping[str, str],
    results_url: str = "",
    invocation_id: str | None = None,
) -> InvocationLinkage:
    """Resolves ResultStore invocation hierarchy, child environment, and BES metadata.

    This function is idempotent and sub-process safe: when passed a child environment
    generated by a parent invocation (containing RESULTSTORE_PARENT_BUILD_ID and
    RESULTSTORE_PARENT_BUILD_LINK), it correctly preserves the explicit hierarchy.
    """
    fx_build_uuid = env.get(ENV_FX_BUILD_UUID)
    bbid = env.get(ENV_BUILDBUCKET_ID)
    parent_id = env.get(_ENV_PARENT_BUILD_ID)

    if invocation_id:
        resolved_id = invocation_id
    elif not parent_id and fx_build_uuid:
        # Top-level fx build: use FX_BUILD_UUID as the primary invocation id.
        resolved_id = fx_build_uuid
    else:
        resolved_id = str(uuid.uuid4())

    if not parent_id and bbid:
        # Top-level infra build: buildbucket is the parent ID
        parent_id = bbid

    effective_results_url = (
        results_url or env.get(ENV_RESULTS_URL, "")
    ).rstrip("/")

    explicit_parent_link = env.get(_ENV_PARENT_BUILD_LINK)
    sibling_builds_link = env.get(_ENV_SIBLING_BUILDS_LINK)

    # Compute sibling builds query link if not explicitly provided in the environment
    if not sibling_builds_link and effective_results_url:
        if bbid:
            sibling_builds_link = (
                f"{effective_results_url}/?q={_KEY_BUILDBUCKET_ID}:{bbid}"
            )
        elif fx_build_uuid:
            sibling_builds_link = f"{effective_results_url}/?q={_KEY_FX_BUILD_UUID}:{fx_build_uuid}"

    # Compute parent link
    parent_link: str | None = None
    if explicit_parent_link:
        parent_link = explicit_parent_link
    elif bbid and (not parent_id or parent_id == bbid):
        parent_link = _bbid_link(bbid)
    elif parent_id and effective_results_url:
        parent_link = _parent_build_link(effective_results_url, parent_id)

    # Compute sub-builds query link
    sub_builds_link: str | None = None
    if effective_results_url:
        sub_builds_link = _sub_builds_query_link(
            effective_results_url, resolved_id
        )

    # Construct child environment
    child_env: dict[str, str] = {
        _ENV_PARENT_BUILD_ID: resolved_id,
    }
    if effective_results_url:
        child_env[ENV_RESULTS_URL] = effective_results_url
        child_env[_ENV_PARENT_BUILD_LINK] = _parent_build_link(
            effective_results_url, resolved_id
        )
    if sub_builds_link:
        child_env[_ENV_SIBLING_BUILDS_LINK] = sub_builds_link

    if _ENV_PARENT_ACTION_ID in env:
        child_env[_ENV_PARENT_ACTION_ID] = ""
    if _ENV_PARENT_ACTION_IDS_FILE in env:
        child_env[_ENV_PARENT_ACTION_IDS_FILE] = ""

    # Construct metadata
    metadata: dict[str, str] = {}
    if fx_build_uuid:
        metadata[_KEY_FX_BUILD_UUID] = fx_build_uuid
    if bbid:
        metadata[_KEY_BUILDBUCKET_ID] = bbid
    bb_builder = env.get(_ENV_BUILDBUCKET_BUILDER)
    if bb_builder:
        metadata[_KEY_BUILDBUCKET_BUILDER] = bb_builder
    if parent_id:
        metadata[_KEY_PARENT_BUILD_ID] = parent_id
    if parent_link:
        metadata[_KEY_PARENT_BUILD_LINK] = parent_link
    if sibling_builds_link:
        metadata[_KEY_SIBLING_BUILDS_LINK] = sibling_builds_link
    if sub_builds_link:
        metadata[_KEY_SUB_BUILDS_LINK] = sub_builds_link

    return InvocationLinkage(
        invocation_id=resolved_id,
        child_env=child_env,
        metadata=metadata,
    )
