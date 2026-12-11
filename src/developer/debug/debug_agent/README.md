<!--* freshness: { reviewed: '2026-11-18' } *-->

# Debug Agent (`debug_agent`)

`debug_agent` is the target-side backend stub for the Fuchsia debugger. It runs
on the target Fuchsia system (and experimentally on Linux hosts). It
communicates over `debug_ipc` ([../ipc](../ipc/README.md)) with the `zxdb`
frontend ([../zxdb](../zxdb/README.md)) on the developer's workstation.

## User Documentation

Read the debugger [setup](../../../../docs/development/debugger/running.md) and
[usage](../../../../docs/development/debugger/README.md) guides for user-facing
workflows.

## Manual Testing

Test these four workflows whenever you edit process attachment or component
starting:

- `run-component fuchsia-pkg://fuchsia.com/debug_agent#meta/debug_agent.cm` (or
  another component URL).
- `attach some_filter` when a matching process already exists.
- `attach some_filter` before a matching process starts.
- `attach 56421` to attach by numeric PID/KOID (`debug_agent` uses separate code
  paths for PID and filter attachment).

## Interface

Public headers expose these core classes and helpers:

- `debug_agent::DebugAgent` / `debug_agent::DebugAgentOptions`: Core backend
  state machine managing attached jobs, processes, breakpoints, filters, and
  `RemoteAPI` dispatch (`debug_agent.h`).
- `debug_agent::DebugAgentServer`: `fuchsia.debugger.DebugAgent` FIDL server
  that bridges FIDL requests and `FilterIterator` attachment into `DebugAgent`
  (`debug_agent_server.h`).
- `debug_agent::ProcessInfoIterator` / `debug_agent::MinidumpIterator`: FIDL
  iterator servers inspecting owned `ProcessHandle` snapshots
  (`process_info_iterator.h`, `minidump_iterator.h`).
- `debug_agent::DebuggedJob` / `debug_agent::DebuggedJobCreateInfo`: Job
  exception channel observer that intercepts newly starting processes
  (`debugged_job.h`).
- `debug_agent::DebuggedProcess` / `debug_agent::DebuggedProcessCreateInfo`:
  Per-process state controller managing threads, memory access, module
  notifications, `stdout`/`stderr` capture, and serialized breakpoint step-over
  queues (`debugged_process.h`).
- `debug_agent::DebuggedThread`: Per-thread execution state, suspension
  ref-counting (`ClientSuspend`, `InternalSuspend`), single-stepping, and
  register/exception handling (`debugged_thread.h`).
- `debug_agent::Breakpoint` / `debug_agent::ProcessBreakpoint`: Logical
  (`Breakpoint`) and per-process address/range (`ProcessBreakpoint`) breakpoint
  abstractions (`breakpoint.h`, `process_breakpoint.h`).
- `debug_agent::SoftwareBreakpoint`, `debug_agent::HardwareBreakpoint`,
  `debug_agent::Watchpoint`: Concrete `ProcessBreakpoint` subclasses for
  instruction-patching traps, CPU debug register breakpoints, and memory
  read/write watchpoints (`software_breakpoint.h`, `hardware_breakpoint.h`,
  `watchpoint.h`).
- `debug_agent::RemoteAPI` / `debug_agent::RemoteAPIAdapter`: Abstract RPC
  handler interface for `debug_ipc` requests and stream dispatch adapter
  (`remote_api.h`, `remote_api_adapter.h`).
- `debug_agent::SystemInterface` / `debug_agent::ZirconSystemInterface`:
  Abstract and Zircon-backed representations of the target job tree, component
  manager, and limbo provider (`system_interface.h`,
  `zircon_system_interface.h`).
- `debug_agent::ComponentManager`: Component lifecycle event listener, test
  runner (`fuchsia.test.manager`), and component matcher
  (`component_manager.h`).
- `debug_agent::LimboProvider`: Interface to `ProcessLimbo` for inspecting,
  claiming, and releasing crashed processes waiting in limbo
  (`limbo_provider.h`).
- `debug_agent::ExceptionHandle`: Wrapper around a kernel exception token and
  its resolution state (`exception_handle.h`).
- `debug_agent::Filter`: Job, process name, and component moniker/URL filter
  matcher (`filter.h`).
- `debug_agent::UnwindStack`: Stack unwinding wrapper around
  `//src/lib/unwinder` (`unwind.h`).
- `debug_agent::AutomationHandler`: Executor for automated memory and register
  readout instructions attached to breakpoint hits (`automation_handler.h`).
