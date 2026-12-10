# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import atexit
import json
from concurrent.futures import ThreadPoolExecutor

import fuchsia_controller_internal
from fuchsia_controller_internal import (
    FcTransportStatus,
    ZxStatus,
    _block_forever,
)

__all__ = [
    "FcTransportStatus",
    "ZxStatus",
    "Handle",
    "Channel",
    "Event",
    "Socket",
    "Context",
    "IsolateDir",
    "BaseHandle",
    "_block_forever",
]

from abc import ABC, abstractmethod
from collections.abc import Buffer
from typing import Any, Callable, Self, TypeVar

_T = TypeVar("_T")

# This is a placeholder to unblock the main thread from receiving signals in
# lieu of a more thoroughly implemented async story for the fuchsia-controller
# ABI.
EXECUTOR = ThreadPoolExecutor(max_workers=1)


def _shutdown_executor() -> None:
    EXECUTOR.shutdown(wait=True, cancel_futures=True)


atexit.register(_shutdown_executor)


def _run_in_executor(func: Callable[..., _T], *args: Any, **kwargs: Any) -> _T:
    future = EXECUTOR.submit(func, *args, **kwargs)
    try:
        return future.result()
    except BaseException:
        future.cancel()
        raise


def connect_handle_notifier() -> int:
    return fuchsia_controller_internal.connect_handle_notifier()


class BaseHandle(ABC):
    @abstractmethod
    def as_int(self) -> int:
        """Returns the underlying handle as an integer."""

    @abstractmethod
    def koid(self) -> int:
        """Returns the underlying kernel object ID."""

    @abstractmethod
    def take(self) -> int:
        """Takes the underlying fidl handle, setting it internally to zero.

        This invalidates the underlying channel. Used for sending a handle
        through FIDL function calls.
        """

    @abstractmethod
    def close(self) -> None:
        """Releases the underlying handle."""


class Handle(BaseHandle):
    """Fuchsia controller FIDL handle.

    This is used to bootstrap processes for FIDL interactions.
    """

    _handle: fuchsia_controller_internal.InternalHandle | None

    def __init__(
        self, handle: int | Self | fuchsia_controller_internal.InternalHandle
    ):
        if isinstance(handle, int):
            self._handle = fuchsia_controller_internal.handle_from_int(handle)
        elif isinstance(handle, Handle):
            self._handle = fuchsia_controller_internal.handle_from_int(
                handle.take()
            )
        else:
            self._handle = handle

    def as_int(self) -> int:
        if self._handle is None:
            raise ValueError("Handle is already closed")
        return fuchsia_controller_internal.handle_as_int(self._handle)

    def koid(self) -> int:
        if self._handle is None:
            raise ValueError("Handle is already closed")
        return _run_in_executor(
            fuchsia_controller_internal.handle_koid, self._handle
        )

    def take(self) -> int:
        if self._handle is None:
            raise ValueError("Handle is already closed")
        return fuchsia_controller_internal.handle_take(self._handle)

    def close(self) -> None:
        self._handle = None


class Socket(BaseHandle):
    """Fuchsia controller Zircon socket. This can be read from and written to.

    Can be constructed from a Handle object, but keep in mind that this will mark
    the caller's handle invalid, leaving this socket to be the only owner of the underlying
    handle.
    """

    _socket: fuchsia_controller_internal.InternalHandle | None

    def __init__(
        self, handle: int | Handle | fuchsia_controller_internal.InternalHandle
    ):
        if isinstance(handle, int):
            self._socket = fuchsia_controller_internal.socket_from_int(handle)
        elif isinstance(handle, Handle):
            self._socket = fuchsia_controller_internal.socket_from_int(
                handle.take()
            )
        else:
            self._socket = handle

    def _require_socket(self) -> fuchsia_controller_internal.InternalHandle:
        if (sock := self._socket) is None:
            raise ValueError("Socket is already closed")
        return sock

    def write(self, buffer: Buffer) -> None:
        """Writes data to the socket.

        Blocks on the FDomain socket write in a worker thread when an asyncio
        event loop is running. Snapshots the underlying handle before
        submitting the write so a concurrent `close()` from another thread
        raises `ValueError` instead of passing `None` into the C extension;
        note that an in-flight write keeps its handle alive until the write
        completes.

        Args:
            buffer: The buffer to write to the socket.
                    Will write all data to the socket at once.

        Raises:
            TypeError: If `buffer` is not a valid buffer object.
            ValueError: If this `Socket` has already been closed.
            FcTransportStatus: If writing to the remote socket fails.
        """
        sock = self._require_socket()
        _run_in_executor(fuchsia_controller_internal.socket_write, sock, buffer)

    def read(self) -> bytes:
        """Reads data from the socket."""
        sock = self._require_socket()
        return fuchsia_controller_internal.socket_read(sock)

    def as_int(self) -> int:
        sock = self._require_socket()
        return fuchsia_controller_internal.socket_as_int(sock)

    def take(self) -> int:
        sock = self._require_socket()
        return fuchsia_controller_internal.socket_take(sock)

    def koid(self) -> int:
        sock = self._require_socket()
        return _run_in_executor(fuchsia_controller_internal.socket_koid, sock)

    def close(self) -> None:
        self._socket = None


