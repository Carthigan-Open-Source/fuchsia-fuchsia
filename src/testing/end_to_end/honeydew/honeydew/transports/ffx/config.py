# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Provides methods to configure FFX."""

import atexit
import json
import logging
import os
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from honeydew import errors

_FFX_BINARY: str = "ffx"

_LOGGER: logging.Logger = logging.getLogger(__name__)


class FfxConfigError(errors.HoneydewError):
    """Raised by FfxConfig class."""


def set_nested_config(d: dict[str, Any], key_path: str, value: Any) -> None:
    """Sets a dotted key path in a nested FFX configuration dictionary.

    If `value` is a dict, its entries are recursively merged into `d` without
    aliasing caller-owned dicts.

    Args:
        d: Target nested configuration dictionary to update in place.
        key_path: Non-empty dotted key path (e.g., `"ssh.controlmaster.mode"`).
        value: JSON-serializable configuration value.

    Raises:
        ValueError: If `key_path` is empty, contains empty segments, or
            conflicts with an existing non-dict value along the path.
    """
    keys = key_path.split(".")
    if any(not k for k in keys):
        raise ValueError(f"Invalid FFX config key path: {key_path!r}")

    cur = d
    for k in keys[:-1]:
        if k not in cur:
            cur[k] = {}
        elif not isinstance(cur[k], dict):
            raise ValueError(
                f"Conflicting FFX config path {key_path!r}: "
                f"{k!r} is already set to a non-dict value"
            )
        cur = cur[k]

    last_key = keys[-1]
    if isinstance(value, dict):
        if not isinstance(cur.get(last_key), dict):
            cur[last_key] = {}
        for sub_k, sub_v in value.items():
            set_nested_config(cur[last_key], sub_k, sub_v)
    else:
        cur[last_key] = value


@dataclass(frozen=True)
class FfxConfigData:
    """Dataclass that holds FFX config information.

    Args:
        binary_path: absolute path to the FFX binary.
        logs_dir: Directory that will be passed to `--config log.dir`
            arg of FFX
        logs_level: logs level that will be passed to `--config log.level`
            arg of FFX
        enable_mdns: Whether or not mdns need to be enabled. This will be
            passed to `--config discovery.mdns.enabled` arg of FFX
        subtools_search_path: A path of where ffx should
            look for plugins.
        proxy_timeout_secs: Proxy timeout in secs.
        ssh_keepalive_timeout: SSH keep-alive timeout in secs.
        enable_usb: Whether to use FFX's USB protocol to communicate
            with targets if available.
        usb_socket_path: Path to socket used to communicate with the USB
            protocol driver.
        usb_driver_autostart: Whether to start the USB protocol driver if it
            isn't running.
        ssh_private_keys: List of SSH private keys for connection.
        ssh_public_keys: List of SSH public keys for connection.
        ssh_auth_sock: Path to SSH authentication socket for connection.
        identities_only: Whether to strictly use explicit identity files.
        shared_data: Directory for data shared among FFX invocations.
    """

    binary_path: str
    logs_dir: str
    logs_level: str | None
    subtools_search_path: str | None
    proxy_timeout_secs: int | None
    ssh_keepalive_timeout: int | None
    enable_usb: bool
    usb_socket_path: str | None
    usb_driver_autostart: bool
    ssh_private_keys: list[str] | None
    ssh_public_keys: list[str] | None
    ssh_auth_sock: str | None = None
    identities_only: bool | None = None
    shared_data: str | None = None

    def __str__(self) -> str:
        return (
            f"binary_path={self.binary_path}, "
            f"logs_dir={self.logs_dir}, "
            f"logs_level={self.logs_level}, "
            f"subtools_search_path={self.subtools_search_path}, "
            f"proxy_timeout_secs={self.proxy_timeout_secs}, "
            f"ssh_keepalive_timeout={self.ssh_keepalive_timeout}, "
            f"enable_usb={self.enable_usb}, "
            f"usb_socket_path={self.usb_socket_path}, "
            f"usb_driver_autostart={self.usb_driver_autostart}, "
            f"ssh_private_keys={self.ssh_private_keys}, "
            f"ssh_public_keys={self.ssh_public_keys}, "
            f"ssh_auth_sock={self.ssh_auth_sock}, "
            f"identities_only={self.identities_only}, "
            f"shared_data={self.shared_data}, "
        )

    def get_config_dict(self) -> dict[str, Any]:
        """Returns the hierarchical FFX configuration dictionary.

        Returns:
            Nested configuration dictionary suitable for `ffx --strict -c`
            and `fuchsia_controller.Context`.
        """

        config_dict: dict[str, Any] = {}

        # Map of hierarchical ffx config key to value.
        # Values can be None, which will be ignored.
        configs_to_set: dict[str, Any] = {
            "log.dir": self.logs_dir,
            "log.level": self.logs_level,
            "shared_data": self.shared_data,
            "ffx.subtool-search-paths": (
                [self.subtools_search_path]
                if self.subtools_search_path is not None
                else None
            ),
            "proxy.timeout_secs": self.proxy_timeout_secs,
            "ssh.keepalive_timeout": self.ssh_keepalive_timeout,
            "connectivity.enable_usb": self.enable_usb,
            "connectivity.usb_driver_autostart": self.usb_driver_autostart,
            "connectivity.usb_socket_path": self.usb_socket_path,
            "ssh.priv": self.ssh_private_keys,
            "ssh.pub": self.ssh_public_keys,
            "ssh.auth-sock": self.ssh_auth_sock,
            "ssh.identities-only": self.identities_only,
        }

        for key_path, value in configs_to_set.items():
            if value is not None:
                set_nested_config(config_dict, key_path, value)

        return config_dict

    def get_config_args(self) -> list[str]:
        """Returns the FFX command arguments to set the configuration.

        Returns:
            List of FFX command arguments.
        """
        return ["-c", json.dumps(self.get_config_dict())]


