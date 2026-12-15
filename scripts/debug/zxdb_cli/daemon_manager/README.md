# DaemonManager

`DaemonManager` is a client-side library that spawns, connects to, and manages
the lifecycle of background `zxdb-daemon` processes.

## Core Features

- **Subprocess Lifecycle Management**: Spawns `zxdb-daemon` using a
  platform-specific command-line wrapper (`FxCmd`).
- **Startup Synchronization**: Waits for daemon readiness via a per-invocation
  named FIFO (`--ready-fifo`) inside a mode-0700 temporary directory under the
  runtime base directory, guarding against premature crashes and startup
  timeouts even when `fx` wrappers close inherited file descriptors.
- **Unix Domain Socket (UDS) Connectivity**: Passing `session_id` selects a
  build-scoped socket
  `<runtime_dir>/<build_dir_hash>/<session_id>/daemon.sock`. Omitting
  `session_id` targets `socket_path` (default `/tmp/fx-debug-daemon.sock`).
  Controls reuse vs. raising `DaemonAlreadyRunningError` via
  `reuse_existing_daemon` (defaulting to `connect_to_existing`), and runs DAP
  handshakes (`HelloRequest` and `StartRequest`).
- **Socket Hierarchy & Resolution**: Base directory precedence resolves
  `XDG_RUNTIME_DIR/zxdb-cli` or `FUCHSIA_XDG_RUNTIME_DIR_FROM_FX/zxdb-cli`,
  falling back to `/tmp/zxdb-cli-<uid>` when unset or when socket paths would
  exceed the 107-byte Linux `AF_UNIX` `sun_path` limit. For hermetic tests,
  `ZXDB_CLI_RUNTIME_DIR` takes precedence and is forwarded via `--runtime-dir`
  alongside `--session-id`.
- **Fault Tolerance & Cleanup**: Unlinks stale sockets, removes empty session
  directories on stop, supports multiple concurrent sessions, and ensures
  graceful (`SIGTERM`) or forceful (`SIGKILL`) process group cleanup.

## Directory Layout

- [manager.py](manager.py): Core implementation of `DaemonManager`,
  lifecycle exceptions, and helper functions.
- [tests/test_manager.py](tests/test_manager.py): Unit and process-group
  integration tests.
- [BUILD.bazel](BUILD.bazel) and [BUILD.gn](BUILD.gn): Target declarations for
  the library and its tests.

## Usage

Import `DaemonManager` to start, reuse, or stop `zxdb-daemon` sessions. Callers
that want a fresh per-session daemon allocate an ID with
`session.allocate_session_id()` and pass it as `session_id`:

```python
from daemon_manager import DaemonManager
from shared import session

session_id = session.allocate_session_id()
manager = DaemonManager(
    port=15678,
    session_id=session_id,
    connect_to_existing=True,
    reuse_existing_daemon=False,
)
process = await manager.start()
await manager.stop()
```

Set `reuse_existing_daemon=True` (or leave it `None` to default to
`connect_to_existing`) to reuse an already-running daemon on that socket, or
`reuse_existing_daemon=False` to raise `DaemonAlreadyRunningError` instead of
attaching to an existing daemon. `connect_to_existing` controls whether
`StartRequest` passes `connect=True` to attach `zxdb`.