class IsolateDir:
    """Fuchsia controller Isolate Directory.

    Represents an Isolate Directory path to be used with `Context.isolated()`.
    This object cleans up the Isolate Directory (if it exists) once it goes out
    of scope.
    """

    def __init__(self, dir: str | None = None) -> None:
        self._handle = fuchsia_controller_internal.isolate_dir_create(dir)

    def directory(self) -> str:
        """Returns a string representing this object's directory.

        The IsolateDir will create it upon initialization.
        """
        return fuchsia_controller_internal.isolate_dir_get_path(self._handle)


def _serialize_context_config(
    config: dict[str, Any] | None, target: str | None
) -> str | None:
    """Validates `config` and `target` and serializes runtime config to JSON."""
    if config is not None and not isinstance(config, dict):
        raise TypeError(
            f"`config` must be a dict or None, got {type(config).__name__}"
        )
    if target is not None:
        if not isinstance(target, str):
            raise TypeError(
                f"`target` must be a str or None, got {type(target).__name__}"
            )
        if config is not None:
            maybe_target = None
            if "target.default" in config:
                maybe_target = config["target.default"]
            if maybe_target is None and "target" in config:
                if isinstance(config["target"], dict):
                    if "default" in config["target"]:
                        maybe_target = config["target"]["default"]
                else:
                    maybe_target = config["target"]
            if maybe_target is not None:
                raise RuntimeError(
                    f"Context `target` parameter set to '{target}', but "
                    f"config also contains 'target' / 'target.default' value set to '{maybe_target}'. You must only specify one"
                )
        config = {
            k: v for k, v in (config or {}).items() if k != "target.default"
        } | {"target.default": target}
    return json.dumps(config, allow_nan=False) if config is not None else None


