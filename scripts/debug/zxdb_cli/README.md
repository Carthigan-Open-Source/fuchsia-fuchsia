# zxdb_cli

## Problem Understanding

Traditional debugging tools like `zxdb` are designed for interactive, human
workflows. Developers can manage continuous streams of logs and maintain
debugger state across a long session.

However, automated agents and AI assistants operate differently. They work in
discrete turns, struggle with commands that run indefinitely, and can be
overwhelmed by the verbose output of the Debug Adapter Protocol (DAP).

To enable these tools to effectively use `zxdb`, we need a bridge between the
chatty, connection-oriented DAP and a simpler request-response model that fits
their turn-based workflow.

`fx debug cli` solves this by using a background daemon to manage the persistent
debugger connection. The CLI then exposes a clean, summarized interface to run
commands and get immediate feedback without getting stuck in interactive loops
or protocol noise.

## Usage and Behavior

### Fallback to Interactive Session

If the entry-point script is run without the `cli` subcommand (or with arguments
that don't match it), it behaves as a thin wrapper around `ffx debug connect`.
It will pass all arguments directly to the standard interactive `zxdb` session,
maintaining the experience for human developers.

### Automated Package Server

Both the interactive fallback and the background daemon automatically ensure
that a Fuchsia package server is running before starting a debugging session.
The background daemon also ensures that a package repository is registered on
the target: when starting a new daemon session, it cleans up any stale `zxdb-*`
server or orphaned target registration for the active build directory's
repository and waits for target registration to complete, so startup can take
up to 320 seconds when probing or waiting on slow targets.

### Basic Workflow Examples

The CLI allows running a full debugging session using a request-response model.
Below is a standard workflow: starting the daemon, attaching to a process, and
stopping the daemon.

#### Standard CLI Usage

1. **Start the daemon**:
   ```bash
   fx debug cli start
   ```
   Output:
   ```
   Spawning daemon...
   Daemon is ready.
   ```

   To debug a core dump (minidump or zxdump) offline without a connected device:
   ```bash
   fx debug cli start --core-file /path/to/dump.a.zst
   ```
   Single-process dumps attach their process automatically (`get-state`,
   `stack-trace`, `async-backtrace`). For job archives, list processes with
   `fx debug cli console ps` and attach by KOID with
   `fx debug cli attach <koid>`.

2. **Attach to a process** (e.g., attaching to `cobalt.cm`):
   ```bash
   fx debug cli attach cobalt.cm
   ```
   Output:
   ```
   {"success": true, "message": "", "body": {"success": true}}
   ```

3. **Query threads**:
   ```bash
   fx debug cli threads
   ```
   Output:
   ```
   {"success": true, "body": {"threads": [{"thread_id": 1, "name": "main", "process_id": 12345}, {"thread_id": 2, "name": "worker", "process_id": 12345}]}}
   ```

4. **Pause a thread**:
   ```bash
   fx debug cli pause -t 1
   ```
   Output:
   ```
   {"success": true, "body": {"success": true}}
   ```

5. **Resume a thread**:
   ```bash
   fx debug cli continue 1
   ```
   Output:
   ```
   {"success": true, "body": {"success": true}}
   ```

6. **Get stack trace**:
   ```bash
   fx debug cli stack-trace -t 1
   ```
   Output:
   ```
   {"success": true, "body": {"thread_id": 1, "stack_frames": [{"frame_index": 0, "name": "main", "line": 42}], "total_frames": 1}}
   ```

7. **Discover driver hosts** (`driver-list`, alias `driver-hosts`):
   ```bash
   fx debug cli driver-list --filter xhci
   ```
   Output:
   ```
   {"success": true, "body": {"driver_hosts": [{"host_koid": 12345, "host_name": "driver_host:12345", "drivers": ["fuchsia-pkg://fuchsia.com/xhci#meta/xhci.cm"], "devices": ["dev.sys.platform.xhci"], "colocated": false, "attached": false, "transport_hazard": false, "transport_sensitive": []}]}}
   ```

8. **Attach to a driver or node** (`attach` with flags):
   Attach supports mutually exclusive selectors (`<filter>`, `--driver`/`-d`, `--node`/`-n`) and flags (`--wait`, `--weak`, `--recursive`/`-r`, `--job-only`; `--exact` with `<filter>`):
   ```bash
   fx debug cli attach --driver xhci --weak
   fx debug cli attach -n dev.sys.platform.xhci
   fx debug cli attach -d my_driver --wait
   ```
   Output:
   ```
   {"success": true, "message": "", "body": {"driver_host_koid": 12345, "driver_host_name": "driver_host:12345", "matched_driver": "fuchsia-pkg://fuchsia.com/xhci#meta/xhci.cm", "colocated_drivers": ["fuchsia-pkg://fuchsia.com/xhci#meta/xhci.cm"], "devices": ["dev.sys.platform.xhci"], "attach_mode": "weak", "transport_hazard": false, "hazard_warning": null, "colocated_warning": null, "filter_pattern": null}}
   ```

9. **Set breakpoints** (`break`):
   Set function (`--function`/`-f`, `--condition`/`-c`) or source (`--file`, `--line`, `<file>:<line>`) breakpoints:
   ```bash
   fx debug cli break -f UsbXhci::Init -c "status != 0"
   fx debug cli break --file src/main.cc --line 42
   ```
   Output:
   ```
   {"success": true, "body": {"breakpoints": [{"id": 1, "verified": true, "line": 42}]}}
   ```

10. **Inspect loaded modules** (`modules`):
   ```bash
   fx debug cli modules -p 12345 --filter libfoo
   ```
   Output:
   ```
   {"success": true, "body": {"pid": 12345, "modules": [{"name": "libfoo.so", "base": "0x1000", "build_id": "abc123", "symbols_loaded": true, "symbol_file": "/pkg/lib/libfoo.so", "files_indexed": 10, "functions_indexed": 100}]}}
   ```

11. **Inspect address space** (`aspace`):
   ```bash
   fx debug cli aspace -p 1234
   ```
   Output:
   ```
   {"success": true, "body": {"process_id": 1234, "regions": [{"name": "root", "base": "0x1000000", "size": 140737471578112, "depth": 0, "mmu_flags": "---", "vmo_koid": 0, "vmo_offset": 0, "committed_pages": 0, "committed_bytes": 0}]}}
   ```

12. **Inspect Zircon handles** (`handles`):
   ```bash
   fx debug cli handles -p 1234
   ```
   Output:
   ```
   {"success": true, "body": {"process_id": 1234, "handles": [{"handle_value": 3, "type": "ZX_OBJ_TYPE_CHANNEL", "koid": 100, "related_koid": 101, "peer_owner_koid": 200, "rights": ["ZX_RIGHT_READ", "ZX_RIGHT_WRITE"], "vmo": null}]}}
   ```

13. **Read memory** (`mem-read`):
   ```bash
   fx debug cli mem-read 0x1000 -s 16 -p 12345
   ```
   Output:
   ```
   {"success": true, "body": {"address": "0x1000", "size": 16, "hex_bytes": "000102030405060708090a0b0c0d0e0f", "u32_le": ["0x03020100"], "u64_le": ["0x0706050403020100"], "rows": [{"address": "0x1000", "bytes_hex": "00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f", "ascii": "................"}]}}
   ```

14. **Manage tracepoints**:
   ```bash
   # Set a tracepoint
   fx debug cli tracepoint my_func -e x --locals --max-hits 10

   # List tracepoints
   fx debug cli tracepoint --list

   # Disable or re-enable a tracepoint
   fx debug cli tracepoint --disable 1
   fx debug cli tracepoint --enable 1

   # Delete a single tracepoint or clear all tracepoints
   fx debug cli tracepoint 1 -d
   fx debug cli tracepoint --clear
   ```

15. **List loaded libraries** (`libs`):
   ```bash
   fx debug cli libs -p 1234
   ```
   Output:
   ```
   {"success": true, "body": {"process_id": 1234, "modules": [{"load_address": "0x1000", "name": "cobalt.cm", "build_id": "abcd1234"}]}}
   ```

16. **Check symbol status** (`sym-stat`):
   ```bash
   fx debug cli sym-stat -p 1234
   ```
   Output:
   ```
   {"success": true, "body": {"process_id": 1234, "index_status": [{"source_path": "/path/to/.build-id", "files_indexed": 0, "is_folder": true}], "modules": [{"name": "cobalt.cm", "base": "0x1000", "build_id": "abcd1234", "is_downloading": false, "symbols_loaded": true, "symbol_file": "/path/to/cobalt.debug", "files_indexed": 10, "functions_indexed": 200}]}}
   ```

17. **Resolve symbol near an address** (`sym-near` / `sn`):
   ```bash
   fx debug cli sym-near -p 1234 0x101024
   ```
   Output:
   ```
   {"success": true, "body": {"address": "0x101024", "symbol_name": "main", "symbol_offset": "0x24", "file": "src/main.cc", "line": 42, "column": 8}}
   ```

18. **Search symbols in loaded modules** (`sym-search`):
   ```bash
   fx debug cli sym-search main
   ```
   Output:
   ```
   {"success": true, "body": {"process_id": 1001, "modules": [{"module_name": "cobalt.cm", "base_address": "0x1000", "matches": ["main"]}], "truncated": false}}
   ```

19. **Stop the daemon**:
   ```bash
   fx debug cli stop
   ```
   Output:
   ```
   {"success": true, "message": "Daemon stopping", "body": null}
   ```

#### JSON CLI Usage (With JSON)

For programmatic environments or agents, the same operations can be invoked via JSON payloads using the `--json` flag.

1. **Start the daemon**:
   ```bash
   fx debug cli --json '{"command": "start"}'
   ```
   Output:
   ```
   Spawning daemon...
   Daemon is ready.
   ```

2. **Attach to a process**:
   ```bash
   fx debug cli --json '{"command": "attach", "filter": "cobalt.cm"}'
   ```
   Output:
   ```
   {"success": true, "message": "", "body": {"success": true}}
   ```

3. **Query threads**:
   ```bash
   fx debug cli --json '{"command": "threads"}'
   ```
   Output:
   ```
   {"success": true, "body": {"threads": [{"thread_id": 1, "name": "main", "process_id": 12345}, {"thread_id": 2, "name": "worker", "process_id": 12345}]}}
   ```

4. **Pause a thread**:
   ```bash
   fx debug cli --json '{"command": "pause", "thread_id": 1}'
   ```
   Output:
   ```
   {"success": true, "body": {"success": true}}
   ```

5. **Resume a thread**:
   ```bash
   fx debug cli --json '{"command": "continue", "thread_id": 1}'
   ```
   Output:
   ```
   {"success": true, "body": {"success": true}}
   ```

6. **Get stack trace**:
   ```bash
   fx debug cli --json '{"command": "stack-trace", "thread_id": 1}'
   ```
   Output:
   ```
   {"success": true, "body": {"thread_id": 1, "stack_frames": [{"frame_index": 0, "name": "main", "line": 42}], "total_frames": 1}}
   ```

7. **Discover driver hosts**:
   ```bash
   fx debug cli --json '{"command": "driver-list", "filter": "xhci"}'
   ```
   Output:
   ```
   {"success": true, "body": {"driver_hosts": [{"host_koid": 12345, "host_name": "driver_host:12345", "drivers": ["fuchsia-pkg://fuchsia.com/xhci#meta/xhci.cm"], "devices": ["dev.sys.platform.xhci"], "colocated": false, "attached": false, "transport_hazard": false, "transport_sensitive": []}]}}
   ```

8. **Attach to a process or driver**:
   ```bash
   fx debug cli --json '{"command": "attach", "driver": "xhci", "weak": true}'
   ```
   Output:
   ```
   {"success": true, "message": "", "body": {"driver_host_koid": 12345, "driver_host_name": "driver_host:12345", "matched_driver": "fuchsia-pkg://fuchsia.com/xhci#meta/xhci.cm", "colocated_drivers": ["fuchsia-pkg://fuchsia.com/xhci#meta/xhci.cm"], "devices": ["dev.sys.platform.xhci"], "attach_mode": "weak", "transport_hazard": false, "hazard_warning": null, "colocated_warning": null, "filter_pattern": null}}
   ```

9. **Set breakpoints**:
   ```bash
   fx debug cli --json '{"command": "break", "function": "UsbXhci::Init", "condition": "status != 0"}'
   ```
   Output:
   ```
   {"success": true, "body": {"breakpoints": [{"id": 1, "verified": true, "line": 42}]}}
   ```

10. **Inspect loaded modules**:
   ```bash
   fx debug cli --json '{"command": "modules", "pid": 12345, "filter": "libfoo"}'
   ```
   Output:
   ```
   {"success": true, "body": {"pid": 12345, "modules": [{"name": "libfoo.so", "base": "0x1000", "build_id": "abc123", "symbols_loaded": true, "symbol_file": "/pkg/lib/libfoo.so", "files_indexed": 10, "functions_indexed": 100}]}}
   ```

11. **Inspect address space**:
   ```bash
   fx debug cli --json '{"command": "aspace", "pid": 1234}'
   ```
   Output:
   ```
   {"success": true, "body": {"process_id": 1234, "regions": [{"name": "root", "base": "0x1000000", "size": 140737471578112, "depth": 0, "mmu_flags": "---", "vmo_koid": 0, "vmo_offset": 0, "committed_pages": 0, "committed_bytes": 0}]}}
   ```

12. **Inspect Zircon handles**:
   ```bash
   fx debug cli --json '{"command": "handles", "pid": 1234}'
   ```
   Output:
   ```
   {"success": true, "body": {"process_id": 1234, "handles": [{"handle_value": 3, "type": "ZX_OBJ_TYPE_CHANNEL", "koid": 100, "related_koid": 101, "peer_owner_koid": 200, "rights": ["ZX_RIGHT_READ", "ZX_RIGHT_WRITE"], "vmo": null}]}}
   ```

13. **Read memory**:
   ```bash
   fx debug cli --json '{"command": "mem-read", "address": "0x1000", "size": 16, "pid": 12345}'
   ```
   Output:
   ```
   {"success": true, "body": {"address": "0x1000", "size": 16, "hex_bytes": "000102030405060708090a0b0c0d0e0f", "u32_le": ["0x03020100"], "u64_le": ["0x0706050403020100"], "rows": [{"address": "0x1000", "bytes_hex": "00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f", "ascii": "................"}]}}
   ```

14. **Manage tracepoints**:
   ```bash
   fx debug cli --json '{"command": "tracepoint", "function": "my_func", "max_hits": 10}'
   ```
   Output:
   ```json
   {
     "success": true,
     "body": {
       "tracepoints": [
         {
           "id": 1,
           "location": "my_func",
           "max_hits": 10,
           "enabled": true,
           "verified": true
         }
       ]
     }
   }
   ```

15. **List loaded libraries**:
   ```bash
   fx debug cli --json '{"command": "libs", "pid": 1234}'
   ```
   Output:
   ```
   {"success": true, "body": {"process_id": 1234, "modules": [{"load_address": "0x1000", "name": "cobalt.cm", "build_id": "abcd1234"}]}}
   ```

16. **Check symbol status**:
   ```bash
   fx debug cli --json '{"command": "sym-stat", "pid": 1234}'
   ```
   Output:
   ```
   {"success": true, "body": {"process_id": 1234, "index_status": [{"source_path": "/path/to/.build-id", "files_indexed": 0, "is_folder": true}], "modules": [{"name": "cobalt.cm", "base": "0x1000", "build_id": "abcd1234", "is_downloading": false, "symbols_loaded": true, "symbol_file": "/path/to/cobalt.debug", "files_indexed": 10, "functions_indexed": 200}]}}
   ```

17. **Resolve symbol near an address**:
   ```bash
   fx debug cli --json '{"command": "sym-near", "pid": 1234, "address": "0x101024"}'
   ```
   Output:
   ```
   {"success": true, "body": {"address": "0x101024", "symbol_name": "main", "symbol_offset": "0x24", "file": "src/main.cc", "line": 42, "column": 8}}
   ```

18. **Search symbols in loaded modules**:
   ```bash
   fx debug cli --json '{"command": "sym-search", "pattern": "main"}'
   ```
   Output:
   ```
   {"success": true, "body": {"process_id": 1001, "modules": [{"module_name": "cobalt.cm", "base_address": "0x1000", "matches": ["main"]}], "truncated": false}}
   ```

19. **Stop the daemon**:
   ```bash
   fx debug cli --json '{"command": "stop"}'
   ```
   Output:
   ```
   {"success": true, "message": "Daemon stopping", "body": null}
   ```


### Command Summary

| Command | CLI Syntax | JSON Command |
|---|---|---|
| `start` | `start [--port <p>] [--core-file <path>]` | `start` |
| `stop` | `stop` | `stop` |
| `driver-list` | `driver-list [<filter>]` or `driver-list -f <filter>` | `driver-list` |
| `attach` | `attach (<filter> \| --driver <d> \| --node <n>)` | `attach` |
| `break` | `break (<file>:<line> \| -f <sym>) [-c <expr>]` | `break` |
| `threads` | `threads` | `threads` |
| `pause` | `pause [-t <id>] [-p <pid>]` | `pause` |
| `continue` | `continue <thread_id>` | `continue` |
| `stack-trace` | `stack-trace (-t <id> \| -p <pid>) [-r] [--force-remote-unwind] [--unwinder <name>]` | `stack-trace` |
| `modules` | `modules [-p <pid>] [-f <filter>] [-r]` | `modules` |
| `libs` | `libs [-p <pid>] [-r]` | `libs` |
| `sym-search` | `sym-search [<pattern>] [-p <pid>] [-a]` | `sym-search` |
| `sym-stat` | `sym-stat [-p <pid>]` | `sym-stat` |
| `sym-near` | `sym-near [-p <pid> \| -t <id> [-f <idx>]] <addr_or_expr>` | `sym-near` |
| `aspace` | `aspace [<addr>] [-p <pid>] [-f <filter>]` | `aspace` |
| `handles` | `handles [-p <pid>] [-f <filter>] [--handle <val> \| -k <koid>]` | `handles` |
| `mem-read` | `mem-read <addr> [-s <size>] [-p <pid>] [-t <id>]` | `mem-read` |
| `tracepoint` | `tracepoint (<target> \| --list \| --clear \| --enable <id> \| --disable <id> \| <id> -d)` | `tracepoint` |


## Technical Architecture

The system is built around two primary components: a long-lived background
**Daemon** and a short-lived **CLI** wrapper (`fx debug cli`).

*   **The Daemon**: This process maintains the continuous connection to the
    debugger. It starts the package server, launches `DebugAgent` via
    `fuchsia-controller` (`/core/debugger`), relays Debug IPC bytes between the
    target `zx::socket` and a local Unix Domain Socket (UDS), spawns and
    supervises `zxdb` directly without `ffx debug connect`, connects to the DAP
    server, and listens on a UDS for CLI requests. It queues critical events and
    maintains the aggregate state of the session.
*   **The CLI (`fx debug cli`)**: This is a stateless tool designed for
    automated agents. It connects to the daemon via UDS, sends a command,
    receives the response, and exits.

### How They Fit Together

```mermaid
graph TD
    subgraph Host Machine
        AI["Automated Agent"] -->|Invokes| CLI["fx debug cli"]
        CLI -->|"UDS (JSON Protocol)"| Daemon["Daemon Binary"]
        Daemon -->|"DAP (TCP)"| Zxdb["zxdb"]
        Zxdb <-->|"Debug IPC (local UDS)"| Daemon
        Daemon -->|Manages| PkgServer["Package Server"]
    end
    subgraph Fuchsia Target
        Daemon <-->|"FIDL + zx::socket (fuchsia-controller)"| DebugAgent["Debug Agent"]
        DebugAgent -->|"syscalls"| TargetApp["Target Application"]
    end
```

### Communication Protocol

The protocol between the CLI and the Daemon uses a simplified, non-strict
version of the Debug Adapter Protocol (DAP), transmitted as newline-delimited
JSON over the Unix Domain Socket.

#### Smart Proxy and Schemas

To maximize efficiency for automated agents, the daemon acts as a smart proxy.
It strips away verbose protocol metadata and boils messages down to their
essential fields. This ensures that response payloads are compact and
token-efficient.

Example `get-state` Response:
```json
{
  "threads": [
    {
      "thread_id": 1,
      "name": "main"
    }
  ],
  "processes": {
    "12345": "target_app"
  }
}
```

## Ecosystem Fit

This tool layers on top of Fuchsia's existing debug infrastructure. It does not
replace `zxdb`; instead, it leverages `zxdb`'s DAP support (found in
`src/lib/debug/dap/python`) to provide a machine-friendly interface. By bridging
the gap between interactive streams and request-response patterns, it enables
automated tools to use our standard debugging stack effectively.

## Testing

Test suites are located next to their respective subsystems:

* `daemon/tests/`: Core daemon lifecycle and event waiter tests.
* `daemon/handlers/tests/`: Unit tests for individual DAP command handlers.
  These use `DaemonTestCase` in `daemon/tests/helpers.py`.
* `cli/tests/`: Core CLI argument parsing, JSON serialization, and transport
  tests.
* `cli/commands/tests/`: Unit tests for CLI subcommands. These use
  `CLITestCase` in `cli/tests/helpers.py`.
* `shared/tests/`: Core protocol request dispatch and response envelope
  deserialization tests.
* `shared/protocol/tests/`: Unit tests for individual request and response
  Pydantic schemas. These use `ProtocolTestCase` in `shared/tests/helpers.py`.
* `daemon_manager/tests/`: Process management and connection handling tests.
* `tests/`: End-to-end integration tests using `FakeDapServerMixin` in
  `tests/fake_dap_server.py`. These tests verify live communication between
  `zxdb-daemon` and `fx debug cli` across domain-scoped test modules.

Add the test group to your build if needed, then run the full test suite with
`fx test`:

```bash
fx add-test //scripts/debug/zxdb_cli:tests
fx test scripts/debug/zxdb_cli
```
