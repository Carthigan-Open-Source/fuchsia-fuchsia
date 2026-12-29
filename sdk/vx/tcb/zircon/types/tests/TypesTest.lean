/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Kernel-checked conformance tests and invariants for `//sdk/vx/tcb/zircon/types:zx`
and `//sdk/vx/tcb/zircon/types:types` (`role = "test"`, zero `sorry`, zero `native_decide`).
-/
import sdk.vx.tcb.zircon.types.Types

namespace Sdk.Vx.Tcb.Zircon.Types.Tests

open Sdk.Vx.Tcb.Zircon.Types

/-! ## Zither-Generated ABI (`//sdk/vx/tcb/zircon/types:zx`) Conformance -/

theorem schema_syscall_table_invariants :
    libraryName = "zx" ∧
    syscallCount = 142 ∧
    syscallAbis.length = 142 ∧
    syscallNames.length = 142 ∧
    structAbis.any (fun s =>
      s.rustName = "ZxHandleInfo" ∧ s.size = 16 ∧ s.alignment = 4 ∧
      s.fields.length = 4 ∧ s.fields.all (fun f => f.size = 4)) = true ∧
    abi_zx_process_exit.slot = 0 ∧
    abi_zx_process_exit.shortSuffix = "process_exit" ∧
    abi_zx_process_exit.upperName = "ZX_PROCESS_EXIT" ∧
    abi_zx_process_exit.noreturn = true ∧
    abi_zx_process_exit.rustRet = "!" ∧
    abi_zx_handle_close.params =
      [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }] ∧
    abi_zx_channel_call.isVdsocall = true ∧
    abi_zx_channel_call.blocking = true ∧
    abi_zx_system_get_page_size.isVdsocall = true ∧
    abi_zx_system_get_page_size.isConst = true ∧
    abi_zx_system_get_page_size.rustRet = "u32" ∧
    abi_zx_system_get_page_size.params = [] ∧
    abi_zx_vmar_map.params.length = 7 ∧
    abi_zx_channel_read_etc.params.length = 8 ∧
    abi_zx_port_cancel_key.slot = 47 ∧
    abi_zx_port_queue.slot = 50 ∧
    abi_zx_pmt_unpin.slot = 136 ∧
    abi_zx_cprng_draw_once.category = .internal ∧
    abi_zx_cprng_draw_once.slot = 137 ∧
    abi_zx_channel_call_etc_finish.slot = 141 := by
  decide +kernel

