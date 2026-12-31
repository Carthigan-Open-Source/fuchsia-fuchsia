<!--* freshness: { reviewed: '2026-10-22' } *-->

# Zxdb Debug Adapter Request Handlers (`zxdb/debug_adapter/handlers`)

## Overview

`//src/developer/debug/zxdb/debug_adapter/handlers` implements Debug Adapter
Protocol (DAP) request handlers and custom `zxdb` extensions. These handlers
manage target attach and launch, thread stepping, breakpoints and watchpoints,
stack and async backtraces, loaded module queries, variable scopes, expression
evaluation, and raw console command execution.

## Interface

Public headers group DAP request records and handlers into these areas:

- Target attach, launch, and process queries (`request_aspace.h`,
  `request_attach.h`, `request_handles.h`, `request_launch.h`, `request_libs.h`,
  `request_process.h`, `request_terminate.h`, `request_zxdb_detach.h`):
  `dap::AttachRequestZxdb`,
  `zxdb::OnRequestAttach(DebugAdapterContext*, const dap::AttachRequestZxdb&)`,
  `dap::LaunchRequestZxdb`,
  `zxdb::SplitDapCommand(const dap::string&, dap::array<dap::string>&)`,
  `zxdb::OnRequestLaunch(DebugAdapterContext*, const dap::LaunchRequestZxdb&)`,
  `dap::ZxdbAddressRegion`, `dap::ZxdbAspaceRequest`, `dap::ZxdbAspaceResponse`,
  `zxdb::OnRequestZxdbAspace`, `dap::ZxdbHandleVmoInfo`, `dap::ZxdbHandleInfo`,
  `dap::ZxdbHandlesRequest`, `dap::ZxdbHandlesResponse`,
  `zxdb::OnRequestZxdbHandles`, `dap::ZxdbModuleInfo`, `dap::ZxdbLibsRequest`,
  `dap::ZxdbLibsResponse`, `zxdb::OnRequestZxdbLibs`, `dap::ZxdbProcessInfo`,
  `dap::ZxdbProcessRequest`, `dap::ZxdbProcessResponse`, and
  `zxdb::OnRequestZxdbProcess(DebugAdapterContext*, const
  dap::ZxdbProcessRequest&)`.
- Execution control and thread stepping (`request_continue.h`,
  `request_pause.h`, `request_next.h`, `request_step_in.h`,
  `request_step_out.h`, `request_threads.h`):
  `zxdb::OnRequestContinue(DebugAdapterContext*, const dap::ContinueRequest&)`,
  `dap::PauseRequestZxdb`, `dap::PauseResponseZxdb`,
  `dap::ProcessStoppedEventZxdb`, and `zxdb::OnRequestPause`. Also exposes
  `zxdb::OnRequestNext`, `zxdb::OnRequestStepIn`, `zxdb::OnRequestStepOut`,
  `dap::ThreadZxdb`, `dap::ThreadEventZxdb`, `dap::ThreadsResponseZxdb`, and
  `zxdb::OnRequestThreads`.
- Source, function, and data breakpoints (`request_breakpoint.h`,
  `request_function_breakpoint.h`, `request_data_breakpoint.h`):
  `zxdb::OnRequestBreakpoint`, `zxdb::OnRequestFunctionBreakpoint`,
  `zxdb::OnRequestDataBreakpointInfo`, and `zxdb::OnRequestSetDataBreakpoints`.
- Non-stopping tracepoints (`request_tracepoint.h`):
  `dap::ZxdbTracepointSpec`, `dap::ZxdbTracepointInfo`,
  `dap::ZxdbSetTracepointsRequest`, `dap::ZxdbSetTracepointsResponse`,
  `dap::ZxdbTracepointEvent`, and `zxdb::OnRequestZxdbSetTracepoints`.
- Stack traces and async backtraces (`request_stacktrace.h`,
  `request_async_backtrace.h`): `dap::StackTraceRequestZxdb`,
  `zxdb::OnRequestStackTrace`, `dap::ZxdbAsyncBacktraceRequest`,
  `dap::ZxdbAsyncBacktraceResponse`, and `zxdb::OnRequestZxdbAsyncBacktrace`.