- [posix](./posix/README.md): Allocation-free POSIX/Linux system call helpers
  (`HANDLE_EINTR`, `IGNORE_EINTR`, `linux::DirReaderLinux`,
  `posix::ShuffleFileDescriptors`).

## Invariants

Callers and implementations must preserve these invariants:

- Initialize a `debug::PlatformMessageLoop` (`debug::MessageLoopFuchsia` on
  Fuchsia) on the current thread before constructing `DebugAgent`. The
  `debug::StreamBuffer` passed to `DebugAgent::Connect` or `RemoteAPIAdapter`
  must outlive the adapter.
- Stream write/close error callbacks in
  `DebugAgent::TakeAndConnectRemoteAPIStream` must call `Disconnect()`
  synchronously so `is_connected()` clears immediately, then post `ClearState()`
  and `QuitNow()` to `debug::MessageLoop::Current()` (via a `WeakPtr` captured
  before `Disconnect()`) so in-flight callers are not torn down re-entrantly.
- `DebugAgent::SendNotification` requires `ipc_version_ > 0` (negotiated via the
  IPC `Hello` handshake) before serializing notifications to a stream.
- Call `Init()` and check for an OK `debug::Status` before using any
  `DebuggedJob` or `DebuggedProcess` instance.
- A `DebuggedThread` runs only when neither `client_suspend_handle_` nor any
  internal `SuspendHandle` token exists.
- `DebuggedProcess` serializes breakpoint step-overs through `step_over_queue_`
  so only one `ProcessBreakpoint` steps over at a time. `DebuggedProcess`
  ignores duplicate step-over requests for the same thread and breakpoint.
- `SoftwareBreakpoint::StepOverCleanup` must run only after the next queued
  breakpoint's `ExecuteStepOver` acquires its suspend tokens. It uses a
  per-thread multimap (`suspend_tokens_`) to prevent premature thread resumption
  between consecutive step-overs.
- Processes claimed from `LimboProvider` lack `ZX_RIGHT_DESTROY`. When killing a
  `from_limbo` process fails with `ZX_ERR_ACCESS_DENIED`, `DebugAgent` detaches,
  records its KOID in `killed_limbo_procs_`, and calls
  `LimboProvider::ReleaseProcess` once it re-enters limbo.
- `ProcessBreakpoint::OnHit` does not delete one-shot breakpoints internally.
  Callers must inspect `BreakpointStats::should_delete` and delete the
  breakpoint afterward to avoid self-deletion during hit handling.
- `SystemInterface` is non-movable because `ComponentManager` holds a raw
  back-pointer to it.
- Recursive filter matching creates new `kComponentMonikerPrefix` filters only
  for moniker patterns not already present in `DebugAgent::filters_`.
- `DebugAgent` owns the system root job in `root_job_` separately from `jobs_`
  so `jobs_` holds only client-attached jobs.