theorem schema_status_and_struct_sizes :
    ZX_OK = 0#32 ∧
    ZX_ERR_INTERNAL = BitVec.ofInt 32 (-1) ∧
    ZX_ERR_NOT_SUPPORTED = BitVec.ofInt 32 (-2) ∧
    ZX_ERR_INVALID_ARGS = BitVec.ofInt 32 (-10) ∧
    ZX_ERR_BAD_HANDLE = BitVec.ofInt 32 (-11) ∧
    ZX_ERR_WRONG_TYPE = BitVec.ofInt 32 (-12) ∧
    ZX_ERR_OUT_OF_RANGE = BitVec.ofInt 32 (-14) ∧
    ZX_ERR_BUFFER_TOO_SMALL = BitVec.ofInt 32 (-15) ∧
    ZX_ERR_BAD_STATE = BitVec.ofInt 32 (-20) ∧
    ZX_ERR_TIMED_OUT = BitVec.ofInt 32 (-21) ∧
    ZX_ERR_SHOULD_WAIT = BitVec.ofInt 32 (-22) ∧
    ZX_ERR_PEER_CLOSED = BitVec.ofInt 32 (-24) ∧
    ZX_ERR_NOT_FOUND = BitVec.ofInt 32 (-25) ∧
    ZX_ERR_ACCESS_DENIED = BitVec.ofInt 32 (-30) ∧
    ZX_CHANNEL_MAX_MSG_BYTES = 65536 ∧
    ZX_CHANNEL_MAX_MSG_HANDLES = 64 ∧
    ZX_CHANNEL_MAX_MSG_IOVECS = 8192#32 ∧
    ZX_MAX_NAME_LEN = 32 ∧
    ZX_WAIT_MANY_MAX_ITEMS = 64 ∧
    ZX_CPU_SET_MAX_CPUS = 512 ∧
    ZX_CPU_SET_BITS_PER_WORD = 64 ∧
    ZX_VM_ALIGN_BASE = 24#32 ∧
    ZX_CLOCK_MONOTONIC = 0#32 ∧
    ZX_CLOCK_BOOT = 1#32 ∧
    ZX_STREAM_SEEK_ORIGIN_START = 0#32 ∧
    ZX_STREAM_SEEK_ORIGIN_CURRENT = 1#32 ∧
    ZX_STREAM_SEEK_ORIGIN_END = 2#32 ∧
    ZX_HANDLE_INFO_SIZE = 16 ∧
    ZX_HANDLE_INFO_ALIGN = 4 ∧
    ZX_HANDLE_INFO_HANDLE_OFFSET = 0 ∧
    ZX_HANDLE_INFO_HANDLE_SIZE = 4 ∧
    ZX_HANDLE_INFO_TY_OFFSET = 4 ∧
    ZX_HANDLE_INFO_TY_SIZE = 4 ∧
    ZX_HANDLE_INFO_RIGHTS_OFFSET = 8 ∧
    ZX_HANDLE_INFO_RIGHTS_SIZE = 4 ∧
    ZX_HANDLE_INFO_UNUSED_OFFSET = 12 ∧
    ZX_HANDLE_INFO_UNUSED_SIZE = 4 ∧
    ZX_HANDLE_DISPOSITION_SIZE = 20 ∧
    ZX_HANDLE_DISPOSITION_ALIGN = 4 ∧
    ZX_HANDLE_DISPOSITION_OPERATION_OFFSET = 0 ∧
    ZX_HANDLE_DISPOSITION_HANDLE_OFFSET = 4 ∧
    ZX_HANDLE_DISPOSITION_TYPE_OFFSET = 8 ∧
    ZX_HANDLE_DISPOSITION_RIGHTS_OFFSET = 12 ∧
    ZX_HANDLE_DISPOSITION_RESULT_OFFSET = 16 ∧
    ZX_PACKET_SIGNAL_SIZE = 32 ∧
    ZX_PACKET_SIGNAL_ALIGN = 8 ∧
    ZX_PACKET_SIGNAL_TIMESTAMP_OFFSET = 16 ∧
    ZX_WAIT_ITEM_SIZE = 12 ∧
    ZX_WAIT_ITEM_PENDING_OFFSET = 8 ∧
    ZX_CPU_SET_SIZE = 64 ∧
    ZX_CPU_SET_ALIGN = 8 ∧
    ZX_CPU_SET_MASK_OFFSET = 0 ∧
    ZX_SCHED_DEADLINE_PARAMS_SIZE = 24 ∧
    ZX_SCHED_DEADLINE_PARAMS_ALIGN = 8 ∧
    ZX_SCHED_DEADLINE_PARAMS_CAPACITY_OFFSET = 0 ∧
    ZX_SCHED_DEADLINE_PARAMS_RELATIVE_DEADLINE_OFFSET = 8 ∧
    ZX_SCHED_DEADLINE_PARAMS_PERIOD_OFFSET = 16 ∧
    ZX_PORT_PACKET_SIZE = 48 ∧
    ZX_PROFILE_INFO_SIZE = 96 ∧
    ZX_IOVEC_SIZE = 16 ∧
    ZX_IOVEC_ALIGN = 8 ∧
    ZX_IOVEC_CAPACITY_OFFSET = 8 := by
  decide

/-! ## Zither-Generated Sentinels, Signals, Options, Properties, and Resource Constants -/