- Scopes, variables, expression evaluation, and console command execution
  (`request_scopes.h`, `request_variables.h`, `request_evaluate.h`,
  `request_console_command.h`): `zxdb::OnRequestScopes`,
  `zxdb::OnRequestVariables`, `zxdb::OnRequestEvaluate`,
  `dap::ZxdbConsoleCommandRequest`, `dap::ZxdbConsoleCommandResponse`, and
  `zxdb::OnRequestZxdbConsoleCommand`.
- Symbol status queries (`request_sym_stat.h`): `dap::ZxdbSymbolIndexStatus`,
  `dap::ZxdbModuleSymbolStatus`, `dap::ZxdbSymStatRequest`,
  `dap::ZxdbSymStatResponse`, and
  `zxdb::OnRequestZxdbSymStat(DebugAdapterContext*, const
  dap::ZxdbSymStatRequest&)`.
- Symbol search queries (`request_sym_search.h`):
  `dap::ZxdbModuleSymbolSearchResults`, `dap::ZxdbSymSearchRequest`,
  `dap::ZxdbSymSearchResponse`, and `zxdb::OnRequestZxdbSymSearch`.
- Nearest symbol queries (`request_sym_near.h`): `dap::ZxdbSymNearRequest`,
  `dap::ZxdbSymNearResponse`, and `zxdb::OnRequestZxdbSymNear`.

## Invariants

Handler implementations must preserve these invariants:

- `OnRequestAttach` requires a non-empty process pattern. It parses decimal
  strings as `uint64_t` KOIDs for direct attach and resolves symbolic patterns
  via `debug_ipc::ResolveFilterType`.
- Without client `RunInTerminal` support, `OnRequestLaunch` requires
  `req.process` to contain `://` and end with `.cm`.
- `OnRequestBreakpoint` requires `req.source.path` to be present, absolute, and
  canonicalizable via `std::filesystem::weakly_canonical`.
- `OnRequestDataBreakpointInfo` and `OnRequestSetDataBreakpoints` format
  `DataId` as `<process_koid>:0x<address_hex>:<byte_size>` with `process_koid >
  0` and `address <= UINT64_MAX - byte_size`. The watched value must reside in
  memory (not registers or bitfields), and `byte_size` must pass
  `BreakpointSettings::ValidateSize`. Access must be `write` or `readWrite`, and
  `hitCondition` must be empty.
- Stepping (`OnRequestNext`, `OnRequestStepIn`, `OnRequestStepOut`), variable
  queries (`OnRequestScopes`, `OnRequestVariables`), expression evaluation
  (`OnRequestEvaluate`), and `OnRequestDataBreakpointInfo` require a stopped
  thread via `DebugAdapterContext::CheckStoppedThread`.
- `OnRequestVariables` requires `VariableResponseContext` to finish all pending
  evaluations (`FX_CHECK(!pending_evals)`) before calling the response callback,
  and requires a non-null `Frame` for every valid `VariablesRecord`.
- `OnRequestZxdbAsyncBacktrace` requires `threadId > 0` and requires
  `process->AllThreadsStopped()` to return `true`.
- `OnRequestPause` rejects requests that set both `processId` and `threadId`,
  and requires `processId > 0` when present.
- `OnRequestZxdbAspace` requires `req.processId > 0`, and requires
  `req.address >= 0` when present.
- `OnRequestZxdbLibs` requires `req.processId > 0` and returns modules sorted by
  ascending load address.
- `OnRequestZxdbProcess` requires `req.pid > 0` when present.
- `OnRequestZxdbConsoleCommand` validates `req.frameId` via
  `DebugAdapterContext::FrameforId` when present, and returns a DAP error if
  `OfflineCommandContext` reports any command errors.
- `OnRequestZxdbHandles` requires `req.processId > 0`, rejects requests that set
  both `handleValue` and `koid`, and requires `handleValue > 0` and `koid > 0`
  when present.
