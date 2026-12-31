# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Literal

from pydantic import Field, model_validator
from pydap.dap_types import DapBaseModel, StackFrame, Thread
from pydap.models import (
    Event,
    PauseArguments,
    Response,
    StackTraceResponse,
    StackTraceResponseBody,
    ThreadEvent,
    ThreadEventBody,
    ThreadsResponse,
    ThreadsResponseBody,
)

UnwinderType = Literal["cfi", "fp", "scs", "plt", "sigreturn"]


class ZxdbStackFrame(StackFrame):
    """Zxdb-specific stack frame model containing trust."""

    trust: str | None = None


class ZxdbStackTraceResponseBody(StackTraceResponseBody):
    """Body of response to `stackTrace` request containing zxdb stack frames."""

    stack_frames: list[ZxdbStackFrame]


class ZxdbStackTraceResponse(StackTraceResponse):
    """Response to `stackTrace` request with zxdb-specific frame info."""

    body: ZxdbStackTraceResponseBody


class ZxdbPauseArguments(PauseArguments):
    """Arguments for `pause` request with zxdb extensions.

    Attributes:
        process_id: Optional process ID to pause.
    """

    # We have to explicitly override thread_id: int = Field(default=0) on
    # ZxdbPauseArguments because Pydantic v2 inherits field requiredness
    # from the parent class when not overridden.
    thread_id: int = Field(default=0)
    process_id: int


class ZxdbProcessStoppedEventBody(DapBaseModel):
    """Body of the `processStopped` event.

    Attributes:
        process_id: Process ID (KOID).
        name: Process name.
        threads: List of thread IDs (KOIDs) stopped in the process.
    """

    process_id: int
    name: str | None = None
    threads: list[int] = Field(default_factory=list)


class ZxdbProcessStoppedEvent(Event):
    """Zxdb-specific processStopped event."""

    type: Literal["event"] = "event"
    event: Literal["processStopped"] = "processStopped"
    body: ZxdbProcessStoppedEventBody


class ZxdbThread(Thread):
    """Zxdb-specific thread model containing processId."""

    process_id: int | None = None


class ZxdbThreadsResponseBody(ThreadsResponseBody):
    """Body of response to `threads` request containing zxdb threads."""

    threads: list[ZxdbThread]


class ZxdbThreadsResponse(ThreadsResponse):
    """Response to `threads` request with zxdb specific thread info."""

    body: ZxdbThreadsResponseBody


class ZxdbThreadEventBody(ThreadEventBody):
    """Body of the thread event containing optional processId."""

    process_id: int | None = None
    is_stopped: bool | None = None


class ZxdbThreadEvent(ThreadEvent):
    """Zxdb-specific thread event with processId in body."""

    body: ZxdbThreadEventBody


class AsyncTaskNode(DapBaseModel):
    """Represents a node in the async task tree."""

    id: str | None = None
    name: str | None = None
    file: str | None = None
    line: int | None = None
    children: list[AsyncTaskNode] = Field(default_factory=list)


class AsyncBacktraceUpdateBody(DapBaseModel):
    """Body of zxdb.updateAsyncBacktrace event.

    Attributes:
        thread_id: Thread KOID (aliased as 'id' in DAP wire protocol).
        name: Name of the thread.
        process_id: Process KOID.
        tasks: Root list of async task nodes.
    """

    thread_id: int = Field(alias="id")
    name: str | None = None
    process_id: int
    tasks: list[AsyncTaskNode] = Field(default_factory=list)


class AsyncBacktraceUpdate(Event):
    """Custom event for asynchronous backtrace updates."""

    type: Literal["event"] = "event"
    event: Literal["zxdb.updateAsyncBacktrace"] = "zxdb.updateAsyncBacktrace"
    body: AsyncBacktraceUpdateBody