class Context:
    """Fuchsia controller context.

    This is the necessary object for interacting with a Fuchsia device.
    """

    _handle: fuchsia_controller_internal.InternalHandle | None
    _directory: IsolateDir | None

    def __init__(
        self,
        config: dict[str, Any] | None = None,
        *,
        target: str | None = None,
    ) -> None:
        """Creates a context in ffx strict mode, as `ffx --strict` does.

        The context uses only `config`, with no isolate directory, and resolves
        target names and serial numbers (`id:<serial>`) from the target
        registry instead of discovering them. `ssh.controlmaster.mode` defaults
        to `"none"` unless explicitly set in `config` (matching isolated mode
        and avoiding stale shared ControlMaster sockets across link outages).
        Environment variable expansions and disallowed built-in macros (e.g.
        `$HOME`, `$CACHE`) in `config` values are rejected. In strict mode,
        only `$SHARED_DATA` expands (when `shared_data` is set in `config`);
        `$BUILD_DIR` and `$FIND_WORKSPACE_ROOT` pass validation without error
        but evaluate as unset (`None`).

        For non-strict contexts, use `Context.isolated` (backed by an
        `IsolateDir`) or `Context.detect` (auto-detecting the ambient ffx
        environment). Call `close()` when finished to release the underlying
        handle promptly.

        Args:
            config: Optional ffx configuration as a dictionary of dotted keys
                and/or nested dictionaries. Must set `shared_data` or
                `target.registered_targets` when connecting to a symbolic target
                (nodename or `id:<serial>`). Must set a non-empty `ssh.priv` at
                construction time when connecting to an IP address target, and
                at connection time for *any* SSH-backed target (including a
                symbolic target resolved from the registry to an IP address).
                Values must be finite, JSON-serializable objects. Must not also
                specify `target` / `target.default` if `target` is provided.
            target: Optional keyword-only target specifier to connect to. If
                `None`, uses `target.default` from `config`, or creates a
                local/testing context with no connected target if unset.
                Passing `""` also creates a local/testing context.

        Raises:
            TypeError: `config` is not a dict or `None`, `config` contains
                non-JSON-serializable values, or `target` is not a `str` or
                `None`.
            ValueError: `config` contains `NaN`, `Infinity`, or circular
                references.
            RuntimeError: `config` is missing required settings, contains
                invalid or conflicting values, uses disallowed variable
                expansions, or specifies a target when `target` is also given.
            FcTransportStatus: Transport-layer context initialization error.
            KeyboardInterrupt: Context initialization was interrupted.
        """
        config_json = _serialize_context_config(config, target)
        self._create(config_json, None, strict=True)

    @classmethod
    def isolated(
        cls,
        config: dict[str, Any] | None = None,
        *,
        isolate_dir: IsolateDir | None = None,
        target: str | None = None,
    ) -> Self:
        """Creates a non-strict context rooted in an `IsolateDir`.

        Unlike strict mode, an isolated context resolves targets using discovery
        and expands built-in directory macros (`$CACHE`, `$DATA`, `$CONFIG`,
        `$RUNTIME`, `$SHARED_DATA`) rooted under `isolate_dir`. Note that
        process environment variables (e.g. `$FUCHSIA_SSH_KEY`, `$HOME` when
        set) still come from the host environment, and ancestor `fuchsia_env`
        config domains still supply both default overrides and build-level
        configuration (`ConfigLevel::Build`, loaded without sanitization from
        the domain's `build_config_path`). This method creates a cache
        directory inside `isolate_dir` and may open a log file there.

        Args:
            config: Optional ffx configuration as a dictionary of dotted keys
                and/or nested dictionaries. Values must be finite,
                JSON-serializable objects. Must not also specify `target` /
                `target.default` if `target` is provided.
            isolate_dir: Optional keyword-only isolate directory to use. If
                `None`, a new temporary `IsolateDir` is created on disk and
                cleaned up when `close()` is called or the context is
                garbage-collected.
            target: Optional keyword-only target specifier to connect to. If
                `None`, uses `target.default` from `config` or falls back to
                `$FUCHSIA_DEVICE_ADDR` / `$FUCHSIA_NODENAME`; if those are also
                unset, creates a local/testing context with no connected target.
                Passing `""` forces a local/testing context without consulting
                environment variables.

        Returns:
            A new isolated `Context` holding a reference to `isolate_dir`. Call
            `close()` when finished to release the underlying handle and
            `IsolateDir` reference promptly.

        Raises:
            TypeError: `config` is not a dict or `None`, `config` contains
                non-JSON-serializable values, `target` is not a `str` or
                `None`, or `isolate_dir` is not an `IsolateDir` or `None`.
            ValueError: `config` contains `NaN`, `Infinity`, or circular
                references.
            OSError: Creating the default temporary `IsolateDir` fails.
            RuntimeError: `config` contains invalid or conflicting values, or
                specifies a target when `target` is also given.
            FcTransportStatus: Transport-layer context initialization error.
            KeyboardInterrupt: Context initialization was interrupted.
        """
        if isolate_dir is not None and not isinstance(isolate_dir, IsolateDir):
            raise TypeError(
                f"`isolate_dir` must be an IsolateDir or None, got {type(isolate_dir).__name__}"
            )
        config_json = _serialize_context_config(config, target)
        if isolate_dir is None:
            isolate_dir = IsolateDir()
        context = cls.__new__(cls)
        context._create(config_json, isolate_dir, strict=False)
        return context

    @classmethod
    def detect(
        cls,
        config: dict[str, Any] | None = None,
        *,
        target: str | None = None,
    ) -> Self:
        """Creates a non-strict context by auto-detecting the ffx environment.

        Searches upward from the current working directory for `fuchsia_env`
        config domains or in-tree `.fx-root` / `.fx-build-dir` files and loads
        ambient user/build/global ffx configuration and process environment
        variables, matching how `ffx` runs without `--strict` or
        `--isolate-dir`.

        Security & side effects: This call may create missing ambient config,
        cache, and log directories under the user's XDG/home paths. Build config
        (`<build_dir>/ffx-config.json` in-tree, or a `fuchsia_env` domain's
        `build_config_path`) is loaded without sanitization and can override any
        key, including `sdk.root`, `sdk.overrides`, `log.dir`, `ssh.priv`, and
        `ssh.auth-sock`. In addition, when target connections use discovery with
        `connectivity.usb_driver_autostart` enabled (the default), `ffx` may
        launch `ffx usb-driver --background` using `$FFX_BIN` or the detected
        build directory binary. Pass
        `config={"connectivity.usb_driver_autostart": False}` to disable
        autostart, and avoid `Context.detect()` from untrusted working
        directories or in hermetic CI/test environments (prefer strict
        `Context()` there).

        Args:
            config: Optional ffx configuration overrides as a dictionary of
                dotted keys and/or nested dictionaries. Values must be finite,
                JSON-serializable objects. Must not also specify `target` /
                `target.default` if `target` is provided.
            target: Optional keyword-only target specifier to connect to. If
                `None`, checks runtime `config` (`target.default`) and then the
                default `$FUCHSIA_DEVICE_ADDR` / `$FUCHSIA_NODENAME` environment
                variables; stateful `target.default` entries in user
                (`.ffx_user_config.json`), build, or global config files are
                *not* consulted. Passing `""` forces a local/testing context
                with no connected target.

        Returns:
            A new auto-detected `Context`. Call `close()` when finished to
            release the underlying handle promptly.

        Raises:
            TypeError: `config` is not a dict or `None`, `config` contains
                non-JSON-serializable values, or `target` is not a `str` or
                `None`.
            ValueError: `config` contains `NaN`, `Infinity`, or circular
                references.
            RuntimeError: `config` contains invalid or conflicting values, the
                ambient environment fails to initialize, or `config` specifies a
                target when `target` is also given.
            FcTransportStatus: Transport-layer context initialization error.
            KeyboardInterrupt: Context initialization was interrupted.
        """
        config_json = _serialize_context_config(config, target)
        context = cls.__new__(cls)
        context._create(config_json, None, strict=False)
        return context

    def _create(
        self,
        config_json: str | None,
        isolate_dir: IsolateDir | None,
        strict: bool,
    ) -> None:
        self._handle = fuchsia_controller_internal.context_create(
            config_json,
            isolate_dir.directory() if isolate_dir is not None else None,
            strict,
        )
        self._directory = isolate_dir

    def target_wait(self, timeout: int, offline: bool = False) -> None:
        """Waits for the target to be ready.

        Args:
            timeout: The timeout in seconds. Zero is interpreted as an infinite
                     timeout.

        Raises:
            RuntimeError if target is not ready within the timeout.
        """
        if self._handle is None:
            raise ValueError("Context is already closed")
        _run_in_executor(
            fuchsia_controller_internal.context_target_wait,
            self._handle,
            timeout,
            offline,
        )

    def config_get_string(self, key: str) -> str | None:
        """Looks up a string from the context's config environment.

        This is the same config that ffx uses. For a default (strict) context,
        only the explicit config passed to `Context` (plus ffx defaults without
        environment-variable expansion; only `$SHARED_DATA` expands when
        `shared_data` is set in `config`, while `$BUILD_DIR` and
        `$FIND_WORKSPACE_ROOT` pass validation as unset) is consulted. For
        `Context.isolated`, the config is derived from the `IsolateDir`. For
        `Context.detect`, the config is autodetected using the same mechanism as
        ffx.

        Returns:
            The string value iff the key points to an existing value in the
            config, and said value can be converted into a string.
            Otherwise None is returned.
        """
        if self._handle is None:
            raise ValueError("Context is already closed")
        return fuchsia_controller_internal.context_config_get_string(
            self._handle, key
        )

    def connect_device_proxy(
        self, moniker: str, capability_name: str
    ) -> Channel:
        """Connects to a device proxy.

        Args:
            moniker: The component moniker to connect to
            capability_name: The capability to connect to

        Returns:
            A FIDL client for the device proxy.
        """
        if self._handle is None:
            raise ValueError("Context is already closed")
        return Channel(
            _run_in_executor(
                fuchsia_controller_internal.context_connect_device_proxy,
                self._handle,
                moniker,
                capability_name,
            )
        )

    def connect_remote_control_proxy(self) -> Channel:
        """Connects to the remote control proxy.

        Returns:
            A FIDL client for the remote control proxy.
        """
        if self._handle is None:
            raise ValueError("Context is already closed")
        return Channel(
            _run_in_executor(
                fuchsia_controller_internal.context_connect_remote_control_proxy,
                self._handle,
            )
        )

    def channel_create(self) -> tuple[Channel, Channel]:
        """Method for creating a pair of channels.

        The returned channels are connected bidirectionally.

        Returns:
            A tuple of two Channel objects.
        """
        if self._handle is None:
            raise ValueError("Context is already closed")
        left, right = _run_in_executor(
            fuchsia_controller_internal.channel_create,
            self._handle,
        )
        return (Channel(left), Channel(right))

    def event_create_pair(self) -> tuple[Event, Event]:
        """Method for creating a pair of events.

        The returned event objects are connected bidirectionally.

        Returns:
            A tuple of two event objects.
        """
        if self._handle is None:
            raise ValueError("Context is already closed")
        left, right = _run_in_executor(
            fuchsia_controller_internal.event_create_pair, self._handle
        )
        return (Event(left), Event(right))

    def event_create(self) -> Event:
        """Method for creating a single event.

        Returns:
            A single event object.
        """
        if self._handle is None:
            raise ValueError("Context is already closed")
        return Event(
            _run_in_executor(
                fuchsia_controller_internal.event_create, self._handle
            )
        )

    def socket_create(
        self, options: int | None = None
    ) -> tuple[Socket, Socket]:
        """Method for creating a pair of sockets.

        The returned sockets are connected bidirectionally.

        Returns:
            A tuple of two Socket objects.
        """
        if options is None:
            options = 0
        if self._handle is None:
            raise ValueError("Context is already closed")
        left, right = _run_in_executor(
            fuchsia_controller_internal.socket_create, self._handle, options
        )
        return (Socket(left), Socket(right))

    def close(self) -> None:
        """Releases the underlying handle and any owned isolate directory reference."""
        # Release `_handle` before `_directory` so the Rust `EnvContext` (and
        # any log file handle opened inside the isolate directory) is dropped
        # before `IsolateDir` cleans up the directory on disk.
        self._handle = None
        self._directory = None