theorem generated_sentinels_signals_and_vm_options :
    ZX_HANDLE_INVALID = 0#32 ∧
    (ZX_TIME_INFINITE : ZxInstantMono) = 0x7fffffffffffffff#64 ∧
    ZX_TIME_INFINITE_PAST = 0x8000000000000000#64 ∧
    ZX_KOID_INVALID = 0#64 ∧
    ZX_KOID_KERNEL = 1#64 ∧
    ZX_KOID_FIRST = 1024#64 ∧
    ZX_HANDLE_OP_MOVE = 0#32 ∧
    ZX_HANDLE_OP_DUPLICATE = 1#32 ∧
    ZX_SIGNAL_NONE = 0#32 ∧
    ZX_CHANNEL_READABLE = (1#32 <<< 0) ∧
    ZX_CHANNEL_WRITABLE = (1#32 <<< 1) ∧
    ZX_CHANNEL_PEER_CLOSED = (1#32 <<< 2) ∧
    ZX_EVENTPAIR_PEER_CLOSED = (1#32 <<< 2) ∧
    ZX_EVENTPAIR_SIGNALED = (1#32 <<< 3) ∧
    ZX_EVENT_SIGNALED = (1#32 <<< 3) ∧
    ZX_VMO_ZERO_CHILDREN = (1#32 <<< 3) ∧
    ZX_TASK_TERMINATED = (1#32 <<< 3) ∧
    ZX_PROCESS_TERMINATED = (1#32 <<< 3) ∧
    ZX_THREAD_TERMINATED = (1#32 <<< 3) ∧
    ZX_THREAD_RUNNING = (1#32 <<< 4) ∧
    ZX_THREAD_SUSPENDED = (1#32 <<< 5) ∧
    ZX_JOB_TERMINATED = (1#32 <<< 3) ∧
    ZX_JOB_NO_JOBS = (1#32 <<< 4) ∧
    ZX_JOB_NO_PROCESSES = (1#32 <<< 5) ∧
    ZX_IOB_PEER_CLOSED = (1#32 <<< 2) ∧
    ZX_SIGNAL_HANDLE_CLOSED = (1#32 <<< 23) ∧
    ZX_USER_SIGNAL_0 = (1#32 <<< 24) ∧
    ZX_USER_SIGNAL_7 = (1#32 <<< 31) ∧
    ZX_USER_SIGNAL_ALL = 0xff000000#32 ∧
    ZX_VM_PERM_READ = (1#32 <<< 0) ∧
    ZX_VM_PERM_WRITE = (1#32 <<< 1) ∧
    ZX_VM_PERM_EXECUTE = (1#32 <<< 2) ∧
    ZX_VM_COMPACT = (1#32 <<< 3) ∧
    ZX_VM_SPECIFIC = (1#32 <<< 4) ∧
    ZX_VM_SPECIFIC_OVERWRITE = (1#32 <<< 5) ∧
    ZX_VM_CAN_MAP_SPECIFIC = (1#32 <<< 6) ∧
    ZX_VM_CAN_MAP_READ = (1#32 <<< 7) ∧
    ZX_VM_CAN_MAP_WRITE = (1#32 <<< 8) ∧
    ZX_VM_CAN_MAP_EXECUTE = (1#32 <<< 9) ∧
    ZX_VM_MAP_RANGE = (1#32 <<< 10) ∧
    ZX_VM_REQUIRE_NON_RESIZABLE = (1#32 <<< 11) ∧
    ZX_VM_ALLOW_FAULTS = (1#32 <<< 12) ∧
    ZX_VM_OFFSET_IS_UPPER_LIMIT = (1#32 <<< 13) ∧
    ZX_VM_PERM_READ_IF_XOM_UNSUPPORTED = (1#32 <<< 14) ∧
    ZX_VM_FAULT_BEYOND_STREAM_SIZE = (1#32 <<< 15) := by
  decide

theorem generated_resource_port_stream_vmo_prop_and_system_consts :
    ZX_RSRC_KIND_MMIO = 0#32 ∧
    ZX_RSRC_KIND_IRQ = 1#32 ∧
    ZX_RSRC_KIND_IOPORT = 2#32 ∧
    ZX_RSRC_KIND_SMC = 4#32 ∧
    ZX_RSRC_KIND_SYSTEM = 5#32 ∧
    ZX_RSRC_KIND_COUNT = 6#32 ∧
    ZX_RSRC_FLAG_EXCLUSIVE = 0x00010000#32 ∧
    ZX_RSRC_FLAGS_MASK = ZX_RSRC_FLAG_EXCLUSIVE ∧
    ZX_RSRC_SYSTEM_VMEX_BASE = 1#64 ∧
    ZX_RSRC_SYSTEM_PROFILE_BASE = 10#64 ∧
    ZX_RSRC_SYSTEM_COUNT = 16#64 ∧
    ZX_WAIT_ASYNC_ONCE = 0#32 ∧
    ZX_WAIT_ASYNC_TIMESTAMP = (1#32 <<< 0) ∧
    ZX_WAIT_ASYNC_EDGE = (1#32 <<< 1) ∧
    ZX_WAIT_ASYNC_BOOT_TIMESTAMP = (1#32 <<< 2) ∧
    ZX_PORT_BIND_TO_INTERRUPT = (1#32 <<< 0) ∧
    ZX_PKT_TYPE_USER = 0#32 ∧
    ZX_PKT_TYPE_SIGNAL_ONE = 1#32 ∧
    ZX_PKT_TYPE_PAGE_REQUEST = 9#32 ∧
    ZX_STREAM_MODE_READ = (1#32 <<< 0) ∧
    ZX_STREAM_MODE_WRITE = (1#32 <<< 1) ∧
    ZX_STREAM_MODE_APPEND = (1#32 <<< 2) ∧
    ZX_STREAM_CREATE_MASK = (ZX_STREAM_MODE_READ ||| ZX_STREAM_MODE_WRITE ||| ZX_STREAM_MODE_APPEND) ∧
    ZX_STREAM_APPEND = (1#32 <<< 0) ∧
    ZX_SYSTEM_EVENT_OUT_OF_MEMORY = 1#32 ∧
    ZX_SYSTEM_EVENT_IMMINENT_OUT_OF_MEMORY = 5#32 ∧
    ZX_SYSTEM_MEMORY_STALL_SOME = 0#32 ∧
    ZX_SYSTEM_MEMORY_STALL_FULL = 1#32 ∧
    ZX_PROFILE_INFO_FLAG_PRIORITY = (1#32 <<< 0) ∧
    ZX_PROFILE_INFO_FLAG_CRITICAL = (1#32 <<< 5) ∧
    ZX_PROCESS_SHARED = (1#32 <<< 0) ∧
    ZX_CHANNEL_READ_MAY_DISCARD = 1#32 ∧
    ZX_VMO_RESIZABLE = (1#32 <<< 1) ∧
    ZX_VMO_DISCARDABLE = (1#32 <<< 2) ∧
    ZX_VMO_TRAP_DIRTY = (1#32 <<< 3) ∧
    ZX_VMO_UNBOUNDED = (1#32 <<< 4) ∧
    ZX_VMO_CHILD_SNAPSHOT = (1#32 <<< 0) ∧
    ZX_VMO_CHILD_SNAPSHOT_MODIFIED = (1#32 <<< 7) ∧
    ZX_PROP_NAME = 3#32 ∧
    ZX_PROP_PROCESS_DEBUG_ADDR = 5#32 ∧
    ZX_PROP_PROCESS_VDSO_BASE_ADDRESS = 6#32 ∧
    ZX_PROP_PROCESS_BREAK_ON_LOAD = 7#32 ∧
    ZX_PROP_JOB_KILL_ON_OOM = 15#32 ∧
    ZX_PROP_VMO_CONTENT_SIZE = 17#32 ∧
    ZX_PROP_STREAM_MODE_APPEND = 19#32 := by
  decide

/-! ## Rights Masks, W^X Default VMO Invariant, and `hasRights` -/

theorem default_rights_invariants :
    ZX_RIGHT_NONE = 0#32 ∧
    ZX_RIGHT_INSPECT = (1#32 <<< 15) ∧
    ZX_RIGHT_OP_CHILDREN = (1#32 <<< 21) ∧
    ZX_RIGHT_SAME_RIGHTS = 0x80000000#32 ∧
    ZX_RIGHTS_BASIC =
      (ZX_RIGHT_TRANSFER ||| ZX_RIGHT_DUPLICATE ||| ZX_RIGHT_WAIT ||| ZX_RIGHT_INSPECT) ∧
    ZX_DEFAULT_CHANNEL_RIGHTS = 0x0000f00e#32 ∧
    ZX_DEFAULT_EVENTPAIR_RIGHTS = 0x0000f003#32 ∧
    ZX_DEFAULT_PORT_RIGHTS = 0x0000800f#32 ∧
    ZX_DEFAULT_VMO_RIGHTS = 0x0000d0ef#32 ∧
    ZX_DEFAULT_VMAR_RIGHTS = 0x00208003#32 ∧
    ZX_DEFAULT_PROCESS_RIGHTS = 0x0006d3cf#32 ∧
    ZX_DEFAULT_THREAD_RIGHTS = 0x0004d2cf#32 ∧
    ZX_DEFAULT_JOB_RIGHTS = 0x0007dfcf#32 ∧
    ZX_DEFAULT_RESOURCE_RIGHTS = 0x0000804b#32 ∧
    ZX_DEFAULT_SYSTEM_EVENT_LOW_MEMORY_RIGHTS = 0x00004003#32 ∧
    ZX_DEFAULT_STREAM_RIGHTS = 0x0000d0c3#32 ∧
    ZX_DEFAULT_PROFILE_RIGHTS = 0x00088003#32 ∧
    ZX_DEFAULT_IOB_RIGHTS = 0x0000f0ef#32 ∧
    hasRights ZX_DEFAULT_CHANNEL_RIGHTS ZX_RIGHT_DUPLICATE = false ∧
    hasRights ZX_DEFAULT_VMO_RIGHTS ZX_RIGHT_EXECUTE = false ∧
    hasRights ZX_DEFAULT_VMO_RIGHTS (ZX_RIGHT_READ ||| ZX_RIGHT_WRITE ||| ZX_RIGHT_MAP) = true ∧
    hasRights ZX_DEFAULT_VMAR_RIGHTS ZX_RIGHT_MAP = false ∧
    hasRights ZX_DEFAULT_VMAR_RIGHTS ZX_RIGHT_WAIT = false ∧
    ZX_ROOT_VMAR_RIGHTS = 0x0020801f#32 ∧
    hasRights ZX_DEFAULT_PORT_RIGHTS ZX_RIGHT_WAIT = false ∧
    hasRights ZX_DEFAULT_RESOURCE_RIGHTS ZX_RIGHT_WAIT = false ∧
    hasRights ZX_DEFAULT_PROFILE_RIGHTS ZX_RIGHT_WAIT = false := by
  decide

theorem hasRights_refl (r : ZxRights) :
    hasRights r r = true := by
  simp [hasRights]

theorem hasRights_none (r : ZxRights) :
    hasRights r ZX_RIGHT_NONE = true := by
  have hzero : ZX_RIGHT_NONE = 0#32 := by decide
  simp [hasRights, hzero]

/-! ## `ObjType` Bijection on Modeled Types and Waitability -/

theorem objType_roundtrip (t : ObjType) :
    ObjType.ofZxObjType? t.toZxObjType = some t := by
  cases t <;> decide

theorem objType_none_unmodeled :
    ObjType.ofZxObjType? ZX_OBJ_TYPE_NONE = none ∧
    ObjType.ofZxObjType? ZX_OBJ_TYPE_SOCKET = none ∧
    ObjType.ofZxObjType? ZX_OBJ_TYPE_FIFO = none := by
  decide

theorem objType_waitable_matches_wait_right :
    ObjType.port.isWaitable = hasRights ZX_DEFAULT_PORT_RIGHTS ZX_RIGHT_WAIT ∧
    ObjType.vmar.isWaitable = hasRights ZX_DEFAULT_VMAR_RIGHTS ZX_RIGHT_WAIT ∧
    ObjType.resource.isWaitable = hasRights ZX_DEFAULT_RESOURCE_RIGHTS ZX_RIGHT_WAIT ∧
    ObjType.profile.isWaitable = hasRights ZX_DEFAULT_PROFILE_RIGHTS ZX_RIGHT_WAIT ∧
    ObjType.channel.isWaitable = hasRights ZX_DEFAULT_CHANNEL_RIGHTS ZX_RIGHT_WAIT ∧
    ObjType.eventpair.isWaitable = hasRights ZX_DEFAULT_EVENTPAIR_RIGHTS ZX_RIGHT_WAIT ∧
    ObjType.vmo.isWaitable = hasRights ZX_DEFAULT_VMO_RIGHTS ZX_RIGHT_WAIT ∧
    ObjType.process.isWaitable = hasRights ZX_DEFAULT_PROCESS_RIGHTS ZX_RIGHT_WAIT ∧
    ObjType.thread.isWaitable = hasRights ZX_DEFAULT_THREAD_RIGHTS ZX_RIGHT_WAIT ∧
    ObjType.job.isWaitable = hasRights ZX_DEFAULT_JOB_RIGHTS ZX_RIGHT_WAIT ∧
    ObjType.event.isWaitable = hasRights ZX_DEFAULT_EVENT_RIGHTS ZX_RIGHT_WAIT ∧
    ObjType.stream.isWaitable = hasRights ZX_DEFAULT_STREAM_RIGHTS ZX_RIGHT_WAIT ∧
    ObjType.iob.isWaitable = hasRights ZX_DEFAULT_IOB_RIGHTS ZX_RIGHT_WAIT := by
  decide

/-! ## `zxPageAlignUp` Arithmetic Properties -/

theorem zxPageAlignUp_boundary_values :
    zxPageAlignUp 0 = 0 ∧
    zxPageAlignUp 1 = 4096 ∧
    zxPageAlignUp 4095 = 4096 ∧
    zxPageAlignUp 4096 = 4096 ∧
    zxPageAlignUp 4097 = 8192 ∧
    ZX_VMO_MAX_SIZE % ZX_PAGE_SIZE = 0 := by
  decide

theorem zxPageAlignUp_mod_zero (n : Nat) :
    zxPageAlignUp n % ZX_PAGE_SIZE = 0 := by
  unfold zxPageAlignUp ZX_PAGE_SIZE
  exact Nat.mul_mod_left _ 4096

theorem le_zxPageAlignUp (n : Nat) :
    n ≤ zxPageAlignUp n := by
  unfold zxPageAlignUp ZX_PAGE_SIZE
  omega

theorem zxPageAlignUp_lt_add_page (n : Nat) :
    zxPageAlignUp n < n + ZX_PAGE_SIZE := by
  unfold zxPageAlignUp ZX_PAGE_SIZE
  omega

end Sdk.Vx.Tcb.Zircon.Types.Tests