class ZxdbAddressRegion(DapBaseModel):
    """Address region returned by `zxdb.Aspace` request.

    Attributes:
        name: Name of the mapping or VMAR.
        base: Base address of the region.
        size: Size of the region in bytes.
        depth: Nesting depth of the region in the address space tree.
        mmu_flags: Memory protection flags string (for example, "r-x").
        vmo_koid: Kernel object ID of the mapped VMO (0 for VMARs).
        vmo_offset: Starting byte offset within the mapped VMO.
        committed_pages: Number of committed pages in the region.
        committed_bytes: Number of committed bytes in the region.
    """

    name: str
    base: int = 0
    size: int
    depth: int
    mmu_flags: str
    vmo_koid: int = 0
    vmo_offset: int = 0
    committed_pages: int = 0
    committed_bytes: int = 0


class ZxdbAspaceArguments(DapBaseModel):
    """Arguments for `zxdb.Aspace` request.

    Attributes:
        process_id: Process ID (KOID) to query address space for.
        address: Optional address to filter containing regions.
    """

    process_id: int
    address: int | None = None


class ZxdbAspaceResponseBody(DapBaseModel):
    """Body of response to `zxdb.Aspace` request.

    Attributes:
        regions: List of address space regions.
    """

    regions: list[ZxdbAddressRegion] = Field(default_factory=list)


class ZxdbAspaceResponse(Response):
    """Response to `zxdb.Aspace` request."""

    body: ZxdbAspaceResponseBody = Field(default_factory=ZxdbAspaceResponseBody)


class ZxdbAsyncBacktraceArguments(DapBaseModel):
    """Arguments for `zxdb.AsyncBacktrace` request.

    Attributes:
        thread_id: Thread ID (KOID) to query async backtrace for.
    """

    thread_id: int


class ZxdbAsyncBacktraceResponseBody(DapBaseModel):
    """Body of response to `zxdb.AsyncBacktrace` request.

    Attributes:
        tasks: Root list of async task nodes.
    """

    tasks: list[AsyncTaskNode] = Field(default_factory=list)


class ZxdbAsyncBacktraceResponse(Response):
    """Response to `zxdb.AsyncBacktrace` request."""

    body: ZxdbAsyncBacktraceResponseBody = Field(
        default_factory=ZxdbAsyncBacktraceResponseBody
    )


class ZxdbConsoleCommandArguments(DapBaseModel):
    """Arguments for `zxdb.ConsoleCommand` request.

    Attributes:
        command: Console command string to execute.
        frame_id: Optional frame ID to set as active context before executing.
    """

    command: str
    frame_id: int | None = None


class ZxdbConsoleCommandResponseBody(DapBaseModel):
    """Body of response to `zxdb.ConsoleCommand` request.

    Attributes:
        output: Output string generated by the console command.
    """

    output: str = ""


class ZxdbConsoleCommandResponse(Response):
    """Response to `zxdb.ConsoleCommand` request."""

    body: ZxdbConsoleCommandResponseBody = Field(
        default_factory=ZxdbConsoleCommandResponseBody
    )


# LINT.IfChange
class ZxdbTracepointWatchSpec(DapBaseModel):
    """Specification for a watchpoint on a memory expression."""

    data_id: str | None = None
    address: int | None = None
    expression: str | None = None
    byte_size: int | None = None
    access_type: Literal["write", "readWrite"] | None = None


class ZxdbTracepointSpec(DapBaseModel):
    """Specification for creating or updating a tracepoint."""

    id: int | None = None
    function: str | None = None
    file: str | None = None
    line: int | None = None
    address: int | None = None
    watch: ZxdbTracepointWatchSpec | None = None
    condition: str | None = None
    frame: bool | None = None
    backtrace: bool | None = None
    raw_backtrace: bool | None = None
    expressions: list[str] | None = None
    max_matching_frames: int | None = None
    locals: bool | None = None
    registers: bool | None = None
    max_hits: int | None = None
    enabled: bool | None = None


class ZxdbTracepointInfo(DapBaseModel):
    """Status information for an installed tracepoint."""

    id: int
    verified: bool = False
    max_matching_frames: int | None = None
    hit_count: int = 0
    max_hits: int = 0
    enabled: bool = True
    auto_disabled: bool = False
    message: str | None = None