class Channel(BaseHandle):
    """Fuchsia controller FIDL channel. This can be read from and written to.

    Can be constructed from a Handle object, but keep in mind that this will
    mark the caller's handle invalid, leaving this channel to be the only owner
    of the underlying handle.
    """

    _channel: fuchsia_controller_internal.InternalHandle | None

    def __init__(
        self, handle: int | Handle | fuchsia_controller_internal.InternalHandle
    ):
        if isinstance(handle, int):
            self._channel = fuchsia_controller_internal.channel_from_int(handle)
        elif isinstance(handle, Handle):
            self._channel = fuchsia_controller_internal.channel_from_int(
                handle.take()
            )
        else:
            self._channel = handle

    def write(
        self,
        encoded_fidl_message: tuple[
            Buffer, list[tuple[int, int, int, int, int]]
        ],
    ) -> None:
        """Writes data to the channel.

        Args:
            encoded_fidl_message: An encoded FIDL message. This message is a
                                  tuple where the first element is a list of bytes. The second
                                  element is a list of tuples in the structure of a
                                  `zx_handle_disposition_t`, e.g. operation, handle, type, rights,
                                  and result. See `//zircon/system/public/zircon/types.h`.

        Raises:
            TypeError: If data is not the correct type.
        """
        if self._channel is None:
            raise ValueError("Channel is already closed")

        # TODO(https://fxbug.dev/346628306): Each handle disposition must be encoded because the
        # fuchsia_controller_internal C extension performs a memcpy into each actual
        # zx_handle_disposition_t. We should consider creating a HandleDisposition type or changing
        # the tuple type to tuple[c_uint32, c_uint32, c_uint32, c_uint32, c_int32] to ensure the
        # caller passes correctly sized 4 byte integers.
        encoded_handle_dispositions = b"".join(
            [
                x.to_bytes(4, byteorder="little")
                for handle_desc in encoded_fidl_message[1]
                for x in handle_desc
            ]
        )
        return _run_in_executor(
            fuchsia_controller_internal.channel_write,
            self._channel,
            encoded_fidl_message[0],
            encoded_handle_dispositions,
        )

    def read(self) -> tuple[bytes, list[Handle]]:
        """Reads data from the channel."""
        if self._channel is None:
            raise ValueError("Channel is already closed")
        retval = fuchsia_controller_internal.channel_read(self._channel)
        # Convert internal Handle objects to Python Handle objects
        return (retval[0], [Handle(x) for x in retval[1]])

    def as_int(self) -> int:
        if self._channel is None:
            raise ValueError("Channel is already closed")
        return fuchsia_controller_internal.channel_as_int(self._channel)

    def koid(self) -> int:
        if self._channel is None:
            raise ValueError("Channel is already closed")
        return _run_in_executor(
            fuchsia_controller_internal.channel_koid, self._channel
        )

    def take(self) -> int:
        if self._channel is None:
            raise ValueError("Channel is already closed")
        return fuchsia_controller_internal.channel_take(self._channel)

    def close(self) -> None:
        self._channel = None

    def close_with_epitaph(self, epitaph: int) -> None:
        """Sends an epitaph to the channel before closing it."""
        # Header txid: 0u32
        msg = bytearray(b"\x00\x00\x00\x00")
        # Header at-rest flag 1. (use FIDLv2)
        msg.extend(bytes(b"\x02"))
        # Header at-rest flag 2: 0.
        msg.extend(bytes(b"\x00"))
        # Header dynamic flags: none.
        msg.extend(bytes(b"\x00"))
        # Header magic no: 1.
        msg.extend(bytes(b"\x01"))
        # Epitaph ordinal: 64bytes of 1's.
        msg.extend(bytes(b"\xff\xff\xff\xff\xff\xff\xff\xff"))
        if epitaph < 0:
            # If negative do two's complement.
            epitaph = epitaph + (1 << 32)
        epitaph_bytes = epitaph.to_bytes(4, byteorder="little")
        # Encode u32.
        msg.extend(epitaph_bytes)
        msg.extend(bytes(b"\x00\x00\x00\x00"))
        self.write((msg, []))
        self.close()