class FfxConfig:
    """Provides methods to configure FFX."""

    def __init__(self) -> None:
        self._setup_done: bool = False

    def setup(
        self,
        binary_path: str | None,
        logs_dir: str,
        logs_level: str | None,
        enable_mdns: bool,  # pylint: disable=unused-argument
        enable_usb: bool,
        subtools_search_path: str | None = None,
        proxy_timeout_secs: int | None = None,
        ssh_keepalive_timeout: int | None = None,
        usb_socket_path: str | None = None,
        usb_driver_autostart: bool = True,
        ssh_private_keys: list[str] | None = None,
        ssh_public_keys: list[str] | None = None,
        ssh_auth_sock: str | None = None,
        identities_only: bool | None = None,
        shared_data: str | None = None,
    ) -> None:
        """Sets up configuration need to be used while running FFX command.

        Args:
            binary_path: absolute path to the FFX binary.
            logs_dir: Directory that will be passed to `--config log.dir`
                arg of FFX
            logs_level: logs level that will be passed to `--config log.level`
                arg of FFX
            enable_mdns: Whether or not mdns need to be enabled. This will be
                passed to `--config discovery.mdns.enabled` arg of FFX
            enable_usb: Whether to use FFX's USB protocol to communicate.
            subtools_search_path: A path of where ffx should look for plugins.
                Default value is None which means, it will not update
                proxy_timeout_secs
            proxy_timeout_secs: Proxy timeout in secs. Default value is None
                which means, it will not update proxy_timeout_secs
            ssh_keepalive_timeout: SSH keep-alive timeout in secs.
                Default value is None which means, it will not update
                ssh_keepalive_timeout.
            usb_socket_path: Path to socket used to communicate with the USB
                protocol driver.
            usb_driver_autostart: Whether to start the USB protocol driver if it
                isn't running.
            ssh_private_keys: Explicit list of SSH private keys from the environment to
                provide to FFX. If left empty, setup will search the os.environ for fallback
                keys instead of relying on the strict-mode suppressed default ffx configurations.
            ssh_public_keys: Explicit list of SSH public keys. If left empty, setup will
                fallback to .pub extension of private keys if they exist.
            ssh_auth_sock: Path to SSH authentication socket for connection.
            identities_only: Whether to strictly use explicit identity files.
                If None, checks IDENTITIES_ONLY or SSH_IDENTITIES_ONLY environment variable.
            shared_data: Directory for data shared among FFX invocations.
                If None, checks FUCHSIA_FFX_SHARED_DATA, then ambient FFX shared data
                directory, and finally falls back to logs_dir.

        Raises:
            FfxConfigError: If setup has already been called once.
        """
        if self._setup_done:
            raise FfxConfigError("setup has already been called once.")

        # Ensure clean up occurs upon normal program termination.
        atexit.register(self._atexit_callback)

        self._ffx_binary: str = binary_path if binary_path else _FFX_BINARY
        self._logs_dir: str = logs_dir
        self._logs_level: str | None = logs_level
        self._subtools_search_path: str | None = subtools_search_path
        self._proxy_timeout_secs: int | None = proxy_timeout_secs
        self._ssh_keepalive_timeout: int | None = ssh_keepalive_timeout
        self._enable_usb: bool = enable_usb
        self._usb_socket_path: str | None = usb_socket_path
        self._usb_driver_autostart: bool = usb_driver_autostart

        self._shared_data: str = self._resolve_shared_data(
            shared_data, logs_dir
        )

        self._ssh_auth_sock: str | None = (
            ssh_auth_sock
            if ssh_auth_sock is not None
            else os.environ.get("SSH_AUTH_SOCK")
        )
        if identities_only is None:
            env_val = (
                os.environ.get("IDENTITIES_ONLY")
                or os.environ.get("SSH_IDENTITIES_ONLY")
                or os.environ.get("FUCHSIA_SSH_IDENTITIES_ONLY")
            )
            if env_val is not None:
                identities_only = env_val.lower() in (
                    "1",
                    "true",
                    "yes",
                    "y",
                )
        self._identities_only: bool | None = identities_only

        # Use explicitly provided keys or fallback to os.environ keys
        priv_keys: list[str] = (
            list(ssh_private_keys) if ssh_private_keys else []
        )
        env_ssh_key = os.environ.get("FUCHSIA_SSH_KEY")
        if env_ssh_key and env_ssh_key not in priv_keys:
            priv_keys.append(env_ssh_key)

        if not priv_keys:
            default_priv = os.path.expanduser("~/.ssh/fuchsia_ed25519")
            if os.path.exists(default_priv):
                priv_keys.append(default_priv)

        pub_keys: list[str] = list(ssh_public_keys) if ssh_public_keys else []
        if not pub_keys:
            for key in priv_keys:
                pub_key = f"{key}.pub"
                if os.path.exists(pub_key):
                    pub_keys.append(pub_key)
                else:
                    _LOGGER.warning(
                        "Public key '%s' not found for private key '%s'",
                        pub_key,
                        key,
                    )

        env_auth_keys = os.environ.get("FUCHSIA_AUTHORIZED_KEYS")
        if env_auth_keys and env_auth_keys not in pub_keys:
            pub_keys.append(env_auth_keys)

        if not pub_keys:
            default_pub = os.path.expanduser("~/.ssh/fuchsia_authorized_keys")
            if os.path.exists(default_pub):
                pub_keys.append(default_pub)

        # Set these to the resolved lists (which may be empty, e.g., []).
        # An empty list overrides the ffx defaults that contain variable mappings (e.g., $HOME),
        # preventing ffx strict mode from failing on variable expansions.
        self._ssh_private_keys: list[str] | None = priv_keys
        self._ssh_public_keys: list[str] | None = pub_keys

        self._setup_done = True

    def _resolve_shared_data(
        self, shared_data: str | None, logs_dir: str
    ) -> str:
        """Resolves the shared_data directory and ensures it exists."""
        resolved_shared_data: str | None = (
            shared_data
            if shared_data
            else os.environ.get("FUCHSIA_FFX_SHARED_DATA") or None
        )
        if not resolved_shared_data:
            state_home = os.environ.get("XDG_STATE_HOME") or os.path.expanduser(
                "~/.local/share"
            )
            default_shared = os.path.join(
                state_home, "Fuchsia", "ffx", "shared"
            )
            if os.path.exists(default_shared):
                resolved_shared_data = default_shared
            else:
                resolved_shared_data = logs_dir

        try:
            Path(resolved_shared_data).mkdir(parents=True, exist_ok=True)
        except OSError as e:
            _LOGGER.error(
                "Failed to create shared_data directory %s: %s",
                resolved_shared_data,
                e,
            )
            raise

        return resolved_shared_data

    def close(self) -> None:
        """Clean up method.

        Raises:
            FfxConfigError: When called before calling `FfxConfig.setup`
        """
        if self._setup_done is False:
            raise FfxConfigError("close called before calling setup.")

        self._setup_done = False

    def get_config(self) -> FfxConfigData:
        """Returns the FFX configuration information that has been set.

        Returns:
            FfxConfigData

        Raises:
            FfxConfigError: When called before `FfxConfig.setup` or after `FfxConfig.close`.
        """
        if self._setup_done is False:
            raise FfxConfigError("get_config called before calling setup.")

        return FfxConfigData(
            binary_path=self._ffx_binary,
            logs_dir=self._logs_dir,
            logs_level=self._logs_level,
            subtools_search_path=self._subtools_search_path,
            proxy_timeout_secs=self._proxy_timeout_secs,
            ssh_keepalive_timeout=self._ssh_keepalive_timeout,
            enable_usb=self._enable_usb,
            usb_socket_path=self._usb_socket_path,
            usb_driver_autostart=self._usb_driver_autostart,
            ssh_private_keys=self._ssh_private_keys,
            ssh_public_keys=self._ssh_public_keys,
            ssh_auth_sock=self._ssh_auth_sock,
            identities_only=self._identities_only,
            shared_data=self._shared_data,
        )

    def _atexit_callback(self) -> None:
        try:
            self.close()
        except FfxConfigError:
            pass