class ZxdbSetTracepointsArguments(DapBaseModel):
    """Arguments for zxdb.SetTracepoints request."""

    tracepoints: list[ZxdbTracepointSpec] = Field(default_factory=list)


class ZxdbSetTracepointsResponseBody(DapBaseModel):
    """Body of response to zxdb.SetTracepoints request."""

    tracepoints: list[ZxdbTracepointInfo] = Field(default_factory=list)


class ZxdbSetTracepointsResponse(Response):
    """Response to zxdb.SetTracepoints request."""

    body: ZxdbSetTracepointsResponseBody = Field(
        default_factory=ZxdbSetTracepointsResponseBody
    )


class ZxdbTracepointFrameSummary(DapBaseModel):
    """Summary of the frame where a tracepoint hit occurred."""

    name: str = ""
    file: str | None = None
    line: int | None = None
    ip: int = 0
    sp: int = 0
    trust: str | None = None


class ZxdbTracepointFrameRecord(DapBaseModel):
    """Single stack frame record in a captured tracepoint backtrace."""

    frame_index: int = 0
    name: str = ""
    file: str | None = None
    line: int | None = None
    ip: int = 0
    sp: int = 0
    trust: str | None = None
    elided: bool = False
    elide_description: str | None = None


class ZxdbTracepointValue(DapBaseModel):
    """Captured local variable value and its type name."""

    value: str
    type: str | None = None


class ZxdbTracepointEvaluation(DapBaseModel):
    """Captured result, type, or error for an expression evaluation."""

    result: str | None = None
    type: str | None = None
    error: str | None = None


class ZxdbTracepointFrameCapture(DapBaseModel):
    """Full snapshot of state captured when a tracepoint triggered."""

    matched: bool = True
    frame: ZxdbTracepointFrameSummary | None = None
    backtrace: list[ZxdbTracepointFrameRecord] | None = None
    locals: dict[str, ZxdbTracepointValue] | None = None
    registers: dict[str, str] | None = None
    evaluations: dict[str, ZxdbTracepointEvaluation] | None = None
    errors: list[str] = Field(default_factory=list)


class ZxdbTracepointEventBody(DapBaseModel):
    """Body of the zxdb.Tracepoint event."""

    tracepoint_id: int
    location: str
    hit_count: int
    max_hits: int
    auto_disabled: bool
    truncated: bool = False
    thread_koid: int
    dwell_ms: float
    capture: ZxdbTracepointFrameCapture


class ZxdbTracepointEvent(Event):
    """DAP event emitted when a tracepoint triggers."""

    type: Literal["event"] = "event"
    event: Literal["zxdb.Tracepoint"] = "zxdb.Tracepoint"
    body: ZxdbTracepointEventBody


# LINT.ThenChange(//src/developer/debug/zxdb/debug_adapter/handlers/request_tracepoint.h)


class ZxdbModuleSymbolSearchResults(DapBaseModel):
    """Per-module symbol search results returned by `zxdb.SymSearch`.

    Attributes:
        module_name: Name of the loaded module.
        base_address: Load base address of the module.
        matches: "::"-joined names of matching symbols in the module.
    """

    module_name: str
    base_address: int
    matches: list[str] = Field(default_factory=list)


class ZxdbSymSearchArguments(DapBaseModel):
    """Arguments for `zxdb.SymSearch` request.

    Attributes:
        process_id: Positive process ID (KOID) to search symbols in.
        pattern: Optional case-insensitive RE2 regular expression pattern
            (omitted or empty runs an unfiltered search).
        all: Optional flag to return all matches. Without it, results may be
            truncated; see `ZxdbSymSearchResponseBody.truncated`.
    """

    process_id: int
    pattern: str | None = None
    all: bool | None = None


class ZxdbSymSearchResponseBody(DapBaseModel):
    """Body of response to `zxdb.SymSearch` request.

    Attributes:
        modules: Per-module symbol search results sorted alphabetically by
            `module_name` (tie-broken by numeric load address), omitting
            unloaded or zero-match modules.
        truncated: True if more symbols matched than were returned. Only
            possible when `all` is not set.
    """

    modules: list[ZxdbModuleSymbolSearchResults] = Field(default_factory=list)
    truncated: bool = False


