# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Per-run `targets.json` registry lifecycle for E2E `fx test` runs.

Populates a per-run target registry via `ffx target registry set` and keeps
target addresses current in the background via `ffx target registry watch`,
so E2E tests using strict `ffx` can resolve targets via
`FUCHSIA_TEST_FFX_REGISTERED_TARGETS`.
"""

import asyncio
import codecs
import contextlib
import ipaddress
import json
import os
import tempfile
from collections.abc import Mapping, Sequence
from typing import Any, Self

import async_utils.command as command
import environment
import event
import execution

_SET_TIMEOUT_SECONDS = 30.0
_WATCH_STARTUP_TIMEOUT_SECONDS = 30.0
_WATCH_STOP_TIMEOUT_SECONDS = 15.0


class TargetRegistryError(Exception):
    """Raised when setting up the per-run E2E target registry fails."""


def _check_aborted(abort_signal: asyncio.Event | None) -> None:
    if abort_signal is not None and abort_signal.is_set():
        raise TargetRegistryError("Target registry setup aborted.")


def _ffx_config_args(overrides: Mapping[str, str | None]) -> list[str]:
    """Build `-c` config override args for `ffx`, JSON-encoding `,` or `=`."""
    args: list[str] = []
    for key, value in overrides.items():
        if not value:
            continue
        if "," not in value and "=" not in value:
            encoded = f"{key}={value}"
        else:
            nested: Any = value
            for part in reversed(key.split(".")):
                nested = {part: nested}
            encoded = json.dumps(nested, separators=(",", ":"))
        args.extend(["-c", encoded])
    return args


def _json_error_from_object(obj: object) -> str | None:
    if not isinstance(obj, dict):
        return None
    if obj.get("type") in ("user", "unexpected", "config", "io_error"):
        if isinstance(msg := obj.get("message"), str) and msg.strip():
            return msg.strip()
    return None


def _is_address_query(value: str) -> bool:
    """Return whether `value` parses as a transport address that `registry watch` rejects."""
    if value.lower().startswith(("usb:", "vsock:", "uart:")):
        return True
    host = value
    if host.startswith("["):
        bracket = host.find("]")
        if bracket == -1:
            return False
        host = host[1:bracket]
    elif host.count(":") == 1:
        host, port = host.rsplit(":", 1)
        if not port.isdigit():
            return False
    host = host.split("%", 1)[0]
    try:
        ipaddress.ip_address(host)
        return True
    except ValueError:
        return False


def _format_command_failure_detail(output: command.CommandOutput | None) -> str:
    if output is None:
        return "command failed to execute"
    parts: list[str] = []
    if output.was_timeout:
        parts.append("command timed out")
    stderr = output.stderr.strip()
    if stderr:
        parts.append(stderr)
    json_err: str | None = None
    if stdout := output.stdout.strip():
        for line in stdout.splitlines():
            with contextlib.suppress(json.JSONDecodeError):
                if (
                    json_err := _json_error_from_object(json.loads(line))
                ) is not None:
                    break
        detail = json_err or stdout
        if detail not in parts:
            parts.append(detail)
    if not output.was_timeout and not stderr and json_err is None:
        parts.insert(0, f"exit code {output.return_code}")
    return "; ".join(parts)


def _extract_watch_queries(stdout: str) -> tuple[str, ...]:
    """Derive deduplicated symbolic watch queries from `registry set` JSON stdout."""
    try:
        raw_targets = json.loads(stdout)["targets"]
    except (json.JSONDecodeError, KeyError, TypeError) as e:
        raise TargetRegistryError(
            f"`ffx target registry set` returned invalid JSON output: {e}"
        ) from e
    if not isinstance(raw_targets, list) or not raw_targets:
        raise TargetRegistryError(
            "`ffx target registry set` output contains no registered targets."
        )

    watch_queries: list[str] = []
    for item in raw_targets:
        if not isinstance(item, dict):
            raise TargetRegistryError(
                "`ffx target registry set` output contains a non-object target entry."
            )
        if isinstance(raw_id := item.get("id"), str) and raw_id.strip():
            watch_queries.append(f"id:{raw_id.strip()}")
        elif (
            isinstance(raw_name := item.get("nodename"), str)
            and (name := raw_name.strip())
            and not _is_address_query(name)
        ):
            watch_queries.append(name)
    return tuple(dict.fromkeys(watch_queries))


async def _stop_watch_task(
    watch_task: asyncio.Task[command.CommandOutput | None],
    stop_event: asyncio.Event,
    *,
    recorder: event.EventRecorder | None,
) -> None:
    """Terminate and reap the background `registry watch` task cleanly."""
    stop_event.set()
    try:
        await asyncio.wait_for(watch_task, timeout=_WATCH_STOP_TIMEOUT_SECONDS)
    except (TimeoutError, asyncio.CancelledError) as e:
        if isinstance(e, TimeoutError) and recorder is not None:
            recorder.emit_warning_message(
                "Timed out waiting for target registry watcher to stop, cancelling task"
            )
        if not watch_task.done():
            watch_task.cancel()
            with contextlib.suppress(asyncio.CancelledError, Exception):
                await watch_task
        if isinstance(e, asyncio.CancelledError):
            current_task = asyncio.current_task()
            if current_task is not None and current_task.cancelling() > 0:
                raise
    except Exception as e:
        if recorder is not None:
            recorder.emit_warning_message(
                f"Failed to stop target registry watcher cleanly: {e}"
            )


async def _start_watch_process(
    watch_cmd: Sequence[str],
    *,
    recorder: event.EventRecorder | None,
    abort_signal: asyncio.Event | None,
    startup_timeout: float,
) -> tuple[asyncio.Task[command.CommandOutput | None], asyncio.Event]:
    """Start `ffx target registry watch` and wait for its initial `watching` line."""
    stop_event = asyncio.Event()
    startup_future: asyncio.Future[
        None
    ] = asyncio.get_running_loop().create_future()
    stdout_decoder = codecs.getincrementaldecoder("utf-8")("replace")
    stdout_buffer = ""

    def fail_startup(message: str) -> None:
        stop_event.set()
        if not startup_future.done():
            startup_future.set_exception(TargetRegistryError(message))

    def handle_startup_line(raw_line: str) -> None:
        line = raw_line.strip()
        if not line or startup_future.done():
            return
        try:
            payload = json.loads(line)
        except json.JSONDecodeError as e:
            fail_startup(
                "`ffx target registry watch` emitted invalid JSON before "
                f"starting: {e} (line: {line!r})"
            )
            return
        if isinstance(payload, dict) and isinstance(
            payload.get("watching"), dict
        ):
            startup_future.set_result(None)
        elif (json_err := _json_error_from_object(payload)) is not None:
            fail_startup(
                f"`ffx target registry watch` failed during startup: {json_err}"
            )
        else:
            fail_startup(
                "`ffx target registry watch` did not emit expected "
                f'`{{"watching": ...}}` startup event (got: {line!r})'
            )

    def on_watch_event(current_event: command.CommandEvent) -> None:
        nonlocal stdout_buffer
        if startup_future.done():
            return
        is_term = isinstance(current_event, command.TerminationEvent)
        if isinstance(current_event, command.StdoutEvent):
            stdout_buffer += stdout_decoder.decode(
                current_event.text, final=False
            )
        elif is_term:
            stdout_buffer += stdout_decoder.decode(b"", final=True)
        else:
            return
        while "\n" in stdout_buffer and not startup_future.done():
            line, stdout_buffer = stdout_buffer.split("\n", 1)
            handle_startup_line(line)
        if is_term and stdout_buffer.strip() and not startup_future.done():
            handle_startup_line(stdout_buffer)
            stdout_buffer = ""

    async def watch_runner() -> command.CommandOutput | None:
        try:
            output = await execution.run_command(
                *watch_cmd,
                recorder=recorder,
                abort_signal=stop_event,
                quiet_mode=True,
                on_event=on_watch_event,
            )
        except Exception as e:
            fail_startup(
                f"`ffx target registry watch` failed during startup: {e}"
            )
            raise
        if not startup_future.done():
            detail = _format_command_failure_detail(output)
            fail_startup(
                f"`ffx target registry watch` exited before starting: {detail}"
            )
        elif (
            not startup_future.cancelled()
            and startup_future.exception() is None
            and not stop_event.is_set()
            and recorder is not None
        ):
            detail = _format_command_failure_detail(output)
            recorder.emit_warning_message(
                f"`ffx target registry watch` exited unexpectedly: {detail}"
            )
        return output

    watch_task = asyncio.create_task(watch_runner())
    try:
        abort_waiter = (
            asyncio.create_task(abort_signal.wait())
            if abort_signal is not None
            else None
        )
        wait_set: set[asyncio.Future[Any]] = {startup_future}
        if abort_waiter is not None:
            wait_set.add(abort_waiter)
        try:
            done, _ = await asyncio.wait(
                wait_set,
                timeout=startup_timeout,
                return_when=asyncio.FIRST_COMPLETED,
            )
        finally:
            if abort_waiter is not None:
                abort_waiter.cancel()
                with contextlib.suppress(asyncio.CancelledError):
                    await abort_waiter

        _check_aborted(abort_signal)
        if not done:
            raise TargetRegistryError(
                f"Timed out after {startup_timeout:g}s waiting for "
                '`ffx target registry watch` to emit `{"watching": ...}`.'
            )
        startup_future.result()
        return watch_task, stop_event
    except BaseException:
        if not startup_future.done():
            startup_future.cancel()
        elif not startup_future.cancelled():
            startup_future.exception()
        await _stop_watch_task(watch_task, stop_event, recorder=recorder)
        raise


class TargetRegistry:
    """Manages a per-run `targets.json` registry and background `registry watch` process."""

    def __init__(
        self,
        *,
        temp_dir: tempfile.TemporaryDirectory[str],
        path: str,
        watch_task: asyncio.Task[command.CommandOutput | None] | None = None,
        stop_event: asyncio.Event | None = None,
        recorder: event.EventRecorder | None = None,
    ) -> None:
        self._temp_dir: tempfile.TemporaryDirectory[str] | None = temp_dir
        self._path = path
        self._watch_task: asyncio.Task[
            command.CommandOutput | None
        ] | None = watch_task
        self._stop_event = stop_event
        self._recorder = recorder
        self._stop_lock = asyncio.Lock()

    @property
    def path(self) -> str:
        """Path to the per-run `targets.json` registry file."""
        return self._path

    async def stop(self) -> None:
        """Stop the background watcher, reap its process, and clean up the temp directory."""
        async with self._stop_lock:
            watch_task, self._watch_task = self._watch_task, None
            try:
                if watch_task is not None and self._stop_event is not None:
                    await _stop_watch_task(
                        watch_task, self._stop_event, recorder=self._recorder
                    )
            finally:
                temp_dir, self._temp_dir = self._temp_dir, None
                if temp_dir is not None:
                    try:
                        temp_dir.cleanup()
                    except OSError as e:
                        if self._recorder is not None:
                            self._recorder.emit_warning_message(
                                f"Failed to clean up target registry directory at {temp_dir.name}: {e}"
                            )

    @classmethod
    async def start(
        cls,
        exec_env: environment.ExecutionEnvironment,
        *,
        recorder: event.EventRecorder | None = None,
        single_target_query: str | None = None,
        multi_device: bool = False,
        emu_instance_dir: str | None = None,
        gce_instance_dir: str | None = None,
        abort_signal: asyncio.Event | None = None,
        watch_startup_timeout: float = _WATCH_STARTUP_TIMEOUT_SECONDS,
    ) -> Self:
        """Populate a per-run `targets.json` and start `ffx target registry watch`."""
        _check_aborted(abort_signal)
        if multi_device:
            set_args: tuple[str, ...] = ("--all",)
        elif single_target_query and single_target_query.strip():
            set_args = ("--", single_target_query.strip())
        else:
            raise TargetRegistryError(
                "No target selected for E2E target registry."
            )

        group_id = (
            recorder.emit_event_group(
                "Setting up target registry", hide_children=True
            )
            if recorder is not None
            else None
        )
        group_error: str | None = None
        temp_dir: tempfile.TemporaryDirectory[str] | None = None

        try:
            temp_dir = tempfile.TemporaryDirectory(
                prefix="fxtest-target-registry-"
            )
            targets_path = os.path.join(temp_dir.name, "targets.json")
            base_cmd = exec_env.fx_cmd_line(
                "ffx",
                "--machine",
                "json",
                *_ffx_config_args(
                    {
                        "target.registered_targets": targets_path,
                        "connectivity.usb_socket_path": exec_env.usb_socket_path,
                        "emu.instance_dir": emu_instance_dir,
                        "gce.instance_dir": gce_instance_dir,
                    }
                ),
                "target",
                "registry",
            )
            set_output = await execution.run_command(
                *base_cmd,
                "set",
                *set_args,
                recorder=recorder,
                parent=group_id,
                timeout=_SET_TIMEOUT_SECONDS,
                abort_signal=abort_signal,
                quiet_mode=True,
            )
            _check_aborted(abort_signal)
            if (
                set_output is None
                or set_output.was_timeout
                or set_output.return_code != 0
            ):
                detail = _format_command_failure_detail(set_output)
                raise TargetRegistryError(
                    f"`ffx target registry set` failed: {detail}"
                )

            watch_queries = _extract_watch_queries(set_output.stdout)
            watch_task: asyncio.Task[command.CommandOutput | None] | None = None
            stop_event: asyncio.Event | None = None
            if watch_queries:
                watch_task, stop_event = await _start_watch_process(
                    (*base_cmd, "watch", "--", *watch_queries),
                    recorder=recorder,
                    abort_signal=abort_signal,
                    startup_timeout=watch_startup_timeout,
                )
            return cls(
                temp_dir=temp_dir,
                path=targets_path,
                watch_task=watch_task,
                stop_event=stop_event,
                recorder=recorder,
            )
        except BaseException as e:
            group_error = str(e) or type(e).__name__
            if temp_dir is not None:
                with contextlib.suppress(OSError):
                    temp_dir.cleanup()
            raise
        finally:
            if recorder is not None and group_id is not None:
                recorder.emit_end(error=group_error, id=group_id)