- `OnRequestZxdbSymStat` requires `req.processId > 0` when present.
- `OnRequestZxdbSymSearch` requires `req.processId > 0`, a valid attached
  process, and a valid regular expression when `req.pattern` is non-empty. The
  pattern matches the `::`-joined name of each symbol. It returns `::`-joined
  names, capped at `kSymSearchDefaultLimit` (200) matches across loaded modules
  sorted by name, unless `req.all` is `true`.
- `OnRequestZxdbSymNear` requires a non-empty `req.expression` and exactly one
  of `processId` or `frameId`. It evaluates `req.expression` like the console
  `sym-near` verb, so numeric literals follow zxdb expression rules. With
  `frameId`, it evaluates in the frame context and the thread must be stopped.
  With `processId`, it evaluates in the process context and never requires a
  stopped thread. It returns `address` as `dap::integer` and formats
  `symbolOffset` as a `0x`-prefixed hex string.
- `OnRequestEvaluate` requires `req.frameId`, rejects `"hover"` requests, and
  evaluates `req.expression` directly via `EvalExpression` without mutating
  `ConsoleContext` selections or running console verbs.
- `OnRequestZxdbSetTracepoints` reconciles tracepoints installed by the active
  DAP connection, updating existing tracepoints in-place and deleting removed
  ones while preserving user console tracepoints.
- Per the DAP specification, handlers must send the command `Response` (such as
  `PauseResponse`) **before** any resulting `Event` (such as `StoppedEvent` or
  `ProcessStoppedEventZxdb`). Never emit events inside `debug_ipc` reply
  callbacks before the request handler sends its `Response`.
- New and refactored DAP handlers must call the `zxdb::client` object model
  directly instead of building `Console` command strings or reading stateful
  `ConsoleContext` selections.
- Use custom `*Zxdb` request types (such as `TerminateRequestZxdb` or
  `StackTraceRequestZxdb`) only when a request needs custom fields. Declare all
  extension fields as `std::optional<T>` with explicit defaults for standard DAP
  clients.

## Side Effects

Executing DAP request handlers produces these session and IPC side effects:

- Mutates `zxdb::System` state by creating and attaching `Target` instances,
  updating `Filter` and `Breakpoint` objects, and pausing or continuing
  `System`, `Process`, or `Thread` execution.
- Mutates `DebugAdapterContext` state by storing and deleting connection-scoped
  filters, breakpoints, frame IDs, and variable records, and by running
  `OnProcessPaused` and `OnThreadPaused` callbacks.
- Sends asynchronous DAP requests and events via
  `DebugAdapterContext::dap().send()`, including `dap::RunInTerminalRequest`,
  `dap::StoppedEvent`, and `dap::ProcessStoppedEventZxdb`.
- Sends `RemoteAPI::RunComponent` IPC requests when launching components without
  `RunInTerminal` support.
- Sends `RemoteAPI::LoadInfoHandleTable` IPC requests when serving
  `OnRequestZxdbHandles`.
- Sends `RemoteAPI::Modules` IPC requests (and reloads process symbols when
  `req.reload` is `true`) when serving `OnRequestZxdbLibs`.
- Updates `ConsoleContext` active selections and runs console commands via
  `Console::ProcessInputLine` during `OnRequestZxdbConsoleCommand` calls.
- Triggers asynchronous address space queries (`Process::GetAspace`), stack
  syncing (`Stack::EnsureFrames`), async task tree syncing
  (`AsyncTaskTree::Sync`), and expression evaluation (`EvalExpression`,
  `FillFormatNodeValue`, `FillFormatNodeDescription`).
- Refreshes the symbol index (`BuildIDIndex::ClearCache` and
  `BuildIDIndex::GetStatus`) and clears cached 404/not-found download failures
  (`DownloadManager::ClearFailedDownloads`) during `OnRequestZxdbSymStat` calls.

## Verification

Run these commands to build and test `zxdb/debug_adapter/handlers`:

- Build: `fx build //src/developer/debug/zxdb/debug_adapter`
- Test: `fx test zxdb_tests`