class ZxdbSymSearchResponse(Response):
    """Response to `zxdb.SymSearch` request."""

    body: ZxdbSymSearchResponseBody


class ZxdbHandleVmoInfo(DapBaseModel):
    """VMO-specific metadata for a Zircon handle or mapped VMO.

    Attributes:
        name: VMO name.
        size_bytes: Total size of the VMO in bytes.
        parent_koid: Kernel object ID of the parent VMO (0 if none).
        num_children: Number of child VMOs.
        num_mappings: Number of address space mappings.
        share_count: Number of processes sharing this VMO.
        flags: VMO info flag names (for example, "ZX_INFO_VMO_TYPE_PAGED").
        committed_bytes: Number of committed bytes in the VMO.
        cache_policy: Cache policy name (for example, "ZX_CACHE_POLICY_CACHED").
        metadata_bytes: Number of bytes used for VMO metadata.
        committed_change_events: Count of committed page change events.
    """

    name: str = ""
    size_bytes: int = 0
    parent_koid: int = 0
    num_children: int = 0
    num_mappings: int = 0
    share_count: int = 0
    flags: list[str] = Field(default_factory=list)
    committed_bytes: int = 0
    cache_policy: str = ""
    metadata_bytes: int = 0
    committed_change_events: int = 0


class ZxdbHandleInfo(DapBaseModel):
    """Information about a single handle or mapped VMO in a process.

    Attributes:
        handle_value: Handle value (0 for mapped VMOs without a handle).
        type: Kernel object type name (for example, "ZX_OBJ_TYPE_VMO").
        koid: Kernel object ID.
        related_koid: Related kernel object ID (0 if none).
        peer_owner_koid: KOID of the process owning the peer object (0 if none).
        rights: List of Zircon right names granted to the handle.
        vmo: Optional VMO-specific metadata when type is ZX_OBJ_TYPE_VMO.
    """

    handle_value: int
    type: str
    koid: int
    related_koid: int = 0
    peer_owner_koid: int = 0
    rights: list[str] = Field(default_factory=list)
    vmo: ZxdbHandleVmoInfo | None = None


class ZxdbHandlesArguments(DapBaseModel):
    """Arguments for `zxdb.Handles` request.

    Attributes:
        process_id: Process ID (KOID) to query handles for.
        handle_value: Optional handle value filter (mutually exclusive with
            `koid`).
        koid: Optional kernel object ID (KOID) filter (mutually exclusive with
            `handle_value`).
    """

    process_id: int
    handle_value: int | None = None
    koid: int | None = None

    @model_validator(mode="after")
    def validate_exclusive_filters(self) -> ZxdbHandlesArguments:
        if self.handle_value is not None and self.koid is not None:
            raise ValueError("Cannot specify both handle_value and koid")
        return self


class ZxdbHandlesResponseBody(DapBaseModel):
    """Body of response to `zxdb.Handles` request."""

    handles: list[ZxdbHandleInfo] = Field(default_factory=list)


class ZxdbHandlesResponse(Response):
    """Response to `zxdb.Handles` request."""

    body: ZxdbHandlesResponseBody = Field(
        default_factory=ZxdbHandlesResponseBody
    )


class ZxdbModuleInfo(DapBaseModel):
    """Module information returned by `zxdb.Libs` request.

    Attributes:
        load_address: Load address of the module (`int64_t` cast from
            `uint64_t` base address).
        name: Name of the module.
        build_id: ELF build ID of the module.
    """

    load_address: int = 0
    name: str
    build_id: str


class ZxdbLibsArguments(DapBaseModel):
    """Arguments for `zxdb.Libs` request.

    Attributes:
        process_id: Positive process ID (KOID) to query modules for.
        reload: Optional flag to force reloading symbols from the target
            (defaults to False on the server when omitted).
    """

    process_id: int = Field(gt=0)
    reload: bool | None = None


class ZxdbLibsResponseBody(DapBaseModel):
    """Body of response to `zxdb.Libs` request.

    Attributes:
        modules: List of loaded modules sorted by ascending load address.
    """

    modules: list[ZxdbModuleInfo] = Field(default_factory=list)


