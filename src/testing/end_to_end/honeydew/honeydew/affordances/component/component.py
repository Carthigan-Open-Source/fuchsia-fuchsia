# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Component affordance implementation using FFX."""

import json
import logging
import tempfile
from pathlib import Path

from honeydew.affordances import affordance
from honeydew.affordances.component import errors as component_errors
from honeydew.affordances.component import types as component_types
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx as ffx_transport
from honeydew.transports.ffx import types as ffx_types

_LOGGER: logging.Logger = logging.getLogger(__name__)


class Component(affordance.Affordance):
    """Component affordance implementation using FFX."""

    def __init__(
        self,
        device_name: str,
        ffx: ffx_transport.FFX,
    ) -> None:
        self._device_name: str = device_name
        self._ffx: ffx_transport.FFX = ffx
        self.verify_supported()

    def verify_supported(self) -> None:
        """Verifies that Component affordance is supported by the Fuchsia device.

        Universal support: `ffx component` is supported on all Fuchsia devices.
        """

    def find_capability_monikers(self, capability: str) -> tuple[str, ...]:
        """Returns component monikers declaring or self-exposing `capability`.

        Args:
            capability: FIDL protocol or service capability name.

        Returns:
            Ordered, deduplicated component monikers providing `capability`, or
            `()` if missing or malformed.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: In case of FFX command timeout.
            ComponentError: If `ffx component capability` fails.
        """
        try:
            output = self._ffx.run(
                cmd=["component", "capability", capability],
                machine=ffx_types.MachineFormat.JSON,
            )
        except ffx_errors.FfxCommandError as err:
            raise component_errors.ComponentError(
                f"Failed to query capability '{capability}' on {self._device_name}: {err}"
            ) from err

        if not output.strip():
            _LOGGER.debug(
                "Empty capability JSON output for '%s' on %s",
                capability,
                self._device_name,
            )
            return ()

        try:
            entries = json.loads(output)
        except json.JSONDecodeError as err:
            _LOGGER.debug(
                "Invalid capability JSON output for '%s' on %s: %s",
                capability,
                self._device_name,
                err,
            )
            return ()

        if not isinstance(entries, list):
            _LOGGER.debug(
                "Expected list JSON from capability query for '%s' on %s, got %s",
                capability,
                self._device_name,
                type(entries).__name__,
            )
            return ()

        # Sample `ffx --machine json component capability` output (RouteSegment):
        # [
        #   {"type": "declare_by", "moniker": "bootstrap/boot-drivers:charger",
        #    "capability": "fuchsia.hardware.power.charger.Service"},
        #   {"type": "expose_by", "moniker": "bootstrap/boot-drivers:charger",
        #    "capability": "fuchsia.hardware.power.charger.Service",
        #    "source": "self", "target": "parent"},
        #   {"type": "offer_by", "moniker": "bootstrap/boot-drivers", ...},
        #   {"type": "use_by", "moniker": "core/power", ...}
        # ]
        monikers: list[str] = []
        for entry in entries:
            if (
                not isinstance(entry, dict)
                or entry.get("capability") != capability
            ):
                continue
            entry_type = entry.get("type")
            is_provider = entry_type == "declare_by" or (
                entry_type == "expose_by"
                and entry.get("source") == "self"
                and entry.get("target") == "parent"
            )
            moniker = entry.get("moniker")
            if (
                is_provider
                and isinstance(moniker, str)
                and moniker.strip()
                and moniker not in monikers
            ):
                monikers.append(moniker)
        return tuple(monikers)

    def read_file(
        self,
        moniker: str,
        remote_path: str,
        dirtype: component_types.NamespaceDir = component_types.NamespaceDir.IN,
    ) -> str:
        """Reads a text file from a component's namespace via `ffx component copy`.

        Args:
            moniker: Target component moniker.
            remote_path: Absolute path inside the component's namespace.
            dirtype: Component namespace directory type.

        Returns:
            Decoded UTF-8 contents of the copied file.

        Raises:
            DeviceNotConnectedError: If FFX fails to reach target.
            FfxTimeoutError: In case of FFX command timeout.
            ComponentError: If copying or reading the file fails.
        """
        if not moniker.strip():
            raise component_errors.ComponentError(
                "Component moniker must be non-empty."
            )

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "copied"
            remote_spec = f"{moniker}::{dirtype.value}::{remote_path}"
            try:
                # `ffx component copy` writes raw bytes without a JSON envelope.
                self._ffx.run(
                    cmd=[
                        "component",
                        "copy",
                        remote_spec,
                        str(dest),
                    ],
                    machine=ffx_types.MachineFormat.RAW,
                )
                # `ffx component copy` exits 0 without creating `dest` when the remote
                # path is a directory or other non-file entry.
                if not dest.is_file():
                    raise component_errors.ComponentError(
                        f"Copied path is not a regular file: {remote_spec}"
                    )
                return dest.read_text(encoding="utf-8")
            except (
                ffx_errors.FfxCommandError,
                OSError,
                UnicodeDecodeError,
            ) as err:
                raise component_errors.ComponentError(
                    f"Failed to read '{remote_spec}' on {self._device_name}: {err}"
                ) from err
