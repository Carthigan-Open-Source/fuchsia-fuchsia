#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Drop-in Ninja wrapper that injects ResultStore/BES telemetry."""

import argparse
import os
import sys
from collections.abc import Mapping, Sequence
from pathlib import Path

from build.resultstore import related_invocations as rel_inv
from build.resultstore import rs_profile, rsclient

_SCRIPT_DIR = Path(__file__).resolve().parent
_FUCHSIA_DIR = _SCRIPT_DIR.parent.parent


def resolve_results_url(
    fuchsia_dir: Path, environ: Mapping[str, str]
) -> str | None:
    """Resolves the ResultStore web base URL, falling back to active profile if needed.

    Note: RS_results_url directly influences rsproxy and sub-builds to format
    links to uploaded build events.

    Args:
        fuchsia_dir: Root path of the Fuchsia checkout used to load the active
            `RsProfile` when `RS_results_url` is absent from `environ`.
        environ: Environment mapping to inspect for `RS_results_url` and profile
            overrides.

    Returns:
        The resolved ResultStore base web URL string (possibly empty for
        headless profiles), or `None` if `RS_results_url` is unset and no
        active `RsProfile` exists on disk.

    Raises:
        ValueError: If an active profile or `FX_BUILD_RS_PROFILE` override is
            invalid or malformed.
        OSError: If an active profile file cannot be read.
    """
    if rel_inv.ENV_RESULTS_URL in environ:
        return environ[rel_inv.ENV_RESULTS_URL]
    profile = rs_profile.load_if_present(fuchsia_dir, environ)
    return profile.results_url if profile is not None else None


def prepare_ninja_invocation(
    wrapper: str,
    ninja_bin: str,
    ninja_args: Sequence[str],
    environ: Mapping[str, str],
    fuchsia_dir: Path | None = None,
) -> tuple[list[str], dict[str, str]]:
    """Constructs the command line and environment for the wrapped Ninja execution.

    Args:
        wrapper: Path to the rs-ninja.sh wrapper script.
        ninja_bin: Path to the real prebuilt ninja binary.
        ninja_args: Command-line arguments to forward to Ninja.
        environ: Current environment mapping to inspect for ResultStore context.
        fuchsia_dir: Optional root Fuchsia checkout path used to resolve active profile
            configuration when RS_results_url is absent from environ.

    Returns:
        A tuple of (full_cmd, child_env):
            - full_cmd: Complete argv list [wrapper, ninja_bin, *bes_metadata_args, *ninja_args]
              to pass to execvpe.
            - child_env: Environment mapping augmented with ResultStore parent/sibling
              linkages and NINJA_BUILD_ID for sub-build propagation.
    """
    # RS_results_url directly influences rsproxy and sub-builds to link related invocations.
    child_env = dict(environ)
    results_url = (
        resolve_results_url(fuchsia_dir, environ) if fuchsia_dir else None
    )
    if results_url is not None:
        child_env[rel_inv.ENV_RESULTS_URL] = results_url
    elif (
        rsclient.ENV_RSPROXY_FIFO in environ
        and rel_inv.ENV_RESULTS_URL not in child_env
    ):
        raise RuntimeError(
            "Unable to determine ResultStore URL from environment "
            f"({rel_inv.ENV_RESULTS_URL}) or active profile while "
            f"{rsclient.ENV_RSPROXY_FIFO} is active."
        )

    linkage = rel_inv.resolve(child_env)
    child_env.update(linkage.child_env)
    child_env["NINJA_BUILD_ID"] = linkage.invocation_id

    bes_metadata_args = [
        f"--bes_metadata={k}={v}" for k, v in sorted(linkage.metadata.items())
    ]
    full_cmd = [wrapper, ninja_bin] + bes_metadata_args + list(ninja_args)
    return full_cmd, child_env


def main(argv: Sequence[str], env: Mapping[str, str]) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__,
        add_help=False,  # Pass -h / --help through to ninja
    )
    parser.add_argument(
        "--wrapper", required=True, help="Path to rs-ninja.sh wrapper."
    )
    parser.add_argument(
        "--ninja-bin", required=True, help="Path to prebuilt ninja binary."
    )
    parser.add_argument(
        "command",
        nargs=argparse.REMAINDER,
        help="Remaining ninja command arguments to execute.",
    )

    args = parser.parse_args(argv)
    ninja_args = list(args.command)
    if ninja_args and ninja_args[0] == "--":
        ninja_args = ninja_args[1:]

    try:
        full_cmd, child_env = prepare_ninja_invocation(
            wrapper=args.wrapper,
            ninja_bin=args.ninja_bin,
            ninja_args=ninja_args,
            environ=env,
            fuchsia_dir=_FUCHSIA_DIR,
        )
    except (RuntimeError, ValueError, OSError) as e:
        sys.stderr.write(f"Error: {e}\n")
        return 1

    os.execvpe(full_cmd[0], full_cmd, child_env)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