class ZxdbLibsResponse(Response):
    """Response to `zxdb.Libs` request."""

    body: ZxdbLibsResponseBody


class ZxdbSymbolIndexStatus(DapBaseModel):
    """Symbol index status entry returned by `zxdb.SymStat`.

    Attributes:
        source_path: Path to the symbol index source (directory or ids.txt).
        files_indexed: Number of indexed files (0 when `is_folder` is True).
        is_folder: Whether the source is a `.build-id` folder rather than an
            index file.
    """

    source_path: str = ""
    files_indexed: int = 0
    is_folder: bool = False


class ZxdbModuleSymbolStatus(DapBaseModel):
    """Per-module symbol status entry returned by `zxdb.SymStat`.

    Attributes:
        name: Module or shared library name.
        base: Module load base address.
        build_id: ELF build ID string.
        is_downloading: Whether symbols are currently being downloaded.
        symbols_loaded: Whether symbols are loaded for the module.
        symbol_file: Local path to the loaded symbol file, if any.
        files_indexed: Number of source files indexed for the module.
        functions_indexed: Number of functions indexed for the module.
    """

    name: str = ""
    base: int = 0
    build_id: str = ""
    is_downloading: bool = False
    symbols_loaded: bool = False
    symbol_file: str = ""
    files_indexed: int = 0
    functions_indexed: int = 0


class ZxdbSymStatArguments(DapBaseModel):
    """Arguments for `zxdb.SymStat` request.

    Attributes:
        process_id: Optional process ID (KOID) to include module symbol status
            for.
    """

    process_id: int | None = None


class ZxdbSymStatResponseBody(DapBaseModel):
    """Body of response to `zxdb.SymStat` request."""

    index_status: list[ZxdbSymbolIndexStatus] = Field(default_factory=list)
    modules: list[ZxdbModuleSymbolStatus] = Field(default_factory=list)


class ZxdbSymStatResponse(Response):
    """Response to `zxdb.SymStat` request."""

    body: ZxdbSymStatResponseBody


class ZxdbSymNearArguments(DapBaseModel):
    """Arguments for `zxdb.SymNear` request.

    Attributes:
        expression: Non-empty address expression to evaluate and symbolize
            in process or stack-frame context, for example `"0x1234"`,
            `"main"`, or `"$reg(pc)"`. Numeric literals follow zxdb
            expression rules.
        process_id: Process ID (KOID) for process-scoped evaluation.
            Mutually exclusive with `frame_id`.
        frame_id: DAP stack frame ID for frame-scoped evaluation (the frame's
            thread must be stopped). Mutually exclusive with `process_id`.
    """

    expression: str
    process_id: int | None = None
    frame_id: int | None = None

    @model_validator(mode="after")
    def validate_args(self) -> ZxdbSymNearArguments:
        if not self.expression.strip():
            raise ValueError("Address expression is required")
        if (self.process_id is None) == (self.frame_id is None):
            raise ValueError("Specify exactly one of process_id or frame_id")
        return self


class ZxdbSymNearResponseBody(DapBaseModel):
    """Body of response to `zxdb.SymNear` request.

    Attributes:
        address: Resolved 64-bit address as a signed 64-bit DAP integer
            (two's complement for high kernel addresses).
        symbol_name: Full name of the nearest symbol if symbolized and named.
        symbol_offset: `0x`-prefixed hex string of the 64-bit unsigned byte
            offset from the start of the symbol (for example, `"0x0"` or
            `"0x24"`), if known.
        file: Source file path when valid line-table information is available.
        line: 1-based source line number when valid line-table information is
            available.
        column: 1-based source column number when available.
    """

    address: int
    symbol_name: str | None = None
    symbol_offset: str | None = None
    file: str | None = None
    line: int | None = None
    column: int | None = None


class ZxdbSymNearResponse(Response):
    """Response to `zxdb.SymNear` request."""

    body: ZxdbSymNearResponseBody


AsyncTaskNode.model_rebuild()