class Event(BaseHandle):
    """
    Fuchsia controller zx Event object. This can signalled.

    Can be constructed from a Handle object, but keep in mind that this will mark
    the caller's handle invalid, leaving this channel to be the only owner of
    the underlying handle.
    """

    _event: fuchsia_controller_internal.InternalHandle | None

    def __init__(
        self, handle: int | Handle | fuchsia_controller_internal.InternalHandle
    ):
        if isinstance(handle, int):
            self._event = fuchsia_controller_internal.event_from_int(handle)
        elif isinstance(handle, Handle):
            self._event = fuchsia_controller_internal.handle_from_int(
                handle.take()
            )
        else:
            self._event = handle

    def signal_peer(self, clear_mask: int, set_mask: int) -> None:
        """Attempts to signal a peer on the other side of this event."""
        if self._event is None:
            raise ValueError("Event is already closed")
        _run_in_executor(
            fuchsia_controller_internal.event_signal_peer,
            self._event,
            clear_mask,
            set_mask,
        )

    def as_int(self) -> int:
        if self._event is None:
            raise ValueError("Event is already closed")
        return fuchsia_controller_internal.event_as_int(self._event)

    def koid(self) -> int:
        if self._event is None:
            raise ValueError("Event is already closed")
        return _run_in_executor(
            fuchsia_controller_internal.event_koid, self._event
        )

    def take(self) -> int:
        if self._event is None:
            raise ValueError("Event is already closed")
        return fuchsia_controller_internal.event_take(self._event)

    def close(self) -> None:
        self._event = None