- `DebugAgentServer::GetMatchingProcesses` collects owned, unattached
  `ProcessHandle` instances across `procs_` and `jobs_` subtrees (skipping
  `debug_agent`'s own process via `GetCurrentProcessKoid()`) for
  `ProcessInfoIterator` and `MinidumpIterator` without mutating `procs_`.
- `DebuggedJob` and `AttachConfig` distinguish the exclusive `"job"` exception
  channel (kept on `JobHandle` for low-level use) from the non-exclusive
  `"job debugger"` channel (`ZX_EXCEPTION_CHANNEL_DEBUGGER`), which
  `DebuggedJob::Init` binds for both `kWeak` and `kStrong` priorities. Under
  RFC-0281, architectural and policy exceptions also arrive on `"job debugger"`
  channels; `ZirconJobHandle` and `MockJobHandle` forward them to
  `JobExceptionObserver::OnUnhandledException` when
  `JobHandle::AttachConfig::catch_exceptions` is true (`DebuggedJob` sets it
  from `DebuggedJobCreateInfo::catch_exceptions`, and `DebugAgent` initializes
  `root_job_` with `catch_exceptions = false` and enables it in place via
  `DebuggedJob::SetCatchExceptions` only while `DebugAgentOptions::catch_root_job_exceptions`
  and `DebugAgentOptions::monitor_root_job` are true and an active `debug_ipc`
  session has completed `OnHello()` with `ipc_version_ > 0`, resetting it to
  `false` on `Disconnect()`) and otherwise leave them at
  `ZX_EXCEPTION_STATE_TRY_NEXT`. Process attachment uses the process debugger
  exception channel instead.
- `ZirconJobHandle` watches all bound job exception channels (`root_job_` and
  client-attached jobs) on one shared `"job-exceptions"` `async::Loop` thread
  reference-counted solely on the main `MessageLoop` thread. The watcher thread
  drops self-process exceptions (for all exception types, including
  `ZX_EXCP_USER`) and ignored non-start, non-user exceptions on `kDebugger`
  channels directly at `ZX_EXCEPTION_STATE_TRY_NEXT`, and posts remaining events
  to `MessageLoop::PostTask` guarded by `WeakPtr`. Detach and destruction
  synchronously cancel and unbind the channel on the watcher thread and then
  invalidate weak pointers via `InvalidateWeakPtrs()` so any already-queued
  tasks drop their `zx::exception` handles at `ZX_EXCEPTION_STATE_TRY_NEXT`.
  Because self-process exception dropping runs on `"job-exceptions"` itself, a
  fault raised on the `"job-exceptions"` thread cannot drain itself.
- `DebuggedJob::OnUnhandledException` ignores exceptions from `debug_agent`'s
  own process, processes already attached via `DebuggedProcess::IsAttached()`,
  exceptions owned by an attached descendant catching job, and in-flight
  non-debugger-owned exceptions recorded in `detached_pending_exceptions_`
  (checked before backtrace-request handling so detached backtrace requests also
  release at `TRY_NEXT`), handles Zircon backtrace requests before
  `DebuggedThread::UpdateForSoftwareBreakpoint` can rewind x64 RIP (non-root
  jobs forward them untouched at `TRY_NEXT` to `crashsvc`, whereas catching
  `DebuggedJob` instances matching `DebugAgent::IsRootJob(koid())` (including
  an explicit `AttachToExistingJob` on `root_job_->koid()` and `root_job_`
  while opt-in root-job exception catching is active after `OnHello()` and until
  `Disconnect()`) silently consume them with `HandleBacktraceRequest(true)` and
  `kHandled` so watchdogs like `storage_watchdog` don't hit `crashsvc` and
  reboot the device while default `root_job_` keeps `catch_exceptions` false,
  per https://fxbug.dev/589545046), defers first-chance exceptions on
  direct-parent `kDebugger` jobs to second chance when no `debug_ipc` client is
  connected (falling through to notify if `SetStrategy` fails), and lazily
  tracks unattached processes via `TrackProcess` before forwarding to
  `DebuggedProcess::OnException`. Child-job processes caught via a direct or
  ancestor `JOB_DEBUGGER` stay minimally tracked (`!IsAttached()`) and require
  an explicit in-place `attach <pid>` (`TaskType::kProcess`) for
  `PROCESS_DEBUGGER` precedence (for example, to single-step or intercept
  software breakpoints ahead of in-process exception handlers).
- `DebuggedProcess::DetachFromProcess()` calls
  `DebuggedThread::OnProcessDetaching()` on each thread so threads stopped on
  non-debug exceptions or hardcoded software breakpoints release their exception
  handles with `TRY_NEXT` without mutating strategy, while debugger-owned debug
  exceptions and client suspends resume normally.
- `DebuggedProcess::OnKill` calls `process_handle_->Kill()` before marking held
  thread exceptions `Resolution::kHandled` (when `Kill()` succeeds), clearing
  `threads_`, and calling `process_handle_->Detach()`, preventing released
  `TRY_NEXT` exceptions from reaching catching parent `JOB_DEBUGGER` channels.
  `DebugAgent::OnDetach` and failed or limbo `DebugAgent::OnKill` calls record
  non-debugger-owned exception KOIDs in `detached_pending_exceptions_` (a
  bounded 256-entry ring checked read-only by `IsDetachedPendingException`) so
  any catching job in the hierarchy lets those exact `TRY_NEXT` exceptions pass
  through untouched.
- Detaching a job (`jobs_.erase` in `DebugAgent::OnDetach`) leaves lazily
  tracked processes in `procs_` with threads held in job-originated exceptions
  until the client resumes or detaches each process.
- Job and process attachments with `kMinimal` or `kNone` priority do not claim
  the debugger exception channel and do not receive upfront
  `ZX_EXCP_PROCESS_STARTING` or `ZX_EXCP_THREAD_STARTING` notifications.
  Exception handlers in `DebuggedJob` and `DebuggedProcess` must lazily create
  `DebuggedProcess` and call `PopulateCurrentThreads` upon receiving an
  exception.
- `DebuggedProcess::AttachNow` upgrades a minimally tracked (`!IsAttached()`)
  process in place to claim its debugger exception channel (`kWeak` or
  `kStrong`), prunes any `State::kDead` threads from `threads_` while emitting
  `NotifyThreadExiting`, and refreshes `module_list_`. Only on non-deferred
  attaches (`!debug_ipc::AttachConfig::ShouldDeferModules(config)`, i.e.,
  `kStrong` process attaches, not `kWeak` upgrades), when any thread is already
  stopped (`in_exception()` or `is_client_suspended()`),
  `DebugAgent::FinalizeProcessAttach` sends `NotifyModules` with
  `should_resume = false` (via `DebuggedProcess::SendModules(false)`) on IPC
  versions `>= 79` instead of `SuspendAndSendModules()` so `zxdb` loads modules
  without issuing a blind `Resume`, and skips sending `NotifyModules` on older
  clients (`< 79`).
- `DebuggedProcess::OnThreadStarting` must insert the new thread into `threads_`
  before it suspends the thread, closes the exception, or sends a notification.
  When `suspend_new_threads_` is false, hold `ZX_EXCP_THREAD_STARTING` until
  `SendRunningThreadNotification` sends a `State::kRunning` record with
  `StackAmount::kNone`. When `suspend_new_threads_` is true, call
  `ClientSuspend(false)` before `exception.reset()`, then call
  `WaitForSuspensionSignal` to wait for the suspended signal without accepting a
  blocked exception state.
- `DebuggedProcess::ClientSuspendAllThreads` discovers untracked threads during
  suspension only when `ProcessHandle::SupportsSuspendTimeThreadDiscovery` is
  true (true on Zircon; false on Linux, where `GetChildThreads` returns
  unattached non-main `LinuxTask`s and cloned threads arrive through
  `OnThreadStarting`). When discovering untracked threads, it skips dying or
  dead threads and, on attached processes, defers threads still blocked in
  `ZX_EXCP_THREAD_STARTING` to `OnThreadStarting`.
- On deferred-module attaches where `ShouldDeferModules` is true,
  `DebugAgent::OnProcessChanged` must not send transient `State::kBlocked`
  notifications for the thread held in a job exception. On `kWeak` process
  start, skip `PopulateCurrentThreads` so `DebuggedProcess::OnThreadStarting`
  reports the initial thread. On `job_only`, `kMinimal`, and `kNameChanged`
  events, pass `exception_thread_koid` to `PopulateCurrentThreads` so that
  thread reports `State::kRunning` with `StackAmount::kNone` while other threads
  keep their live state.
- `StreamZxdump` stores a shared address space (Starnix) once per job archive,
  in the core of the process that owns it (`AspaceKind::kSharedOwner`), and the
  dump fails when that process is absent. Every `AspaceKind::kSharedChild` core
  leaves out the writable memory of the shared address space, including when
  dumping a standalone `kSharedChild` process handle (which does not suspend
  the shared owner or sibling processes, so only private restricted-mode memory
  is captured).
- `StreamZxdump` suspends every process of a job before it reads memory. It
  reads the process list again until a round finds no new process. The threads
  of one process get `kThreadSuspendTimeout` to become quiescent.
- `StreamZxdump` leaves out a process that exits before it is suspended. Every
  later failure to suspend or collect a process or job fails the whole dump.
  Every suspend token stays open until `StreamZxdump` returns.
- `ShouldDumpWritableMapping` decides which writable mappings a core holds. It
  uses `populated_bytes`, which also counts modified pages that fork relatives
  still share. It does not use `committed_private_bytes`.

## Side Effects

`debug_agent` produces these target and IPC side effects:

- Reads and writes debuggee process virtual memory (including instruction
  patching in `SoftwareBreakpoint`) and thread general/debug registers
  (`HardwareBreakpoint`, `Watchpoint`, single-stepping, and unwinding).
- Binds to Zircon job and process exception channels, suspends and resumes
  threads via `SuspendHandle` tokens, and resolves or forwards kernel exceptions
  via `ExceptionHandle`.
- Exchanges messages with `zxdb` clients over `debug_ipc` streams
  (`BufferedStream` / `RemoteAPIAdapter`) and serves the
  `fuchsia.debugger.DebugAgent` FIDL protocol via `DebugAgentServer`.
- Calls Fuchsia services to start binaries, components, and tests
  (`BinaryLauncher`, `ComponentManager`), watch component lifecycle events, and
  claim or release crashed processes in `ProcessLimbo`.
- Deleting the last `DebugAgentObserver` without an active `debug_ipc` client
  quits the message loop and exits `debug_agent`.
- Captures debuggee `stdout`/`stderr` streams to emit `NotifyIO` messages to the
  client, and generates process minidumps on request.

## Verification

Run these commands to build and test `debug_agent`:

- Build: `fx build //src/developer/debug/debug_agent`
- Test: `fx test debug_agent_unit_tests.cm debug_agent_launcher_unit_tests
  debug_agent_integration_tests`
