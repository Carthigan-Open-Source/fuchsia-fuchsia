/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

-- DO NOT EDIT. Generated from FIDL library zx by zither, a Fuchsia
-- platform tool.
-- Definitions only (zero theorems, zero tactics) -- safe for `role = "trusted"`.

module

namespace Sdk.Vx.Tcb.Zircon.Types

@[expose] public section

def libraryName : String := "zx"

/-- AAPCS64 parameter register width (`w0..w7` vs `x0..x7`). -/
inductive RegWidth where
  | w32
  | x64
  deriving DecidableEq, BEq

/-- AAPCS64 argument passing location (`x0..x7` for `0..7`, caller stack `[sp + off]` for `>= 8`). -/
inductive ParamLoc where
  | reg (index : Nat)
  | stack (byteOffset : Nat)
  deriving DecidableEq, BEq

/-- Declarative C-ABI parameter descriptor for one Zircon syscall argument. -/
structure ParamAbi where
  name : String
  rustType : String
  width : RegWidth
  loc : ParamLoc
  deriving DecidableEq, BEq

/-- Declarative C-ABI field descriptor for a representable Zircon struct. -/
structure StructFieldAbi where
  rustName : String
  rustType : String
  offset : Nat
  size : Nat
  deriving DecidableEq, BEq

/-- Declarative C-ABI layout descriptor for a representable Zircon struct. -/
structure StructAbi where
  irName : String
  rustName : String
  aliasName : String
  size : Nat
  alignment : Nat
  fields : List StructFieldAbi
  deriving DecidableEq, BEq

/-- Syscall ABI category matching `zither`'s `SyscallCategory`. -/
inductive SyscallCategory where
  | basic
  | internal
  | next
  | testCategory1
  | testCategory2
  deriving DecidableEq, BEq

/-- Declarative Zircon vDSO syscall ABI descriptor generated from `zx.fidl.json`. -/
structure SyscallAbi where
  cName : String
  shortSuffix : String
  upperName : String
  slot : Nat
  params : List ParamAbi
  rustRet : String
  category : SyscallCategory
  isVdsocall : Bool
  isConst : Bool
  isTestonly : Bool
  noreturn : Bool
  blocking : Bool
  deriving DecidableEq, BEq

/-- Convert a signed Zircon status integer to two's-complement `BitVec 32`. -/
def zxErrOfInt (n : Int) : BitVec 32 :=
  BitVec.ofInt 32 n

/-! ## Scalar, Bits, and Enum Type Aliases -/

abbrev ZxFutex := BitVec 32
abbrev ZxPacketType := BitVec 32
abbrev ZxRsrcFlags := BitVec 32
abbrev ZxRsrcSystemBase := BitVec 64
abbrev ZxSystemEventType := BitVec 32
abbrev ZxSystemMemoryStallType := BitVec 32
abbrev ZxVaddr := BitVec 64
abbrev ZxPaddr := BitVec 64
abbrev ZxGpaddr := BitVec 64
abbrev ZxVmOption := BitVec 32
abbrev ZxStatus := BitVec 32
abbrev ZxResult := BitVec 32
abbrev ZxTime := BitVec 64
abbrev ZxInstantMono := BitVec 64
abbrev ZxInstantBoot := BitVec 64
abbrev ZxTicks := BitVec 64
abbrev ZxInstantMonoTicks := BitVec 64
abbrev ZxInstantBootTicks := BitVec 64
abbrev ZxDuration := BitVec 64
abbrev ZxDurationMono := BitVec 64
abbrev ZxDurationBoot := BitVec 64
abbrev ZxKoid := BitVec 64
abbrev ZxOff := BitVec 64
abbrev ZxSignals := BitVec 32
abbrev ZxHandle := BitVec 32
abbrev ZxIobAllocateIdOptions := BitVec 32
abbrev ZxIobWriteOptions := BitVec 64
abbrev ZxRights := BitVec 32
abbrev ZxSystemSuspendOption := BitVec 64
abbrev ZxSystemWakeReportEntryFlag := BitVec 32
abbrev ZxHandleOp := BitVec 32
abbrev ZxClock := BitVec 32
abbrev ZxDebugSuspendPolicy := BitVec 32
abbrev ZxRsrcKind := BitVec 32
abbrev ZxStreamSeekOrigin := BitVec 32
abbrev ZxCpuPerfLimitType := BitVec 32
abbrev ZxObjType := BitVec 32

/-! ## Constants (`const_declarations`) -/

def ZX_CHANNEL_READ_MAY_DISCARD : BitVec 32 := BitVec.ofNat 32 1
def ZX_CHANNEL_WRITE_USE_IOVEC : BitVec 32 := BitVec.ofNat 32 2
def ZX_CHANNEL_MAX_MSG_IOVECS : BitVec 32 := BitVec.ofNat 32 8192
def ZX_CHANNEL_READABLE : ZxSignals := BitVec.ofNat 32 1
def ZX_CHANNEL_WRITABLE : ZxSignals := BitVec.ofNat 32 2
def ZX_CHANNEL_PEER_CLOSED : ZxSignals := BitVec.ofNat 32 4
def ZX_CPRNG_DRAW_MAX_LEN : Nat := 256
def ZX_CPRNG_ADD_ENTROPY_MAX_LEN : Nat := 256
def ZX_LOG_RECORD_MAX : Nat := 256
def ZX_OK : ZxResult := BitVec.ofNat 32 0
def ZX_ERR_INTERNAL : ZxStatus := BitVec.ofInt 32 (-1)
def ZX_ERR_NOT_SUPPORTED : ZxStatus := BitVec.ofInt 32 (-2)
def ZX_ERR_NO_RESOURCES : ZxStatus := BitVec.ofInt 32 (-3)
def ZX_ERR_NO_MEMORY : ZxStatus := BitVec.ofInt 32 (-4)
def ZX_ERR_INTERNAL_INTR_RETRY : ZxStatus := BitVec.ofInt 32 (-6)
def ZX_ERR_INVALID_ARGS : ZxStatus := BitVec.ofInt 32 (-10)
def ZX_ERR_BAD_HANDLE : ZxStatus := BitVec.ofInt 32 (-11)
def ZX_ERR_WRONG_TYPE : ZxStatus := BitVec.ofInt 32 (-12)
def ZX_ERR_BAD_SYSCALL : ZxStatus := BitVec.ofInt 32 (-13)
def ZX_ERR_OUT_OF_RANGE : ZxStatus := BitVec.ofInt 32 (-14)
def ZX_ERR_BUFFER_TOO_SMALL : ZxStatus := BitVec.ofInt 32 (-15)
def ZX_ERR_BAD_STATE : ZxStatus := BitVec.ofInt 32 (-20)
def ZX_ERR_TIMED_OUT : ZxStatus := BitVec.ofInt 32 (-21)
def ZX_ERR_SHOULD_WAIT : ZxStatus := BitVec.ofInt 32 (-22)
def ZX_ERR_CANCELED : ZxStatus := BitVec.ofInt 32 (-23)
def ZX_ERR_PEER_CLOSED : ZxStatus := BitVec.ofInt 32 (-24)
def ZX_ERR_NOT_FOUND : ZxStatus := BitVec.ofInt 32 (-25)
def ZX_ERR_ALREADY_EXISTS : ZxStatus := BitVec.ofInt 32 (-26)
def ZX_ERR_ALREADY_BOUND : ZxStatus := BitVec.ofInt 32 (-27)
def ZX_ERR_UNAVAILABLE : ZxStatus := BitVec.ofInt 32 (-28)
def ZX_ERR_ACCESS_DENIED : ZxStatus := BitVec.ofInt 32 (-30)
def ZX_ERR_IO : ZxStatus := BitVec.ofInt 32 (-40)
def ZX_ERR_IO_REFUSED : ZxStatus := BitVec.ofInt 32 (-41)
def ZX_ERR_IO_DATA_INTEGRITY : ZxStatus := BitVec.ofInt 32 (-42)
def ZX_ERR_IO_DATA_LOSS : ZxStatus := BitVec.ofInt 32 (-43)
def ZX_ERR_IO_NOT_PRESENT : ZxStatus := BitVec.ofInt 32 (-44)
def ZX_ERR_IO_OVERRUN : ZxStatus := BitVec.ofInt 32 (-45)
def ZX_ERR_IO_MISSED_DEADLINE : ZxStatus := BitVec.ofInt 32 (-46)
def ZX_ERR_IO_INVALID : ZxStatus := BitVec.ofInt 32 (-47)
def ZX_ERR_BAD_PATH : ZxStatus := BitVec.ofInt 32 (-50)
def ZX_ERR_NOT_DIR : ZxStatus := BitVec.ofInt 32 (-51)
def ZX_ERR_NOT_FILE : ZxStatus := BitVec.ofInt 32 (-52)
def ZX_ERR_FILE_BIG : ZxStatus := BitVec.ofInt 32 (-53)
def ZX_ERR_NO_SPACE : ZxStatus := BitVec.ofInt 32 (-54)
def ZX_ERR_NOT_EMPTY : ZxStatus := BitVec.ofInt 32 (-55)
def ZX_ERR_STOP : ZxStatus := BitVec.ofInt 32 (-60)
def ZX_ERR_NEXT : ZxStatus := BitVec.ofInt 32 (-61)
def ZX_ERR_ASYNC : ZxStatus := BitVec.ofInt 32 (-62)
def ZX_ERR_PROTOCOL_NOT_SUPPORTED : ZxStatus := BitVec.ofInt 32 (-70)
def ZX_ERR_ADDRESS_UNREACHABLE : ZxStatus := BitVec.ofInt 32 (-71)
def ZX_ERR_ADDRESS_IN_USE : ZxStatus := BitVec.ofInt 32 (-72)
def ZX_ERR_NOT_CONNECTED : ZxStatus := BitVec.ofInt 32 (-73)
def ZX_ERR_CONNECTION_REFUSED : ZxStatus := BitVec.ofInt 32 (-74)
def ZX_ERR_CONNECTION_RESET : ZxStatus := BitVec.ofInt 32 (-75)
def ZX_ERR_CONNECTION_ABORTED : ZxStatus := BitVec.ofInt 32 (-76)
def ZX_ERR_INTERNAL_INTR_KILLED : ZxStatus := BitVec.ofInt 32 (-502)
def ZX_ERR_INTERNAL_INTR_SWAP_RESTART : ZxStatus := BitVec.ofInt 32 (-503)
def ZX_EVENT_SIGNALED : ZxSignals := BitVec.ofNat 32 8
def ZX_DEFAULT_EVENTPAIR_RIGHTS : ZxRights := BitVec.ofNat 32 61443
def ZX_EVENTPAIR_PEER_CLOSED : ZxSignals := BitVec.ofNat 32 4
def ZX_EVENTPAIR_SIGNALED : ZxSignals := BitVec.ofNat 32 8
def ZX_DEFAULT_IOB_RIGHTS : ZxRights := BitVec.ofNat 32 61679
def ZX_IOB_PEER_CLOSED : ZxSignals := BitVec.ofNat 32 4
def ZX_IOMMU_MAX_DESC_LEN : Nat := 4096
def ZX_DEFAULT_JOB_RIGHTS : ZxRights := BitVec.ofNat 32 516047
def ZX_JOB_CRITICAL_PROCESS_RETCODE_NONZERO : BitVec 32 := BitVec.ofNat 32 1
def ZX_JOB_TERMINATED : ZxSignals := BitVec.ofNat 32 8
def ZX_JOB_NO_JOBS : ZxSignals := BitVec.ofNat 32 16
def ZX_JOB_NO_PROCESSES : ZxSignals := BitVec.ofNat 32 32
def ZX_WAIT_MANY_MAX_ITEMS : Nat := 64
def ZX_PROP_NAME : BitVec 32 := BitVec.ofNat 32 3
def ZX_PROP_PROCESS_DEBUG_ADDR : BitVec 32 := BitVec.ofNat 32 5
def ZX_PROP_PROCESS_VDSO_BASE_ADDRESS : BitVec 32 := BitVec.ofNat 32 6
def ZX_PROP_PROCESS_BREAK_ON_LOAD : BitVec 32 := BitVec.ofNat 32 7
def ZX_PROP_PROCESS_HW_TRACE_CONTEXT_ID : BitVec 32 := BitVec.ofNat 32 8
def ZX_PROP_SOCKET_RX_THRESHOLD : BitVec 32 := BitVec.ofNat 32 12
def ZX_PROP_SOCKET_TX_THRESHOLD : BitVec 32 := BitVec.ofNat 32 13
def ZX_PROP_JOB_KILL_ON_OOM : BitVec 32 := BitVec.ofNat 32 15
def ZX_PROP_EXCEPTION_STATE : BitVec 32 := BitVec.ofNat 32 16
def ZX_PROP_VMO_CONTENT_SIZE : BitVec 32 := BitVec.ofNat 32 17
def ZX_PROP_EXCEPTION_STRATEGY : BitVec 32 := BitVec.ofNat 32 18
def ZX_PROP_STREAM_MODE_APPEND : BitVec 32 := BitVec.ofNat 32 19
def ZX_DEFAULT_PORT_RIGHTS : ZxRights := BitVec.ofNat 32 32783
def ZX_WAIT_ASYNC_ONCE : BitVec 32 := BitVec.ofNat 32 0
def ZX_WAIT_ASYNC_TIMESTAMP : BitVec 32 := BitVec.ofNat 32 1
def ZX_WAIT_ASYNC_EDGE : BitVec 32 := BitVec.ofNat 32 2
def ZX_WAIT_ASYNC_BOOT_TIMESTAMP : BitVec 32 := BitVec.ofNat 32 4
def ZX_PORT_BIND_TO_INTERRUPT : BitVec 32 := BitVec.ofNat 32 1
def ZX_PKT_TYPE_USER : ZxPacketType := BitVec.ofNat 32 0
def ZX_PKT_TYPE_SIGNAL_ONE : ZxPacketType := BitVec.ofNat 32 1
def ZX_PKT_TYPE_GUEST_BELL : ZxPacketType := BitVec.ofNat 32 3
def ZX_PKT_TYPE_GUEST_MEM : ZxPacketType := BitVec.ofNat 32 4
def ZX_PKT_TYPE_GUEST_IO : ZxPacketType := BitVec.ofNat 32 5
def ZX_PKT_TYPE_GUEST_VCPU : ZxPacketType := BitVec.ofNat 32 6
def ZX_PKT_TYPE_INTERRUPT : ZxPacketType := BitVec.ofNat 32 7
def ZX_PKT_TYPE_PAGE_REQUEST : ZxPacketType := BitVec.ofNat 32 9
def ZX_DEFAULT_PROCESS_RIGHTS : ZxRights := BitVec.ofNat 32 447439
def ZX_PROCESS_SHARED : BitVec 32 := BitVec.ofNat 32 1
def ZX_PROCESS_TERMINATED : ZxSignals := BitVec.ofNat 32 8
def ZX_PRIORITY_LOWEST : Int := 0
def ZX_PRIORITY_LOW : Int := 8
def ZX_PRIORITY_DEFAULT : Int := 16
def ZX_PRIORITY_HIGH : Int := 24
def ZX_PRIORITY_HIGHEST : Int := 31
def ZX_DEFAULT_PROFILE_RIGHTS : ZxRights := BitVec.ofNat 32 557059
def ZX_PROFILE_INFO_FLAG_PRIORITY : BitVec 32 := BitVec.ofNat 32 1
def ZX_PROFILE_INFO_FLAG_CPU_MASK : BitVec 32 := BitVec.ofNat 32 2
def ZX_PROFILE_INFO_FLAG_DEADLINE : BitVec 32 := BitVec.ofNat 32 4
def ZX_PROFILE_INFO_FLAG_NO_INHERIT : BitVec 32 := BitVec.ofNat 32 8
def ZX_PROFILE_INFO_FLAG_MEMORY_PRIORITY : BitVec 32 := BitVec.ofNat 32 16
def ZX_PROFILE_INFO_FLAG_CRITICAL : BitVec 32 := BitVec.ofNat 32 32
def ZX_DEFAULT_RESOURCE_RIGHTS : ZxRights := BitVec.ofNat 32 32843
def ZX_RSRC_KIND_COUNT : BitVec 32 := BitVec.ofNat 32 6
def ZX_RSRC_FLAG_EXCLUSIVE : ZxRsrcFlags := BitVec.ofNat 32 65536
def ZX_RSRC_FLAGS_MASK : ZxRsrcFlags := BitVec.ofNat 32 65536
def ZX_RSRC_SYSTEM_HYPERVISOR_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 0
def ZX_RSRC_SYSTEM_VMEX_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 1
def ZX_RSRC_SYSTEM_DEBUG_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 2
def ZX_RSRC_SYSTEM_INFO_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 3
def ZX_RSRC_SYSTEM_CPU_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 4
def ZX_RSRC_SYSTEM_POWER_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 5
def ZX_RSRC_SYSTEM_ENERGY_INFO_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 7
def ZX_RSRC_SYSTEM_IOMMU_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 8
def ZX_RSRC_SYSTEM_PROFILE_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 10
def ZX_RSRC_SYSTEM_MSI_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 11
def ZX_RSRC_SYSTEM_DEBUGLOG_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 12
def ZX_RSRC_SYSTEM_STALL_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 13
def ZX_RSRC_SYSTEM_TRACING_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 14
def ZX_RSRC_SYSTEM_SAMPLING_BASE : ZxRsrcSystemBase := BitVec.ofNat 64 15
def ZX_RSRC_SYSTEM_COUNT : ZxRsrcSystemBase := BitVec.ofNat 64 16
def ZX_RIGHTS_BASIC : ZxRights := BitVec.ofNat 32 49155
def ZX_RIGHTS_IO : ZxRights := BitVec.ofNat 32 12
def ZX_RIGHTS_PROPERTY : ZxRights := BitVec.ofNat 32 192
def ZX_RIGHTS_POLICY : ZxRights := BitVec.ofNat 32 3072
def ZX_DEFAULT_CHANNEL_RIGHTS : ZxRights := BitVec.ofNat 32 61454
def ZX_DEFAULT_EVENT_RIGHTS : ZxRights := BitVec.ofNat 32 53251
def ZX_SAMPLER_MIN_PERIOD : ZxDuration := BitVec.ofNat 64 10000
def ZX_SAMPLER_MAX_BUFFER_SIZE : Nat := 1073741824
def ZX_DEFAULT_STREAM_RIGHTS : ZxRights := BitVec.ofNat 32 53443
def ZX_STREAM_MODE_READ : BitVec 32 := BitVec.ofNat 32 1
def ZX_STREAM_MODE_WRITE : BitVec 32 := BitVec.ofNat 32 2
def ZX_STREAM_MODE_APPEND : BitVec 32 := BitVec.ofNat 32 4
def ZX_STREAM_CREATE_MASK : BitVec 32 := BitVec.ofNat 32 7
def ZX_STREAM_APPEND : BitVec 32 := BitVec.ofNat 32 1
def ZX_DEFAULT_SYSTEM_EVENT_LOW_MEMORY_RIGHTS : ZxRights := BitVec.ofNat 32 16387
def ZX_DEFAULT_SYSTEM_MEMORY_STALL_EVENT_RIGHTS : ZxRights := BitVec.ofNat 32 16387
def ZX_SYSTEM_EVENT_OUT_OF_MEMORY : ZxSystemEventType := BitVec.ofNat 32 1
def ZX_SYSTEM_EVENT_MEMORY_PRESSURE_CRITICAL : ZxSystemEventType := BitVec.ofNat 32 2
def ZX_SYSTEM_EVENT_MEMORY_PRESSURE_WARNING : ZxSystemEventType := BitVec.ofNat 32 3
def ZX_SYSTEM_EVENT_MEMORY_PRESSURE_NORMAL : ZxSystemEventType := BitVec.ofNat 32 4
def ZX_SYSTEM_EVENT_IMMINENT_OUT_OF_MEMORY : ZxSystemEventType := BitVec.ofNat 32 5
def ZX_SYSTEM_MEMORY_STALL_SOME : ZxSystemMemoryStallType := BitVec.ofNat 32 0
def ZX_SYSTEM_MEMORY_STALL_FULL : ZxSystemMemoryStallType := BitVec.ofNat 32 1
def ZX_TASK_TERMINATED : ZxSignals := BitVec.ofNat 32 8
def ZX_DEFAULT_THREAD_RIGHTS : ZxRights := BitVec.ofNat 32 316111
def ZX_THREAD_TERMINATED : ZxSignals := BitVec.ofNat 32 8
def ZX_THREAD_RUNNING : ZxSignals := BitVec.ofNat 32 16
def ZX_THREAD_SUSPENDED : ZxSignals := BitVec.ofNat 32 32
def ZX_HANDLE_INVALID : BitVec 32 := BitVec.ofNat 32 0
def ZX_TIME_INFINITE : ZxTime := BitVec.ofNat 64 9223372036854775807
def ZX_TIME_INFINITE_PAST : ZxTime := BitVec.ofInt 64 (-9223372036854775808)
def ZX_KOID_INVALID : ZxKoid := BitVec.ofNat 64 0
def ZX_KOID_KERNEL : ZxKoid := BitVec.ofNat 64 1
def ZX_KOID_FIRST : ZxKoid := BitVec.ofNat 64 1024
def ZX_SIGNAL_NONE : ZxSignals := BitVec.ofNat 32 0
def ZX_SIGNAL_HANDLE_CLOSED : ZxSignals := BitVec.ofNat 32 8388608
def ZX_USER_SIGNAL_0 : ZxSignals := BitVec.ofNat 32 16777216
def ZX_USER_SIGNAL_1 : ZxSignals := BitVec.ofNat 32 33554432
def ZX_USER_SIGNAL_2 : ZxSignals := BitVec.ofNat 32 67108864
def ZX_USER_SIGNAL_3 : ZxSignals := BitVec.ofNat 32 134217728
def ZX_USER_SIGNAL_4 : ZxSignals := BitVec.ofNat 32 268435456
def ZX_USER_SIGNAL_5 : ZxSignals := BitVec.ofNat 32 536870912
def ZX_USER_SIGNAL_6 : ZxSignals := BitVec.ofNat 32 1073741824
def ZX_USER_SIGNAL_7 : ZxSignals := BitVec.ofNat 32 2147483648
def ZX_USER_SIGNAL_ALL : ZxSignals := BitVec.ofNat 32 4278190080
def ZX_CPU_SET_MAX_CPUS : Nat := 512
def ZX_CPU_SET_BITS_PER_WORD : Nat := 64
def ZX_DEFAULT_VMAR_RIGHTS : ZxRights := BitVec.ofNat 32 2129923
def ZX_VM_PERM_READ : ZxVmOption := BitVec.ofNat 32 1
def ZX_VM_PERM_WRITE : ZxVmOption := BitVec.ofNat 32 2
def ZX_VM_PERM_EXECUTE : ZxVmOption := BitVec.ofNat 32 4
def ZX_VM_COMPACT : ZxVmOption := BitVec.ofNat 32 8
def ZX_VM_SPECIFIC : ZxVmOption := BitVec.ofNat 32 16
def ZX_VM_SPECIFIC_OVERWRITE : ZxVmOption := BitVec.ofNat 32 32
def ZX_VM_CAN_MAP_SPECIFIC : ZxVmOption := BitVec.ofNat 32 64
def ZX_VM_CAN_MAP_READ : ZxVmOption := BitVec.ofNat 32 128
def ZX_VM_CAN_MAP_WRITE : ZxVmOption := BitVec.ofNat 32 256
def ZX_VM_CAN_MAP_EXECUTE : ZxVmOption := BitVec.ofNat 32 512
def ZX_VM_MAP_RANGE : ZxVmOption := BitVec.ofNat 32 1024
def ZX_VM_REQUIRE_NON_RESIZABLE : ZxVmOption := BitVec.ofNat 32 2048
def ZX_VM_ALLOW_FAULTS : ZxVmOption := BitVec.ofNat 32 4096
def ZX_VM_OFFSET_IS_UPPER_LIMIT : ZxVmOption := BitVec.ofNat 32 8192
def ZX_VM_PERM_READ_IF_XOM_UNSUPPORTED : ZxVmOption := BitVec.ofNat 32 16384
def ZX_VM_FAULT_BEYOND_STREAM_SIZE : ZxVmOption := BitVec.ofNat 32 32768
def ZX_VM_ALIGN_BASE : BitVec 32 := BitVec.ofNat 32 24
def ZX_DEFAULT_VMO_RIGHTS : ZxRights := BitVec.ofNat 32 53487
def ZX_VMO_RESIZABLE : BitVec 32 := BitVec.ofNat 32 2
def ZX_VMO_DISCARDABLE : BitVec 32 := BitVec.ofNat 32 4
def ZX_VMO_TRAP_DIRTY : BitVec 32 := BitVec.ofNat 32 8
def ZX_VMO_UNBOUNDED : BitVec 32 := BitVec.ofNat 32 16
def ZX_VMO_CHILD_SNAPSHOT : BitVec 32 := BitVec.ofNat 32 1
def ZX_VMO_CHILD_RESIZABLE : BitVec 32 := BitVec.ofNat 32 4
def ZX_VMO_CHILD_SLICE : BitVec 32 := BitVec.ofNat 32 8
def ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE : BitVec 32 := BitVec.ofNat 32 16
def ZX_VMO_CHILD_NO_WRITE : BitVec 32 := BitVec.ofNat 32 32
def ZX_VMO_CHILD_REFERENCE : BitVec 32 := BitVec.ofNat 32 64
def ZX_VMO_CHILD_SNAPSHOT_MODIFIED : BitVec 32 := BitVec.ofNat 32 128
def ZX_VMO_ZERO_CHILDREN : ZxSignals := BitVec.ofNat 32 8
def ZX_CHANNEL_MAX_MSG_BYTES : Nat := 65536
def ZX_CHANNEL_MAX_MSG_HANDLES : Nat := 64
def ZX_IOB_MAX_REGIONS : Nat := 64
def ZX_MAX_NAME_LEN : Nat := 32
def ZX_MAX_CPUS : Nat := 512

/-! ## Bits (`zx/Rights`) -/

def ZX_RIGHT_NONE : ZxRights := BitVec.ofNat 32 0
def ZX_RIGHT_DUPLICATE : ZxRights := BitVec.ofNat 32 1
def ZX_RIGHT_TRANSFER : ZxRights := BitVec.ofNat 32 2
def ZX_RIGHT_READ : ZxRights := BitVec.ofNat 32 4
def ZX_RIGHT_WRITE : ZxRights := BitVec.ofNat 32 8
def ZX_RIGHT_EXECUTE : ZxRights := BitVec.ofNat 32 16
def ZX_RIGHT_MAP : ZxRights := BitVec.ofNat 32 32
def ZX_RIGHT_GET_PROPERTY : ZxRights := BitVec.ofNat 32 64
def ZX_RIGHT_SET_PROPERTY : ZxRights := BitVec.ofNat 32 128
def ZX_RIGHT_ENUMERATE : ZxRights := BitVec.ofNat 32 256
def ZX_RIGHT_DESTROY : ZxRights := BitVec.ofNat 32 512
def ZX_RIGHT_SET_POLICY : ZxRights := BitVec.ofNat 32 1024
def ZX_RIGHT_GET_POLICY : ZxRights := BitVec.ofNat 32 2048
def ZX_RIGHT_SIGNAL : ZxRights := BitVec.ofNat 32 4096
def ZX_RIGHT_SIGNAL_PEER : ZxRights := BitVec.ofNat 32 8192
def ZX_RIGHT_WAIT : ZxRights := BitVec.ofNat 32 16384
def ZX_RIGHT_INSPECT : ZxRights := BitVec.ofNat 32 32768
def ZX_RIGHT_MANAGE_JOB : ZxRights := BitVec.ofNat 32 65536
def ZX_RIGHT_MANAGE_PROCESS : ZxRights := BitVec.ofNat 32 131072
def ZX_RIGHT_MANAGE_THREAD : ZxRights := BitVec.ofNat 32 262144
def ZX_RIGHT_APPLY_PROFILE : ZxRights := BitVec.ofNat 32 524288
def ZX_RIGHT_MANAGE_SOCKET : ZxRights := BitVec.ofNat 32 1048576
def ZX_RIGHT_OP_CHILDREN : ZxRights := BitVec.ofNat 32 2097152
def ZX_RIGHT_RESIZE : ZxRights := BitVec.ofNat 32 4194304
def ZX_RIGHT_ATTACH_VMO : ZxRights := BitVec.ofNat 32 8388608
def ZX_RIGHT_MANAGE_VMO : ZxRights := BitVec.ofNat 32 16777216
def ZX_RIGHT_SAME_RIGHTS : ZxRights := BitVec.ofNat 32 2147483648

/-- Returns `true` iff `rights` contains all bits in `required`. -/
def hasRights (rights required : ZxRights) : Bool :=
  (rights &&& required) == required

/-! ## Bits (`zx/SystemSuspendOption`) -/

def ZX_SYSTEM_SUSPEND_OPTION_DISCARD : ZxSystemSuspendOption := BitVec.ofNat 64 1
def ZX_SYSTEM_SUSPEND_OPTION_REPORT_ONLY : ZxSystemSuspendOption := BitVec.ofNat 64 2
def ZX_SYSTEM_SUSPEND_OPTION_DEEP : ZxSystemSuspendOption := BitVec.ofNat 64 4

/-! ## Bits (`zx/SystemWakeReportEntryFlag`) -/

def ZX_SYSTEM_WAKE_REPORT_ENTRY_FLAG_SIGNALED : ZxSystemWakeReportEntryFlag := BitVec.ofNat 32 1
def ZX_SYSTEM_WAKE_REPORT_ENTRY_FLAG_PREVIOUSLY_REPORTED : ZxSystemWakeReportEntryFlag := BitVec.ofNat 32 2

/-! ## Enum (`zx/HandleOp`) -/

def ZX_HANDLE_OP_MOVE : ZxHandleOp := BitVec.ofNat 32 0
def ZX_HANDLE_OP_DUPLICATE : ZxHandleOp := BitVec.ofNat 32 1

/-! ## Enum (`zx/Clock`) -/

def ZX_CLOCK_MONOTONIC : ZxClock := BitVec.ofNat 32 0
def ZX_CLOCK_BOOT : ZxClock := BitVec.ofNat 32 1

/-! ## Enum (`zx/DebugSuspendPolicy`) -/

def ZX_DEBUG_SUSPEND_POLICY_BLOCK : ZxDebugSuspendPolicy := BitVec.ofNat 32 0
def ZX_DEBUG_SUSPEND_POLICY_DISCARD : ZxDebugSuspendPolicy := BitVec.ofNat 32 1

/-! ## Enum (`zx/RsrcKind`) -/

def ZX_RSRC_KIND_MMIO : ZxRsrcKind := BitVec.ofNat 32 0
def ZX_RSRC_KIND_IRQ : ZxRsrcKind := BitVec.ofNat 32 1
def ZX_RSRC_KIND_IOPORT : ZxRsrcKind := BitVec.ofNat 32 2
def ZX_RSRC_KIND_SMC : ZxRsrcKind := BitVec.ofNat 32 4
def ZX_RSRC_KIND_SYSTEM : ZxRsrcKind := BitVec.ofNat 32 5

/-! ## Enum (`zx/StreamSeekOrigin`) -/

def ZX_STREAM_SEEK_ORIGIN_START : ZxStreamSeekOrigin := BitVec.ofNat 32 0
def ZX_STREAM_SEEK_ORIGIN_CURRENT : ZxStreamSeekOrigin := BitVec.ofNat 32 1
def ZX_STREAM_SEEK_ORIGIN_END : ZxStreamSeekOrigin := BitVec.ofNat 32 2

/-! ## Enum (`zx/CpuPerfLimitType`) -/

def ZX_CPU_PERF_LIMIT_TYPE_RATE : ZxCpuPerfLimitType := BitVec.ofNat 32 0
def ZX_CPU_PERF_LIMIT_TYPE_POWER : ZxCpuPerfLimitType := BitVec.ofNat 32 1

/-! ## Enum (`zx/ObjType`) -/

def ZX_OBJ_TYPE_NONE : ZxObjType := BitVec.ofNat 32 0
def ZX_OBJ_TYPE_PROCESS : ZxObjType := BitVec.ofNat 32 1
def ZX_OBJ_TYPE_THREAD : ZxObjType := BitVec.ofNat 32 2
def ZX_OBJ_TYPE_VMO : ZxObjType := BitVec.ofNat 32 3
def ZX_OBJ_TYPE_CHANNEL : ZxObjType := BitVec.ofNat 32 4
def ZX_OBJ_TYPE_EVENT : ZxObjType := BitVec.ofNat 32 5
def ZX_OBJ_TYPE_PORT : ZxObjType := BitVec.ofNat 32 6
def ZX_OBJ_TYPE_INTERRUPT : ZxObjType := BitVec.ofNat 32 9
def ZX_OBJ_TYPE_PCI_DEVICE : ZxObjType := BitVec.ofNat 32 11
def ZX_OBJ_TYPE_LOG : ZxObjType := BitVec.ofNat 32 12
def ZX_OBJ_TYPE_SOCKET : ZxObjType := BitVec.ofNat 32 14
def ZX_OBJ_TYPE_RESOURCE : ZxObjType := BitVec.ofNat 32 15
def ZX_OBJ_TYPE_EVENTPAIR : ZxObjType := BitVec.ofNat 32 16
def ZX_OBJ_TYPE_JOB : ZxObjType := BitVec.ofNat 32 17
def ZX_OBJ_TYPE_VMAR : ZxObjType := BitVec.ofNat 32 18
def ZX_OBJ_TYPE_FIFO : ZxObjType := BitVec.ofNat 32 19
def ZX_OBJ_TYPE_GUEST : ZxObjType := BitVec.ofNat 32 20
def ZX_OBJ_TYPE_VCPU : ZxObjType := BitVec.ofNat 32 21
def ZX_OBJ_TYPE_TIMER : ZxObjType := BitVec.ofNat 32 22
def ZX_OBJ_TYPE_IOMMU : ZxObjType := BitVec.ofNat 32 23
def ZX_OBJ_TYPE_BTI : ZxObjType := BitVec.ofNat 32 24
def ZX_OBJ_TYPE_PROFILE : ZxObjType := BitVec.ofNat 32 25
def ZX_OBJ_TYPE_PMT : ZxObjType := BitVec.ofNat 32 26
def ZX_OBJ_TYPE_SUSPEND_TOKEN : ZxObjType := BitVec.ofNat 32 27
def ZX_OBJ_TYPE_PAGER : ZxObjType := BitVec.ofNat 32 28
def ZX_OBJ_TYPE_EXCEPTION : ZxObjType := BitVec.ofNat 32 29
def ZX_OBJ_TYPE_CLOCK : ZxObjType := BitVec.ofNat 32 30
def ZX_OBJ_TYPE_STREAM : ZxObjType := BitVec.ofNat 32 31
def ZX_OBJ_TYPE_MSI : ZxObjType := BitVec.ofNat 32 32
def ZX_OBJ_TYPE_IOB : ZxObjType := BitVec.ofNat 32 33
def ZX_OBJ_TYPE_COUNTER : ZxObjType := BitVec.ofNat 32 34

/-! ## ABI Struct Layouts (Sizes, Alignments, and Field Offsets/Sizes) -/

def ZX_HANDLE_INFO_SIZE : Nat := 16
def ZX_HANDLE_INFO_ALIGN : Nat := 4
def ZX_HANDLE_INFO_HANDLE_OFFSET : Nat := 0
def ZX_HANDLE_INFO_HANDLE_SIZE : Nat := 4
def ZX_HANDLE_INFO_TY_OFFSET : Nat := 4
def ZX_HANDLE_INFO_TY_SIZE : Nat := 4
def ZX_HANDLE_INFO_RIGHTS_OFFSET : Nat := 8
def ZX_HANDLE_INFO_RIGHTS_SIZE : Nat := 4
def ZX_HANDLE_INFO_UNUSED_OFFSET : Nat := 12
def ZX_HANDLE_INFO_UNUSED_SIZE : Nat := 4
def ZX_HANDLE_DISPOSITION_SIZE : Nat := 20
def ZX_HANDLE_DISPOSITION_ALIGN : Nat := 4
def ZX_HANDLE_DISPOSITION_OPERATION_OFFSET : Nat := 0
def ZX_HANDLE_DISPOSITION_OPERATION_SIZE : Nat := 4
def ZX_HANDLE_DISPOSITION_HANDLE_OFFSET : Nat := 4
def ZX_HANDLE_DISPOSITION_HANDLE_SIZE : Nat := 4
def ZX_HANDLE_DISPOSITION_TYPE_OFFSET : Nat := 8
def ZX_HANDLE_DISPOSITION_TYPE_SIZE : Nat := 4
def ZX_HANDLE_DISPOSITION_RIGHTS_OFFSET : Nat := 12
def ZX_HANDLE_DISPOSITION_RIGHTS_SIZE : Nat := 4
def ZX_HANDLE_DISPOSITION_RESULT_OFFSET : Nat := 16
def ZX_HANDLE_DISPOSITION_RESULT_SIZE : Nat := 4
def ZX_WAIT_ITEM_SIZE : Nat := 12
def ZX_WAIT_ITEM_ALIGN : Nat := 4
def ZX_WAIT_ITEM_HANDLE_OFFSET : Nat := 0
def ZX_WAIT_ITEM_HANDLE_SIZE : Nat := 4
def ZX_WAIT_ITEM_WAITFOR_OFFSET : Nat := 4
def ZX_WAIT_ITEM_WAITFOR_SIZE : Nat := 4
def ZX_WAIT_ITEM_PENDING_OFFSET : Nat := 8
def ZX_WAIT_ITEM_PENDING_SIZE : Nat := 4
def ZX_POWER_DOMAIN_INFO_SIZE : Nat := 72
def ZX_POWER_DOMAIN_INFO_ALIGN : Nat := 8
def ZX_POWER_DOMAIN_INFO_CPUS_OFFSET : Nat := 0
def ZX_POWER_DOMAIN_INFO_CPUS_SIZE : Nat := 64
def ZX_POWER_DOMAIN_INFO_DOMAIN_ID_OFFSET : Nat := 64
def ZX_POWER_DOMAIN_INFO_DOMAIN_ID_SIZE : Nat := 4
def ZX_POWER_DOMAIN_INFO_IDLE_POWER_LEVELS_OFFSET : Nat := 68
def ZX_POWER_DOMAIN_INFO_IDLE_POWER_LEVELS_SIZE : Nat := 1
def ZX_POWER_DOMAIN_INFO_ACTIVE_POWER_LEVELS_OFFSET : Nat := 69
def ZX_POWER_DOMAIN_INFO_ACTIVE_POWER_LEVELS_SIZE : Nat := 1
def ZX_POWER_DOMAIN_INFO_PADDING1_OFFSET : Nat := 70
def ZX_POWER_DOMAIN_INFO_PADDING1_SIZE : Nat := 2
def ZX_PACKET_SIGNAL_SIZE : Nat := 32
def ZX_PACKET_SIGNAL_ALIGN : Nat := 8
def ZX_PACKET_SIGNAL_TRIGGER_OFFSET : Nat := 0
def ZX_PACKET_SIGNAL_TRIGGER_SIZE : Nat := 4
def ZX_PACKET_SIGNAL_OBSERVED_OFFSET : Nat := 4
def ZX_PACKET_SIGNAL_OBSERVED_SIZE : Nat := 4
def ZX_PACKET_SIGNAL_COUNT_OFFSET : Nat := 8
def ZX_PACKET_SIGNAL_COUNT_SIZE : Nat := 8
def ZX_PACKET_SIGNAL_TIMESTAMP_OFFSET : Nat := 16
def ZX_PACKET_SIGNAL_TIMESTAMP_SIZE : Nat := 8
def ZX_PACKET_SIGNAL_RESERVED1_OFFSET : Nat := 24
def ZX_PACKET_SIGNAL_RESERVED1_SIZE : Nat := 8
def ZX_PACKET_GUEST_BELL_SIZE : Nat := 32
def ZX_PACKET_GUEST_BELL_ALIGN : Nat := 8
def ZX_PACKET_GUEST_BELL_ADDR_OFFSET : Nat := 0
def ZX_PACKET_GUEST_BELL_ADDR_SIZE : Nat := 8
def ZX_PACKET_GUEST_BELL_RESERVED0_OFFSET : Nat := 8
def ZX_PACKET_GUEST_BELL_RESERVED0_SIZE : Nat := 8
def ZX_PACKET_GUEST_BELL_RESERVED1_OFFSET : Nat := 16
def ZX_PACKET_GUEST_BELL_RESERVED1_SIZE : Nat := 8
def ZX_PACKET_GUEST_BELL_RESERVED2_OFFSET : Nat := 24
def ZX_PACKET_GUEST_BELL_RESERVED2_SIZE : Nat := 8
def ZX_PACKET_INTERRUPT_SIZE : Nat := 32
def ZX_PACKET_INTERRUPT_ALIGN : Nat := 8
def ZX_PACKET_INTERRUPT_TIMESTAMP_OFFSET : Nat := 0
def ZX_PACKET_INTERRUPT_TIMESTAMP_SIZE : Nat := 8
def ZX_PACKET_INTERRUPT_RESERVED0_OFFSET : Nat := 8
def ZX_PACKET_INTERRUPT_RESERVED0_SIZE : Nat := 8
def ZX_PACKET_INTERRUPT_RESERVED1_OFFSET : Nat := 16
def ZX_PACKET_INTERRUPT_RESERVED1_SIZE : Nat := 8
def ZX_PACKET_INTERRUPT_RESERVED2_OFFSET : Nat := 24
def ZX_PACKET_INTERRUPT_RESERVED2_SIZE : Nat := 8
def ZX_PACKET_PAGE_REQUEST_SIZE : Nat := 32
def ZX_PACKET_PAGE_REQUEST_ALIGN : Nat := 8
def ZX_PACKET_PAGE_REQUEST_COMMAND_OFFSET : Nat := 0
def ZX_PACKET_PAGE_REQUEST_COMMAND_SIZE : Nat := 2
def ZX_PACKET_PAGE_REQUEST_FLAGS_OFFSET : Nat := 2
def ZX_PACKET_PAGE_REQUEST_FLAGS_SIZE : Nat := 2
def ZX_PACKET_PAGE_REQUEST_RESERVED0_OFFSET : Nat := 4
def ZX_PACKET_PAGE_REQUEST_RESERVED0_SIZE : Nat := 4
def ZX_PACKET_PAGE_REQUEST_OFFSET_OFFSET : Nat := 8
def ZX_PACKET_PAGE_REQUEST_OFFSET_SIZE : Nat := 8
def ZX_PACKET_PAGE_REQUEST_LENGTH_OFFSET : Nat := 16
def ZX_PACKET_PAGE_REQUEST_LENGTH_SIZE : Nat := 8
def ZX_PACKET_PAGE_REQUEST_RESERVED1_OFFSET : Nat := 24
def ZX_PACKET_PAGE_REQUEST_RESERVED1_SIZE : Nat := 8
def ZX_SCHED_DEADLINE_PARAMS_SIZE : Nat := 24
def ZX_SCHED_DEADLINE_PARAMS_ALIGN : Nat := 8
def ZX_SCHED_DEADLINE_PARAMS_CAPACITY_OFFSET : Nat := 0
def ZX_SCHED_DEADLINE_PARAMS_CAPACITY_SIZE : Nat := 8
def ZX_SCHED_DEADLINE_PARAMS_RELATIVE_DEADLINE_OFFSET : Nat := 8
def ZX_SCHED_DEADLINE_PARAMS_RELATIVE_DEADLINE_SIZE : Nat := 8
def ZX_SCHED_DEADLINE_PARAMS_PERIOD_OFFSET : Nat := 16
def ZX_SCHED_DEADLINE_PARAMS_PERIOD_SIZE : Nat := 8
def ZX_SAMPLER_CONFIG_SIZE : Nat := 16
def ZX_SAMPLER_CONFIG_ALIGN : Nat := 8
def ZX_SAMPLER_CONFIG_PERIOD_OFFSET : Nat := 0
def ZX_SAMPLER_CONFIG_PERIOD_SIZE : Nat := 8
def ZX_SAMPLER_CONFIG_BUFFER_SIZE_OFFSET : Nat := 8
def ZX_SAMPLER_CONFIG_BUFFER_SIZE_SIZE : Nat := 8
def ZX_SMC_PARAMETERS_SIZE : Nat := 64
def ZX_SMC_PARAMETERS_ALIGN : Nat := 8
def ZX_SMC_PARAMETERS_FUNC_ID_OFFSET : Nat := 0
def ZX_SMC_PARAMETERS_FUNC_ID_SIZE : Nat := 4
def ZX_SMC_PARAMETERS_ARG1_OFFSET : Nat := 8
def ZX_SMC_PARAMETERS_ARG1_SIZE : Nat := 8
def ZX_SMC_PARAMETERS_ARG2_OFFSET : Nat := 16
def ZX_SMC_PARAMETERS_ARG2_SIZE : Nat := 8
def ZX_SMC_PARAMETERS_ARG3_OFFSET : Nat := 24
def ZX_SMC_PARAMETERS_ARG3_SIZE : Nat := 8
def ZX_SMC_PARAMETERS_ARG4_OFFSET : Nat := 32
def ZX_SMC_PARAMETERS_ARG4_SIZE : Nat := 8
def ZX_SMC_PARAMETERS_ARG5_OFFSET : Nat := 40
def ZX_SMC_PARAMETERS_ARG5_SIZE : Nat := 8
def ZX_SMC_PARAMETERS_ARG6_OFFSET : Nat := 48
def ZX_SMC_PARAMETERS_ARG6_SIZE : Nat := 8
def ZX_SMC_PARAMETERS_CLIENT_ID_OFFSET : Nat := 56
def ZX_SMC_PARAMETERS_CLIENT_ID_SIZE : Nat := 2
def ZX_SMC_PARAMETERS_SECURE_OS_ID_OFFSET : Nat := 58
def ZX_SMC_PARAMETERS_SECURE_OS_ID_SIZE : Nat := 2
def ZX_SMC_RESULT_SIZE : Nat := 40
def ZX_SMC_RESULT_ALIGN : Nat := 8
def ZX_SMC_RESULT_ARG0_OFFSET : Nat := 0
def ZX_SMC_RESULT_ARG0_SIZE : Nat := 8
def ZX_SMC_RESULT_ARG1_OFFSET : Nat := 8
def ZX_SMC_RESULT_ARG1_SIZE : Nat := 8
def ZX_SMC_RESULT_ARG2_OFFSET : Nat := 16
def ZX_SMC_RESULT_ARG2_SIZE : Nat := 8
def ZX_SMC_RESULT_ARG3_OFFSET : Nat := 24
def ZX_SMC_RESULT_ARG3_SIZE : Nat := 8
def ZX_SMC_RESULT_ARG6_OFFSET : Nat := 32
def ZX_SMC_RESULT_ARG6_SIZE : Nat := 8
def ZX_IOVEC_SIZE : Nat := 16
def ZX_IOVEC_ALIGN : Nat := 8
def ZX_IOVEC_BUFFER_OFFSET : Nat := 0
def ZX_IOVEC_BUFFER_SIZE : Nat := 8
def ZX_IOVEC_CAPACITY_OFFSET : Nat := 8
def ZX_IOVEC_CAPACITY_SIZE : Nat := 8
def ZX_WAKE_SOURCE_REPORT_ENTRY_SIZE : Nat := 72
def ZX_WAKE_SOURCE_REPORT_ENTRY_ALIGN : Nat := 8
def ZX_WAKE_SOURCE_REPORT_ENTRY_KOID_OFFSET : Nat := 0
def ZX_WAKE_SOURCE_REPORT_ENTRY_KOID_SIZE : Nat := 8
def ZX_WAKE_SOURCE_REPORT_ENTRY_NAME_OFFSET : Nat := 8
def ZX_WAKE_SOURCE_REPORT_ENTRY_NAME_SIZE : Nat := 32
def ZX_WAKE_SOURCE_REPORT_ENTRY_INITIAL_SIGNAL_TIME_OFFSET : Nat := 40
def ZX_WAKE_SOURCE_REPORT_ENTRY_INITIAL_SIGNAL_TIME_SIZE : Nat := 8
def ZX_WAKE_SOURCE_REPORT_ENTRY_LAST_SIGNAL_TIME_OFFSET : Nat := 48
def ZX_WAKE_SOURCE_REPORT_ENTRY_LAST_SIGNAL_TIME_SIZE : Nat := 8
def ZX_WAKE_SOURCE_REPORT_ENTRY_LAST_ACK_TIME_OFFSET : Nat := 56
def ZX_WAKE_SOURCE_REPORT_ENTRY_LAST_ACK_TIME_SIZE : Nat := 8
def ZX_WAKE_SOURCE_REPORT_ENTRY_SIGNAL_COUNT_OFFSET : Nat := 64
def ZX_WAKE_SOURCE_REPORT_ENTRY_SIGNAL_COUNT_SIZE : Nat := 4
def ZX_WAKE_SOURCE_REPORT_ENTRY_FLAGS_OFFSET : Nat := 68
def ZX_WAKE_SOURCE_REPORT_ENTRY_FLAGS_SIZE : Nat := 4
def ZX_WAKE_SOURCE_REPORT_HEADER_SIZE : Nat := 24
def ZX_WAKE_SOURCE_REPORT_HEADER_ALIGN : Nat := 8
def ZX_WAKE_SOURCE_REPORT_HEADER_REPORT_TIME_OFFSET : Nat := 0
def ZX_WAKE_SOURCE_REPORT_HEADER_REPORT_TIME_SIZE : Nat := 8
def ZX_WAKE_SOURCE_REPORT_HEADER_SUSPEND_START_TIME_OFFSET : Nat := 8
def ZX_WAKE_SOURCE_REPORT_HEADER_SUSPEND_START_TIME_SIZE : Nat := 8
def ZX_WAKE_SOURCE_REPORT_HEADER_TOTAL_WAKE_SOURCES_OFFSET : Nat := 16
def ZX_WAKE_SOURCE_REPORT_HEADER_TOTAL_WAKE_SOURCES_SIZE : Nat := 4
def ZX_WAKE_SOURCE_REPORT_HEADER_UNREPORTED_WAKE_REPORT_ENTRIES_OFFSET : Nat := 20
def ZX_WAKE_SOURCE_REPORT_HEADER_UNREPORTED_WAKE_REPORT_ENTRIES_SIZE : Nat := 4
def ZX_STRING_VIEW_SIZE : Nat := 16
def ZX_STRING_VIEW_ALIGN : Nat := 8
def ZX_STRING_VIEW_C_STR_OFFSET : Nat := 0
def ZX_STRING_VIEW_C_STR_SIZE : Nat := 8
def ZX_STRING_VIEW_LENGTH_OFFSET : Nat := 8
def ZX_STRING_VIEW_LENGTH_SIZE : Nat := 8
def ZX_CPU_PERF_LIMIT_SIZE : Nat := 24
def ZX_CPU_PERF_LIMIT_ALIGN : Nat := 8
def ZX_CPU_PERF_LIMIT_LOGICAL_CPU_NUMBER_OFFSET : Nat := 0
def ZX_CPU_PERF_LIMIT_LOGICAL_CPU_NUMBER_SIZE : Nat := 4
def ZX_CPU_PERF_LIMIT_LIMIT_TYPE_OFFSET : Nat := 4
def ZX_CPU_PERF_LIMIT_LIMIT_TYPE_SIZE : Nat := 4
def ZX_CPU_PERF_LIMIT_MIN_OFFSET : Nat := 8
def ZX_CPU_PERF_LIMIT_MIN_SIZE : Nat := 8
def ZX_CPU_PERF_LIMIT_MAX_OFFSET : Nat := 16
def ZX_CPU_PERF_LIMIT_MAX_SIZE : Nat := 8
def ZX_CPU_SET_SIZE : Nat := 64
def ZX_CPU_SET_ALIGN : Nat := 8
def ZX_CPU_SET_MASK_OFFSET : Nat := 0
def ZX_CPU_SET_MASK_SIZE : Nat := 64

def structAbis : List StructAbi := [
  { irName := "zx/HandleInfo", rustName := "ZxHandleInfo", aliasName := "zx_handle_info_t", size := 16, alignment := 4, fields := [{ rustName := "handle", rustType := "ZxHandle", offset := 0, size := 4 }, { rustName := "ty", rustType := "ZxObjType", offset := 4, size := 4 }, { rustName := "rights", rustType := "ZxRights", offset := 8, size := 4 }, { rustName := "unused", rustType := "u32", offset := 12, size := 4 }] },
  { irName := "zx/HandleDisposition", rustName := "ZxHandleDisposition", aliasName := "zx_handle_disposition_t", size := 20, alignment := 4, fields := [{ rustName := "operation", rustType := "ZxHandleOp", offset := 0, size := 4 }, { rustName := "handle", rustType := "ZxHandle", offset := 4, size := 4 }, { rustName := "type_", rustType := "ZxObjType", offset := 8, size := 4 }, { rustName := "rights", rustType := "ZxRights", offset := 12, size := 4 }, { rustName := "result", rustType := "ZxStatus", offset := 16, size := 4 }] },
  { irName := "zx/WaitItem", rustName := "ZxWaitItem", aliasName := "zx_wait_item_t", size := 12, alignment := 4, fields := [{ rustName := "handle", rustType := "ZxHandle", offset := 0, size := 4 }, { rustName := "waitfor", rustType := "ZxSignals", offset := 4, size := 4 }, { rustName := "pending", rustType := "ZxSignals", offset := 8, size := 4 }] },
  { irName := "zx/PowerDomainInfo", rustName := "ZxPowerDomainInfo", aliasName := "zx_power_domain_info_t", size := 72, alignment := 8, fields := [{ rustName := "cpus", rustType := "[u64; 8]", offset := 0, size := 64 }, { rustName := "domain_id", rustType := "u32", offset := 64, size := 4 }, { rustName := "idle_power_levels", rustType := "u8", offset := 68, size := 1 }, { rustName := "active_power_levels", rustType := "u8", offset := 69, size := 1 }, { rustName := "padding1", rustType := "[u8; 2]", offset := 70, size := 2 }] },
  { irName := "zx/PacketSignal", rustName := "ZxPacketSignal", aliasName := "zx_packet_signal_t", size := 32, alignment := 8, fields := [{ rustName := "trigger", rustType := "ZxSignals", offset := 0, size := 4 }, { rustName := "observed", rustType := "ZxSignals", offset := 4, size := 4 }, { rustName := "count", rustType := "u64", offset := 8, size := 8 }, { rustName := "timestamp", rustType := "ZxTime", offset := 16, size := 8 }, { rustName := "reserved1", rustType := "u64", offset := 24, size := 8 }] },
  { irName := "zx/PacketGuestBell", rustName := "ZxPacketGuestBell", aliasName := "zx_packet_guest_bell_t", size := 32, alignment := 8, fields := [{ rustName := "addr", rustType := "ZxGpaddr", offset := 0, size := 8 }, { rustName := "reserved0", rustType := "u64", offset := 8, size := 8 }, { rustName := "reserved1", rustType := "u64", offset := 16, size := 8 }, { rustName := "reserved2", rustType := "u64", offset := 24, size := 8 }] },
  { irName := "zx/PacketInterrupt", rustName := "ZxPacketInterrupt", aliasName := "zx_packet_interrupt_t", size := 32, alignment := 8, fields := [{ rustName := "timestamp", rustType := "ZxTime", offset := 0, size := 8 }, { rustName := "reserved0", rustType := "u64", offset := 8, size := 8 }, { rustName := "reserved1", rustType := "u64", offset := 16, size := 8 }, { rustName := "reserved2", rustType := "u64", offset := 24, size := 8 }] },
  { irName := "zx/PacketPageRequest", rustName := "ZxPacketPageRequest", aliasName := "zx_packet_page_request_t", size := 32, alignment := 8, fields := [{ rustName := "command", rustType := "u16", offset := 0, size := 2 }, { rustName := "flags", rustType := "u16", offset := 2, size := 2 }, { rustName := "reserved0", rustType := "u32", offset := 4, size := 4 }, { rustName := "offset", rustType := "u64", offset := 8, size := 8 }, { rustName := "length", rustType := "u64", offset := 16, size := 8 }, { rustName := "reserved1", rustType := "u64", offset := 24, size := 8 }] },
  { irName := "zx/SchedDeadlineParams", rustName := "ZxSchedDeadlineParams", aliasName := "zx_sched_deadline_params_t", size := 24, alignment := 8, fields := [{ rustName := "capacity", rustType := "ZxDurationMono", offset := 0, size := 8 }, { rustName := "relative_deadline", rustType := "ZxDurationMono", offset := 8, size := 8 }, { rustName := "period", rustType := "ZxDurationMono", offset := 16, size := 8 }] },
  { irName := "zx/SamplerConfig", rustName := "ZxSamplerConfig", aliasName := "zx_sampler_config_t", size := 16, alignment := 8, fields := [{ rustName := "period", rustType := "ZxDurationMono", offset := 0, size := 8 }, { rustName := "buffer_size", rustType := "usize", offset := 8, size := 8 }] },
  { irName := "zx/SmcParameters", rustName := "ZxSmcParameters", aliasName := "zx_smc_parameters_t", size := 64, alignment := 8, fields := [{ rustName := "func_id", rustType := "u32", offset := 0, size := 4 }, { rustName := "arg1", rustType := "u64", offset := 8, size := 8 }, { rustName := "arg2", rustType := "u64", offset := 16, size := 8 }, { rustName := "arg3", rustType := "u64", offset := 24, size := 8 }, { rustName := "arg4", rustType := "u64", offset := 32, size := 8 }, { rustName := "arg5", rustType := "u64", offset := 40, size := 8 }, { rustName := "arg6", rustType := "u64", offset := 48, size := 8 }, { rustName := "client_id", rustType := "u16", offset := 56, size := 2 }, { rustName := "secure_os_id", rustType := "u16", offset := 58, size := 2 }] },
  { irName := "zx/SmcResult", rustName := "ZxSmcResult", aliasName := "zx_smc_result_t", size := 40, alignment := 8, fields := [{ rustName := "arg0", rustType := "u64", offset := 0, size := 8 }, { rustName := "arg1", rustType := "u64", offset := 8, size := 8 }, { rustName := "arg2", rustType := "u64", offset := 16, size := 8 }, { rustName := "arg3", rustType := "u64", offset := 24, size := 8 }, { rustName := "arg6", rustType := "u64", offset := 32, size := 8 }] },
  { irName := "zx/Iovec", rustName := "ZxIovec", aliasName := "zx_iovec_t", size := 16, alignment := 8, fields := [{ rustName := "buffer", rustType := "*const u8", offset := 0, size := 8 }, { rustName := "capacity", rustType := "usize", offset := 8, size := 8 }] },
  { irName := "zx/WakeSourceReportEntry", rustName := "ZxWakeSourceReportEntry", aliasName := "zx_wake_source_report_entry_t", size := 72, alignment := 8, fields := [{ rustName := "koid", rustType := "ZxKoid", offset := 0, size := 8 }, { rustName := "name", rustType := "[u8; 32]", offset := 8, size := 32 }, { rustName := "initial_signal_time", rustType := "ZxInstantBoot", offset := 40, size := 8 }, { rustName := "last_signal_time", rustType := "ZxInstantBoot", offset := 48, size := 8 }, { rustName := "last_ack_time", rustType := "ZxInstantBoot", offset := 56, size := 8 }, { rustName := "signal_count", rustType := "u32", offset := 64, size := 4 }, { rustName := "flags", rustType := "ZxSystemWakeReportEntryFlag", offset := 68, size := 4 }] },
  { irName := "zx/WakeSourceReportHeader", rustName := "ZxWakeSourceReportHeader", aliasName := "zx_wake_source_report_header_t", size := 24, alignment := 8, fields := [{ rustName := "report_time", rustType := "ZxInstantBoot", offset := 0, size := 8 }, { rustName := "suspend_start_time", rustType := "ZxInstantBoot", offset := 8, size := 8 }, { rustName := "total_wake_sources", rustType := "u32", offset := 16, size := 4 }, { rustName := "unreported_wake_report_entries", rustType := "u32", offset := 20, size := 4 }] },
  { irName := "zx/StringView", rustName := "ZxStringView", aliasName := "zx_string_view_t", size := 16, alignment := 8, fields := [{ rustName := "c_str", rustType := "*const u8", offset := 0, size := 8 }, { rustName := "length", rustType := "usize", offset := 8, size := 8 }] },
  { irName := "zx/CpuPerfLimit", rustName := "ZxCpuPerfLimit", aliasName := "zx_cpu_perf_limit_t", size := 24, alignment := 8, fields := [{ rustName := "logical_cpu_number", rustType := "u32", offset := 0, size := 4 }, { rustName := "limit_type", rustType := "ZxCpuPerfLimitType", offset := 4, size := 4 }, { rustName := "min", rustType := "u64", offset := 8, size := 8 }, { rustName := "max", rustType := "u64", offset := 16, size := 8 }] },
  { irName := "zx/CpuSet", rustName := "ZxCpuSet", aliasName := "zx_cpu_set_t", size := 64, alignment := 8, fields := [{ rustName := "mask", rustType := "[u64; 8]", offset := 0, size := 64 }] }
]

/-! ## Allowlisted Syscall ABI Descriptors (in dispatch-slot order) -/

def abi_zx_process_exit : SyscallAbi :=
  { cName := "zx_process_exit", shortSuffix := "process_exit", upperName := "ZX_PROCESS_EXIT", slot := 0, params := [{ name := "retcode", rustType := "i64", width := .x64, loc := .reg 0 }], rustRet := "!", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := true, blocking := false }
def abi_zx_handle_close : SyscallAbi :=
  { cName := "zx_handle_close", shortSuffix := "handle_close", upperName := "ZX_HANDLE_CLOSE", slot := 1, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_handle_duplicate : SyscallAbi :=
  { cName := "zx_handle_duplicate", shortSuffix := "handle_duplicate", upperName := "ZX_HANDLE_DUPLICATE", slot := 2, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "rights", rustType := "ZxRights", width := .w32, loc := .reg 1 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_create : SyscallAbi :=
  { cName := "zx_channel_create", shortSuffix := "channel_create", upperName := "ZX_CHANNEL_CREATE", slot := 3, params := [{ name := "options", rustType := "u32", width := .w32, loc := .reg 0 }, { name := "out0", rustType := "*mut ZxHandle", width := .x64, loc := .reg 1 }, { name := "out1", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_read : SyscallAbi :=
  { cName := "zx_channel_read", shortSuffix := "channel_read", upperName := "ZX_CHANNEL_READ", slot := 4, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "bytes", rustType := "*mut u8", width := .x64, loc := .reg 2 }, { name := "handles", rustType := "*mut ZxHandle", width := .x64, loc := .reg 3 }, { name := "num_bytes", rustType := "u32", width := .w32, loc := .reg 4 }, { name := "num_handles", rustType := "u32", width := .w32, loc := .reg 5 }, { name := "actual_bytes", rustType := "*mut u32", width := .x64, loc := .reg 6 }, { name := "actual_handles", rustType := "*mut u32", width := .x64, loc := .reg 7 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_write : SyscallAbi :=
  { cName := "zx_channel_write", shortSuffix := "channel_write", upperName := "ZX_CHANNEL_WRITE", slot := 5, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "bytes", rustType := "*const u8", width := .x64, loc := .reg 2 }, { name := "num_bytes", rustType := "u32", width := .w32, loc := .reg 3 }, { name := "handles", rustType := "*const ZxHandle", width := .x64, loc := .reg 4 }, { name := "num_handles", rustType := "u32", width := .w32, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_read_etc : SyscallAbi :=
  { cName := "zx_channel_read_etc", shortSuffix := "channel_read_etc", upperName := "ZX_CHANNEL_READ_ETC", slot := 6, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "bytes", rustType := "*mut u8", width := .x64, loc := .reg 2 }, { name := "handles", rustType := "*mut ZxHandleInfo", width := .x64, loc := .reg 3 }, { name := "num_bytes", rustType := "u32", width := .w32, loc := .reg 4 }, { name := "num_handles", rustType := "u32", width := .w32, loc := .reg 5 }, { name := "actual_bytes", rustType := "*mut u32", width := .x64, loc := .reg 6 }, { name := "actual_handles", rustType := "*mut u32", width := .x64, loc := .reg 7 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_write_etc : SyscallAbi :=
  { cName := "zx_channel_write_etc", shortSuffix := "channel_write_etc", upperName := "ZX_CHANNEL_WRITE_ETC", slot := 7, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "bytes", rustType := "*const u8", width := .x64, loc := .reg 2 }, { name := "num_bytes", rustType := "u32", width := .w32, loc := .reg 3 }, { name := "handles", rustType := "*mut ZxHandleDisposition", width := .x64, loc := .reg 4 }, { name := "num_handles", rustType := "u32", width := .w32, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_eventpair_create : SyscallAbi :=
  { cName := "zx_eventpair_create", shortSuffix := "eventpair_create", upperName := "ZX_EVENTPAIR_CREATE", slot := 8, params := [{ name := "options", rustType := "u32", width := .w32, loc := .reg 0 }, { name := "out0", rustType := "*mut ZxHandle", width := .x64, loc := .reg 1 }, { name := "out1", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_object_wait_one : SyscallAbi :=
  { cName := "zx_object_wait_one", shortSuffix := "object_wait_one", upperName := "ZX_OBJECT_WAIT_ONE", slot := 9, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "signals", rustType := "ZxSignals", width := .w32, loc := .reg 1 }, { name := "deadline", rustType := "ZxInstantMono", width := .x64, loc := .reg 2 }, { name := "observed", rustType := "*mut ZxSignals", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_object_wait_async : SyscallAbi :=
  { cName := "zx_object_wait_async", shortSuffix := "object_wait_async", upperName := "ZX_OBJECT_WAIT_ASYNC", slot := 10, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "port", rustType := "ZxHandle", width := .w32, loc := .reg 1 }, { name := "key", rustType := "u64", width := .x64, loc := .reg 2 }, { name := "signals", rustType := "ZxSignals", width := .w32, loc := .reg 3 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_port_create : SyscallAbi :=
  { cName := "zx_port_create", shortSuffix := "port_create", upperName := "ZX_PORT_CREATE", slot := 11, params := [{ name := "options", rustType := "u32", width := .w32, loc := .reg 0 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_port_wait : SyscallAbi :=
  { cName := "zx_port_wait", shortSuffix := "port_wait", upperName := "ZX_PORT_WAIT", slot := 12, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "deadline", rustType := "ZxInstantMono", width := .x64, loc := .reg 1 }, { name := "packet", rustType := "*mut ZxPortPacket", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_vmo_create : SyscallAbi :=
  { cName := "zx_vmo_create", shortSuffix := "vmo_create", upperName := "ZX_VMO_CREATE", slot := 13, params := [{ name := "size", rustType := "u64", width := .x64, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmar_map : SyscallAbi :=
  { cName := "zx_vmar_map", shortSuffix := "vmar_map", upperName := "ZX_VMAR_MAP", slot := 14, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "ZxVmOption", width := .w32, loc := .reg 1 }, { name := "vmar_offset", rustType := "usize", width := .x64, loc := .reg 2 }, { name := "vmo", rustType := "ZxHandle", width := .w32, loc := .reg 3 }, { name := "vmo_offset", rustType := "u64", width := .x64, loc := .reg 4 }, { name := "len", rustType := "usize", width := .x64, loc := .reg 5 }, { name := "mapped_addr", rustType := "*mut ZxVaddr", width := .x64, loc := .reg 6 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmar_unmap : SyscallAbi :=
  { cName := "zx_vmar_unmap", shortSuffix := "vmar_unmap", upperName := "ZX_VMAR_UNMAP", slot := 15, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "addr", rustType := "ZxVaddr", width := .x64, loc := .reg 1 }, { name := "len", rustType := "usize", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_call : SyscallAbi :=
  { cName := "zx_channel_call", shortSuffix := "channel_call", upperName := "ZX_CHANNEL_CALL", slot := 16, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "deadline", rustType := "ZxInstantMono", width := .x64, loc := .reg 2 }, { name := "args", rustType := "*const ZxChannelCallArgs", width := .x64, loc := .reg 3 }, { name := "actual_bytes", rustType := "*mut u32", width := .x64, loc := .reg 4 }, { name := "actual_handles", rustType := "*mut u32", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_process_create : SyscallAbi :=
  { cName := "zx_process_create", shortSuffix := "process_create", upperName := "ZX_PROCESS_CREATE", slot := 17, params := [{ name := "job", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "name", rustType := "*const u8", width := .x64, loc := .reg 1 }, { name := "name_size", rustType := "usize", width := .x64, loc := .reg 2 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 3 }, { name := "proc_handle", rustType := "*mut ZxHandle", width := .x64, loc := .reg 4 }, { name := "vmar_handle", rustType := "*mut ZxHandle", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_thread_create : SyscallAbi :=
  { cName := "zx_thread_create", shortSuffix := "thread_create", upperName := "ZX_THREAD_CREATE", slot := 18, params := [{ name := "process", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "name", rustType := "*const u8", width := .x64, loc := .reg 1 }, { name := "name_size", rustType := "usize", width := .x64, loc := .reg 2 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 3 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_process_start : SyscallAbi :=
  { cName := "zx_process_start", shortSuffix := "process_start", upperName := "ZX_PROCESS_START", slot := 19, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "thread", rustType := "ZxHandle", width := .w32, loc := .reg 1 }, { name := "entry", rustType := "ZxVaddr", width := .x64, loc := .reg 2 }, { name := "stack", rustType := "ZxVaddr", width := .x64, loc := .reg 3 }, { name := "arg1", rustType := "ZxHandle", width := .w32, loc := .reg 4 }, { name := "arg2", rustType := "usize", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmar_allocate : SyscallAbi :=
  { cName := "zx_vmar_allocate", shortSuffix := "vmar_allocate", upperName := "ZX_VMAR_ALLOCATE", slot := 20, params := [{ name := "parent_vmar", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "ZxVmOption", width := .w32, loc := .reg 1 }, { name := "offset", rustType := "usize", width := .x64, loc := .reg 2 }, { name := "size", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "child_vmar", rustType := "*mut ZxHandle", width := .x64, loc := .reg 4 }, { name := "child_addr", rustType := "*mut ZxVaddr", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmar_destroy : SyscallAbi :=
  { cName := "zx_vmar_destroy", shortSuffix := "vmar_destroy", upperName := "ZX_VMAR_DESTROY", slot := 21, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmo_read : SyscallAbi :=
  { cName := "zx_vmo_read", shortSuffix := "vmo_read", upperName := "ZX_VMO_READ", slot := 22, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "buffer", rustType := "*mut u8", width := .x64, loc := .reg 1 }, { name := "offset", rustType := "u64", width := .x64, loc := .reg 2 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_vmo_write : SyscallAbi :=
  { cName := "zx_vmo_write", shortSuffix := "vmo_write", upperName := "ZX_VMO_WRITE", slot := 23, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "buffer", rustType := "*const u8", width := .x64, loc := .reg 1 }, { name := "offset", rustType := "u64", width := .x64, loc := .reg 2 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_vmo_create_child : SyscallAbi :=
  { cName := "zx_vmo_create_child", shortSuffix := "vmo_create_child", upperName := "ZX_VMO_CREATE_CHILD", slot := 24, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "offset", rustType := "u64", width := .x64, loc := .reg 2 }, { name := "size", rustType := "u64", width := .x64, loc := .reg 3 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmo_get_size : SyscallAbi :=
  { cName := "zx_vmo_get_size", shortSuffix := "vmo_get_size", upperName := "ZX_VMO_GET_SIZE", slot := 25, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "size", rustType := "*mut u64", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_system_get_page_size : SyscallAbi :=
  { cName := "zx_system_get_page_size", shortSuffix := "system_get_page_size", upperName := "ZX_SYSTEM_GET_PAGE_SIZE", slot := 26, params := [], rustRet := "u32", category := .basic, isVdsocall := true, isConst := true, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_object_get_property : SyscallAbi :=
  { cName := "zx_object_get_property", shortSuffix := "object_get_property", upperName := "ZX_OBJECT_GET_PROPERTY", slot := 27, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "property", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "value", rustType := "*mut u8", width := .x64, loc := .reg 2 }, { name := "value_size", rustType := "usize", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_object_set_property : SyscallAbi :=
  { cName := "zx_object_set_property", shortSuffix := "object_set_property", upperName := "ZX_OBJECT_SET_PROPERTY", slot := 28, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "property", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "value", rustType := "*const u8", width := .x64, loc := .reg 2 }, { name := "value_size", rustType := "usize", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_handle_replace : SyscallAbi :=
  { cName := "zx_handle_replace", shortSuffix := "handle_replace", upperName := "ZX_HANDLE_REPLACE", slot := 29, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "rights", rustType := "ZxRights", width := .w32, loc := .reg 1 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmo_replace_as_executable : SyscallAbi :=
  { cName := "zx_vmo_replace_as_executable", shortSuffix := "vmo_replace_as_executable", upperName := "ZX_VMO_REPLACE_AS_EXECUTABLE", slot := 30, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "vmex", rustType := "ZxHandle", width := .w32, loc := .reg 1 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_resource_create : SyscallAbi :=
  { cName := "zx_resource_create", shortSuffix := "resource_create", upperName := "ZX_RESOURCE_CREATE", slot := 31, params := [{ name := "parent_rsrc", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "base", rustType := "u64", width := .x64, loc := .reg 2 }, { name := "size", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "name", rustType := "*const u8", width := .x64, loc := .reg 4 }, { name := "name_size", rustType := "usize", width := .x64, loc := .reg 5 }, { name := "resource_out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 6 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_iob_writev : SyscallAbi :=
  { cName := "zx_iob_writev", shortSuffix := "iob_writev", upperName := "ZX_IOB_WRITEV", slot := 32, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "ZxIobWriteOptions", width := .x64, loc := .reg 1 }, { name := "region_index", rustType := "u32", width := .w32, loc := .reg 2 }, { name := "vectors", rustType := "*const ZxIovec", width := .x64, loc := .reg 3 }, { name := "num_vectors", rustType := "usize", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_stream_create : SyscallAbi :=
  { cName := "zx_stream_create", shortSuffix := "stream_create", upperName := "ZX_STREAM_CREATE", slot := 33, params := [{ name := "options", rustType := "u32", width := .w32, loc := .reg 0 }, { name := "vmo", rustType := "ZxHandle", width := .w32, loc := .reg 1 }, { name := "seek", rustType := "ZxOff", width := .x64, loc := .reg 2 }, { name := "out_stream", rustType := "*mut ZxHandle", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_stream_readv : SyscallAbi :=
  { cName := "zx_stream_readv", shortSuffix := "stream_readv", upperName := "ZX_STREAM_READV", slot := 34, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "vectors", rustType := "*mut ZxIovec", width := .x64, loc := .reg 2 }, { name := "num_vectors", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "actual", rustType := "*mut usize", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_stream_readv_at : SyscallAbi :=
  { cName := "zx_stream_readv_at", shortSuffix := "stream_readv_at", upperName := "ZX_STREAM_READV_AT", slot := 35, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "offset", rustType := "ZxOff", width := .x64, loc := .reg 2 }, { name := "vectors", rustType := "*mut ZxIovec", width := .x64, loc := .reg 3 }, { name := "num_vectors", rustType := "usize", width := .x64, loc := .reg 4 }, { name := "actual", rustType := "*mut usize", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_stream_writev : SyscallAbi :=
  { cName := "zx_stream_writev", shortSuffix := "stream_writev", upperName := "ZX_STREAM_WRITEV", slot := 36, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "vectors", rustType := "*const ZxIovec", width := .x64, loc := .reg 2 }, { name := "num_vectors", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "actual", rustType := "*mut usize", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_stream_writev_at : SyscallAbi :=
  { cName := "zx_stream_writev_at", shortSuffix := "stream_writev_at", upperName := "ZX_STREAM_WRITEV_AT", slot := 37, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "offset", rustType := "ZxOff", width := .x64, loc := .reg 2 }, { name := "vectors", rustType := "*const ZxIovec", width := .x64, loc := .reg 3 }, { name := "num_vectors", rustType := "usize", width := .x64, loc := .reg 4 }, { name := "actual", rustType := "*mut usize", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_stream_seek : SyscallAbi :=
  { cName := "zx_stream_seek", shortSuffix := "stream_seek", upperName := "ZX_STREAM_SEEK", slot := 38, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "whence", rustType := "ZxStreamSeekOrigin", width := .w32, loc := .reg 1 }, { name := "offset", rustType := "i64", width := .x64, loc := .reg 2 }, { name := "out_seek", rustType := "*mut ZxOff", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_event_create : SyscallAbi :=
  { cName := "zx_event_create", shortSuffix := "event_create", upperName := "ZX_EVENT_CREATE", slot := 39, params := [{ name := "options", rustType := "u32", width := .w32, loc := .reg 0 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_object_signal : SyscallAbi :=
  { cName := "zx_object_signal", shortSuffix := "object_signal", upperName := "ZX_OBJECT_SIGNAL", slot := 40, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "clear_mask", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "set_mask", rustType := "u32", width := .w32, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_object_signal_peer : SyscallAbi :=
  { cName := "zx_object_signal_peer", shortSuffix := "object_signal_peer", upperName := "ZX_OBJECT_SIGNAL_PEER", slot := 41, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "clear_mask", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "set_mask", rustType := "u32", width := .w32, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_clock_get_monotonic : SyscallAbi :=
  { cName := "zx_clock_get_monotonic", shortSuffix := "clock_get_monotonic", upperName := "ZX_CLOCK_GET_MONOTONIC", slot := 42, params := [], rustRet := "ZxInstantMono", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_system_get_event : SyscallAbi :=
  { cName := "zx_system_get_event", shortSuffix := "system_get_event", upperName := "ZX_SYSTEM_GET_EVENT", slot := 43, params := [{ name := "root_job", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "kind", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "event", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_profile_create : SyscallAbi :=
  { cName := "zx_profile_create", shortSuffix := "profile_create", upperName := "ZX_PROFILE_CREATE", slot := 44, params := [{ name := "profile_rsrc", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "profile", rustType := "*const ZxProfileInfo", width := .x64, loc := .reg 2 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_object_set_profile : SyscallAbi :=
  { cName := "zx_object_set_profile", shortSuffix := "object_set_profile", upperName := "ZX_OBJECT_SET_PROFILE", slot := 45, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "profile", rustType := "ZxHandle", width := .w32, loc := .reg 1 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_clock_get_boot : SyscallAbi :=
  { cName := "zx_clock_get_boot", shortSuffix := "clock_get_boot", upperName := "ZX_CLOCK_GET_BOOT", slot := 46, params := [], rustRet := "ZxInstantBoot", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_port_cancel_key : SyscallAbi :=
  { cName := "zx_port_cancel_key", shortSuffix := "port_cancel_key", upperName := "ZX_PORT_CANCEL_KEY", slot := 47, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "key", rustType := "u64", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmar_protect : SyscallAbi :=
  { cName := "zx_vmar_protect", shortSuffix := "vmar_protect", upperName := "ZX_VMAR_PROTECT", slot := 48, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "ZxVmOption", width := .w32, loc := .reg 1 }, { name := "addr", rustType := "ZxVaddr", width := .x64, loc := .reg 2 }, { name := "len", rustType := "usize", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_cprng_draw : SyscallAbi :=
  { cName := "zx_cprng_draw", shortSuffix := "cprng_draw", upperName := "ZX_CPRNG_DRAW", slot := 49, params := [{ name := "buffer", rustType := "*mut u8", width := .x64, loc := .reg 0 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 1 }], rustRet := "()", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_port_queue : SyscallAbi :=
  { cName := "zx_port_queue", shortSuffix := "port_queue", upperName := "ZX_PORT_QUEUE", slot := 50, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "packet", rustType := "*const ZxPortPacket", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_thread_start : SyscallAbi :=
  { cName := "zx_thread_start", shortSuffix := "thread_start", upperName := "ZX_THREAD_START", slot := 51, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "thread_entry", rustType := "ZxVaddr", width := .x64, loc := .reg 1 }, { name := "stack", rustType := "ZxVaddr", width := .x64, loc := .reg 2 }, { name := "arg1", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "arg2", rustType := "usize", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_thread_exit : SyscallAbi :=
  { cName := "zx_thread_exit", shortSuffix := "thread_exit", upperName := "ZX_THREAD_EXIT", slot := 52, params := [], rustRet := "!", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := true, blocking := false }
def abi_zx_object_get_info : SyscallAbi :=
  { cName := "zx_object_get_info", shortSuffix := "object_get_info", upperName := "ZX_OBJECT_GET_INFO", slot := 53, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "topic", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "buffer", rustType := "*mut u8", width := .x64, loc := .reg 2 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "actual", rustType := "*mut usize", width := .x64, loc := .reg 4 }, { name := "avail", rustType := "*mut usize", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_object_get_child : SyscallAbi :=
  { cName := "zx_object_get_child", shortSuffix := "object_get_child", upperName := "ZX_OBJECT_GET_CHILD", slot := 54, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "koid", rustType := "u64", width := .x64, loc := .reg 1 }, { name := "rights", rustType := "ZxRights", width := .w32, loc := .reg 2 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_object_wait_many : SyscallAbi :=
  { cName := "zx_object_wait_many", shortSuffix := "object_wait_many", upperName := "ZX_OBJECT_WAIT_MANY", slot := 55, params := [{ name := "items", rustType := "*mut ZxWaitItem", width := .x64, loc := .reg 0 }, { name := "num_items", rustType := "usize", width := .x64, loc := .reg 1 }, { name := "deadline", rustType := "ZxInstantMono", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_job_create : SyscallAbi :=
  { cName := "zx_job_create", shortSuffix := "job_create", upperName := "ZX_JOB_CREATE", slot := 56, params := [{ name := "parent_job", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_job_set_policy : SyscallAbi :=
  { cName := "zx_job_set_policy", shortSuffix := "job_set_policy", upperName := "ZX_JOB_SET_POLICY", slot := 57, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "topic", rustType := "u32", width := .w32, loc := .reg 2 }, { name := "policy", rustType := "*const u8", width := .x64, loc := .reg 3 }, { name := "policy_size", rustType := "u32", width := .w32, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_job_set_critical : SyscallAbi :=
  { cName := "zx_job_set_critical", shortSuffix := "job_set_critical", upperName := "ZX_JOB_SET_CRITICAL", slot := 58, params := [{ name := "job", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "process", rustType := "ZxHandle", width := .w32, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_task_kill : SyscallAbi :=
  { cName := "zx_task_kill", shortSuffix := "task_kill", upperName := "ZX_TASK_KILL", slot := 59, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_task_suspend : SyscallAbi :=
  { cName := "zx_task_suspend", shortSuffix := "task_suspend", upperName := "ZX_TASK_SUSPEND", slot := 60, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "token", rustType := "*mut ZxHandle", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_task_create_exception_channel : SyscallAbi :=
  { cName := "zx_task_create_exception_channel", shortSuffix := "task_create_exception_channel", upperName := "ZX_TASK_CREATE_EXCEPTION_CHANNEL", slot := 61, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_exception_get_thread : SyscallAbi :=
  { cName := "zx_exception_get_thread", shortSuffix := "exception_get_thread", upperName := "ZX_EXCEPTION_GET_THREAD", slot := 62, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_exception_get_process : SyscallAbi :=
  { cName := "zx_exception_get_process", shortSuffix := "exception_get_process", upperName := "ZX_EXCEPTION_GET_PROCESS", slot := 63, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_process_read_memory : SyscallAbi :=
  { cName := "zx_process_read_memory", shortSuffix := "process_read_memory", upperName := "ZX_PROCESS_READ_MEMORY", slot := 64, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "vaddr", rustType := "ZxVaddr", width := .x64, loc := .reg 1 }, { name := "buffer", rustType := "*mut u8", width := .x64, loc := .reg 2 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "actual", rustType := "*mut usize", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_process_write_memory : SyscallAbi :=
  { cName := "zx_process_write_memory", shortSuffix := "process_write_memory", upperName := "ZX_PROCESS_WRITE_MEMORY", slot := 65, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "vaddr", rustType := "ZxVaddr", width := .x64, loc := .reg 1 }, { name := "buffer", rustType := "*const u8", width := .x64, loc := .reg 2 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "actual", rustType := "*mut usize", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_socket_create : SyscallAbi :=
  { cName := "zx_socket_create", shortSuffix := "socket_create", upperName := "ZX_SOCKET_CREATE", slot := 66, params := [{ name := "options", rustType := "u32", width := .w32, loc := .reg 0 }, { name := "out0", rustType := "*mut ZxHandle", width := .x64, loc := .reg 1 }, { name := "out1", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_socket_read : SyscallAbi :=
  { cName := "zx_socket_read", shortSuffix := "socket_read", upperName := "ZX_SOCKET_READ", slot := 67, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "buffer", rustType := "*mut u8", width := .x64, loc := .reg 2 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "actual", rustType := "*mut usize", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_socket_write : SyscallAbi :=
  { cName := "zx_socket_write", shortSuffix := "socket_write", upperName := "ZX_SOCKET_WRITE", slot := 68, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "buffer", rustType := "*const u8", width := .x64, loc := .reg 2 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "actual", rustType := "*mut usize", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_socket_set_disposition : SyscallAbi :=
  { cName := "zx_socket_set_disposition", shortSuffix := "socket_set_disposition", upperName := "ZX_SOCKET_SET_DISPOSITION", slot := 69, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "disposition", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "disposition_peer", rustType := "u32", width := .w32, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_fifo_create : SyscallAbi :=
  { cName := "zx_fifo_create", shortSuffix := "fifo_create", upperName := "ZX_FIFO_CREATE", slot := 70, params := [{ name := "elem_count", rustType := "usize", width := .x64, loc := .reg 0 }, { name := "elem_size", rustType := "usize", width := .x64, loc := .reg 1 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 2 }, { name := "out0", rustType := "*mut ZxHandle", width := .x64, loc := .reg 3 }, { name := "out1", rustType := "*mut ZxHandle", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_fifo_read : SyscallAbi :=
  { cName := "zx_fifo_read", shortSuffix := "fifo_read", upperName := "ZX_FIFO_READ", slot := 71, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "elem_size", rustType := "usize", width := .x64, loc := .reg 1 }, { name := "data", rustType := "*mut u8", width := .x64, loc := .reg 2 }, { name := "data_size", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "actual_count", rustType := "*mut usize", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_fifo_write : SyscallAbi :=
  { cName := "zx_fifo_write", shortSuffix := "fifo_write", upperName := "ZX_FIFO_WRITE", slot := 72, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "elem_size", rustType := "usize", width := .x64, loc := .reg 1 }, { name := "data", rustType := "*const u8", width := .x64, loc := .reg 2 }, { name := "count", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "actual_count", rustType := "*mut usize", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_iob_create : SyscallAbi :=
  { cName := "zx_iob_create", shortSuffix := "iob_create", upperName := "ZX_IOB_CREATE", slot := 73, params := [{ name := "options", rustType := "u64", width := .x64, loc := .reg 0 }, { name := "regions", rustType := "*const u8", width := .x64, loc := .reg 1 }, { name := "num_regions", rustType := "usize", width := .x64, loc := .reg 2 }, { name := "ep0_out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 3 }, { name := "ep1_out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_counter_create : SyscallAbi :=
  { cName := "zx_counter_create", shortSuffix := "counter_create", upperName := "ZX_COUNTER_CREATE", slot := 74, params := [{ name := "options", rustType := "u32", width := .w32, loc := .reg 0 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_counter_add : SyscallAbi :=
  { cName := "zx_counter_add", shortSuffix := "counter_add", upperName := "ZX_COUNTER_ADD", slot := 75, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "value", rustType := "i64", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_counter_read : SyscallAbi :=
  { cName := "zx_counter_read", shortSuffix := "counter_read", upperName := "ZX_COUNTER_READ", slot := 76, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "value", rustType := "*mut i64", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_counter_write : SyscallAbi :=
  { cName := "zx_counter_write", shortSuffix := "counter_write", upperName := "ZX_COUNTER_WRITE", slot := 77, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "value", rustType := "i64", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_call_etc : SyscallAbi :=
  { cName := "zx_channel_call_etc", shortSuffix := "channel_call_etc", upperName := "ZX_CHANNEL_CALL_ETC", slot := 78, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "deadline", rustType := "ZxInstantMono", width := .x64, loc := .reg 2 }, { name := "args", rustType := "*mut ZxChannelCallEtcArgs", width := .x64, loc := .reg 3 }, { name := "actual_bytes", rustType := "*mut u32", width := .x64, loc := .reg 4 }, { name := "actual_handles", rustType := "*mut u32", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_handle_close_many : SyscallAbi :=
  { cName := "zx_handle_close_many", shortSuffix := "handle_close_many", upperName := "ZX_HANDLE_CLOSE_MANY", slot := 79, params := [{ name := "handles", rustType := "*const ZxHandle", width := .x64, loc := .reg 0 }, { name := "num_handles", rustType := "usize", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_handle_check_valid : SyscallAbi :=
  { cName := "zx_handle_check_valid", shortSuffix := "handle_check_valid", upperName := "ZX_HANDLE_CHECK_VALID", slot := 80, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_timer_create : SyscallAbi :=
  { cName := "zx_timer_create", shortSuffix := "timer_create", upperName := "ZX_TIMER_CREATE", slot := 81, params := [{ name := "options", rustType := "u32", width := .w32, loc := .reg 0 }, { name := "clock_id", rustType := "ZxClock", width := .w32, loc := .reg 1 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_timer_set : SyscallAbi :=
  { cName := "zx_timer_set", shortSuffix := "timer_set", upperName := "ZX_TIMER_SET", slot := 82, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "deadline", rustType := "ZxTime", width := .x64, loc := .reg 1 }, { name := "slack", rustType := "ZxDuration", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_timer_cancel : SyscallAbi :=
  { cName := "zx_timer_cancel", shortSuffix := "timer_cancel", upperName := "ZX_TIMER_CANCEL", slot := 83, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_clock_create : SyscallAbi :=
  { cName := "zx_clock_create", shortSuffix := "clock_create", upperName := "ZX_CLOCK_CREATE", slot := 84, params := [{ name := "options", rustType := "u64", width := .x64, loc := .reg 0 }, { name := "args", rustType := "*const u8", width := .x64, loc := .reg 1 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_clock_read : SyscallAbi :=
  { cName := "zx_clock_read", shortSuffix := "clock_read", upperName := "ZX_CLOCK_READ", slot := 85, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "now", rustType := "*mut ZxTime", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_clock_update : SyscallAbi :=
  { cName := "zx_clock_update", shortSuffix := "clock_update", upperName := "ZX_CLOCK_UPDATE", slot := 86, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u64", width := .x64, loc := .reg 1 }, { name := "args", rustType := "*const u8", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_clock_get_details : SyscallAbi :=
  { cName := "zx_clock_get_details", shortSuffix := "clock_get_details", upperName := "ZX_CLOCK_GET_DETAILS", slot := 87, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u64", width := .x64, loc := .reg 1 }, { name := "details", rustType := "*mut u8", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_nanosleep : SyscallAbi :=
  { cName := "zx_nanosleep", shortSuffix := "nanosleep", upperName := "ZX_NANOSLEEP", slot := 88, params := [{ name := "deadline", rustType := "ZxInstantMono", width := .x64, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_deadline_after : SyscallAbi :=
  { cName := "zx_deadline_after", shortSuffix := "deadline_after", upperName := "ZX_DEADLINE_AFTER", slot := 89, params := [{ name := "nanoseconds", rustType := "ZxDurationMono", width := .x64, loc := .reg 0 }], rustRet := "ZxInstantMono", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_ticks_get : SyscallAbi :=
  { cName := "zx_ticks_get", shortSuffix := "ticks_get", upperName := "ZX_TICKS_GET", slot := 90, params := [], rustRet := "ZxInstantMonoTicks", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_ticks_get_boot : SyscallAbi :=
  { cName := "zx_ticks_get_boot", shortSuffix := "ticks_get_boot", upperName := "ZX_TICKS_GET_BOOT", slot := 91, params := [], rustRet := "ZxInstantBootTicks", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_ticks_per_second : SyscallAbi :=
  { cName := "zx_ticks_per_second", shortSuffix := "ticks_per_second", upperName := "ZX_TICKS_PER_SECOND", slot := 92, params := [], rustRet := "ZxTicks", category := .basic, isVdsocall := true, isConst := true, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_debuglog_create : SyscallAbi :=
  { cName := "zx_debuglog_create", shortSuffix := "debuglog_create", upperName := "ZX_DEBUGLOG_CREATE", slot := 93, params := [{ name := "resource", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_debuglog_write : SyscallAbi :=
  { cName := "zx_debuglog_write", shortSuffix := "debuglog_write", upperName := "ZX_DEBUGLOG_WRITE", slot := 94, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "buffer", rustType := "*const u8", width := .x64, loc := .reg 2 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_debuglog_read : SyscallAbi :=
  { cName := "zx_debuglog_read", shortSuffix := "debuglog_read", upperName := "ZX_DEBUGLOG_READ", slot := 95, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "buffer", rustType := "*mut u8", width := .x64, loc := .reg 2 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmo_set_size : SyscallAbi :=
  { cName := "zx_vmo_set_size", shortSuffix := "vmo_set_size", upperName := "ZX_VMO_SET_SIZE", slot := 96, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "size", rustType := "u64", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmo_get_stream_size : SyscallAbi :=
  { cName := "zx_vmo_get_stream_size", shortSuffix := "vmo_get_stream_size", upperName := "ZX_VMO_GET_STREAM_SIZE", slot := 97, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "size", rustType := "*mut u64", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmo_set_stream_size : SyscallAbi :=
  { cName := "zx_vmo_set_stream_size", shortSuffix := "vmo_set_stream_size", upperName := "ZX_VMO_SET_STREAM_SIZE", slot := 98, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "size", rustType := "u64", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmo_op_range : SyscallAbi :=
  { cName := "zx_vmo_op_range", shortSuffix := "vmo_op_range", upperName := "ZX_VMO_OP_RANGE", slot := 99, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "op", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "offset", rustType := "u64", width := .x64, loc := .reg 2 }, { name := "size", rustType := "u64", width := .x64, loc := .reg 3 }, { name := "buffer", rustType := "*mut u8", width := .x64, loc := .reg 4 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_vmo_transfer_data : SyscallAbi :=
  { cName := "zx_vmo_transfer_data", shortSuffix := "vmo_transfer_data", upperName := "ZX_VMO_TRANSFER_DATA", slot := 100, params := [{ name := "dst_vmo", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "offset", rustType := "u64", width := .x64, loc := .reg 2 }, { name := "length", rustType := "u64", width := .x64, loc := .reg 3 }, { name := "src_vmo", rustType := "ZxHandle", width := .w32, loc := .reg 4 }, { name := "src_offset", rustType := "u64", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmar_op_range : SyscallAbi :=
  { cName := "zx_vmar_op_range", shortSuffix := "vmar_op_range", upperName := "ZX_VMAR_OP_RANGE", slot := 101, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "op", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "address", rustType := "ZxVaddr", width := .x64, loc := .reg 2 }, { name := "size", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "buffer", rustType := "*mut u8", width := .x64, loc := .reg 4 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmar_map_clock : SyscallAbi :=
  { cName := "zx_vmar_map_clock", shortSuffix := "vmar_map_clock", upperName := "ZX_VMAR_MAP_CLOCK", slot := 102, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "ZxVmOption", width := .w32, loc := .reg 1 }, { name := "vmar_offset", rustType := "usize", width := .x64, loc := .reg 2 }, { name := "clock", rustType := "ZxHandle", width := .w32, loc := .reg 3 }, { name := "len", rustType := "usize", width := .x64, loc := .reg 4 }, { name := "mapped_addr", rustType := "*mut ZxVaddr", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmar_map_iob : SyscallAbi :=
  { cName := "zx_vmar_map_iob", shortSuffix := "vmar_map_iob", upperName := "ZX_VMAR_MAP_IOB", slot := 103, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "ZxVmOption", width := .w32, loc := .reg 1 }, { name := "vmar_offset", rustType := "usize", width := .x64, loc := .reg 2 }, { name := "ep", rustType := "ZxHandle", width := .w32, loc := .reg 3 }, { name := "region_index", rustType := "u32", width := .w32, loc := .reg 4 }, { name := "region_offset", rustType := "u64", width := .x64, loc := .reg 5 }, { name := "region_length", rustType := "usize", width := .x64, loc := .reg 6 }, { name := "mapped_addr", rustType := "*mut ZxVaddr", width := .x64, loc := .reg 7 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_system_powerctl : SyscallAbi :=
  { cName := "zx_system_powerctl", shortSuffix := "system_powerctl", upperName := "ZX_SYSTEM_POWERCTL", slot := 104, params := [{ name := "resource", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "cmd", rustType := "u32", width := .w32, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_system_get_num_cpus : SyscallAbi :=
  { cName := "zx_system_get_num_cpus", shortSuffix := "system_get_num_cpus", upperName := "ZX_SYSTEM_GET_NUM_CPUS", slot := 105, params := [], rustRet := "u32", category := .basic, isVdsocall := true, isConst := true, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_system_get_physmem : SyscallAbi :=
  { cName := "zx_system_get_physmem", shortSuffix := "system_get_physmem", upperName := "ZX_SYSTEM_GET_PHYSMEM", slot := 106, params := [], rustRet := "u64", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_system_get_features : SyscallAbi :=
  { cName := "zx_system_get_features", shortSuffix := "system_get_features", upperName := "ZX_SYSTEM_GET_FEATURES", slot := 107, params := [{ name := "kind", rustType := "u32", width := .w32, loc := .reg 0 }, { name := "features", rustType := "*mut u32", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_system_get_dcache_line_size : SyscallAbi :=
  { cName := "zx_system_get_dcache_line_size", shortSuffix := "system_get_dcache_line_size", upperName := "ZX_SYSTEM_GET_DCACHE_LINE_SIZE", slot := 108, params := [], rustRet := "u32", category := .basic, isVdsocall := true, isConst := true, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_system_get_version_string : SyscallAbi :=
  { cName := "zx_system_get_version_string", shortSuffix := "system_get_version_string", upperName := "ZX_SYSTEM_GET_VERSION_STRING", slot := 109, params := [], rustRet := "ZxStringView", category := .basic, isVdsocall := true, isConst := true, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_system_watch_memory_stall : SyscallAbi :=
  { cName := "zx_system_watch_memory_stall", shortSuffix := "system_watch_memory_stall", upperName := "ZX_SYSTEM_WATCH_MEMORY_STALL", slot := 110, params := [{ name := "resource", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "kind", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "threshold", rustType := "ZxDuration", width := .x64, loc := .reg 2 }, { name := "window", rustType := "ZxDuration", width := .x64, loc := .reg 3 }, { name := "event", rustType := "*mut ZxHandle", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_cache_flush : SyscallAbi :=
  { cName := "zx_cache_flush", shortSuffix := "cache_flush", upperName := "ZX_CACHE_FLUSH", slot := 111, params := [{ name := "addr", rustType := "*const u8", width := .x64, loc := .reg 0 }, { name := "size", rustType := "usize", width := .x64, loc := .reg 1 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := true, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_thread_legacy_yield : SyscallAbi :=
  { cName := "zx_thread_legacy_yield", shortSuffix := "thread_legacy_yield", upperName := "ZX_THREAD_LEGACY_YIELD", slot := 112, params := [{ name := "options", rustType := "u32", width := .w32, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_thread_read_state : SyscallAbi :=
  { cName := "zx_thread_read_state", shortSuffix := "thread_read_state", upperName := "ZX_THREAD_READ_STATE", slot := 113, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "kind", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "buffer", rustType := "*mut u8", width := .x64, loc := .reg 2 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_debug_read : SyscallAbi :=
  { cName := "zx_debug_read", shortSuffix := "debug_read", upperName := "ZX_DEBUG_READ", slot := 114, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "buffer", rustType := "*mut u8", width := .x64, loc := .reg 1 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 2 }, { name := "actual", rustType := "*mut usize", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_debug_write : SyscallAbi :=
  { cName := "zx_debug_write", shortSuffix := "debug_write", upperName := "ZX_DEBUG_WRITE", slot := 115, params := [{ name := "buffer", rustType := "*const u8", width := .x64, loc := .reg 0 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_futex_wait : SyscallAbi :=
  { cName := "zx_futex_wait", shortSuffix := "futex_wait", upperName := "ZX_FUTEX_WAIT", slot := 116, params := [{ name := "value_ptr", rustType := "*const ZxFutex", width := .x64, loc := .reg 0 }, { name := "current_value", rustType := "i32", width := .w32, loc := .reg 1 }, { name := "new_futex_owner", rustType := "ZxHandle", width := .w32, loc := .reg 2 }, { name := "deadline", rustType := "ZxInstantMono", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_futex_wake : SyscallAbi :=
  { cName := "zx_futex_wake", shortSuffix := "futex_wake", upperName := "ZX_FUTEX_WAKE", slot := 117, params := [{ name := "value_ptr", rustType := "*const ZxFutex", width := .x64, loc := .reg 0 }, { name := "wake_count", rustType := "u32", width := .w32, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_futex_requeue : SyscallAbi :=
  { cName := "zx_futex_requeue", shortSuffix := "futex_requeue", upperName := "ZX_FUTEX_REQUEUE", slot := 118, params := [{ name := "value_ptr", rustType := "*const ZxFutex", width := .x64, loc := .reg 0 }, { name := "wake_count", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "current_value", rustType := "i32", width := .w32, loc := .reg 2 }, { name := "requeue_ptr", rustType := "*const ZxFutex", width := .x64, loc := .reg 3 }, { name := "requeue_count", rustType := "u32", width := .w32, loc := .reg 4 }, { name := "new_requeue_owner", rustType := "ZxHandle", width := .w32, loc := .reg 5 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_futex_wake_single_owner : SyscallAbi :=
  { cName := "zx_futex_wake_single_owner", shortSuffix := "futex_wake_single_owner", upperName := "ZX_FUTEX_WAKE_SINGLE_OWNER", slot := 119, params := [{ name := "value_ptr", rustType := "*const ZxFutex", width := .x64, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_futex_requeue_single_owner : SyscallAbi :=
  { cName := "zx_futex_requeue_single_owner", shortSuffix := "futex_requeue_single_owner", upperName := "ZX_FUTEX_REQUEUE_SINGLE_OWNER", slot := 120, params := [{ name := "value_ptr", rustType := "*const ZxFutex", width := .x64, loc := .reg 0 }, { name := "current_value", rustType := "i32", width := .w32, loc := .reg 1 }, { name := "requeue_ptr", rustType := "*const ZxFutex", width := .x64, loc := .reg 2 }, { name := "requeue_count", rustType := "u32", width := .w32, loc := .reg 3 }, { name := "new_requeue_owner", rustType := "ZxHandle", width := .w32, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_futex_get_owner : SyscallAbi :=
  { cName := "zx_futex_get_owner", shortSuffix := "futex_get_owner", upperName := "ZX_FUTEX_GET_OWNER", slot := 121, params := [{ name := "value_ptr", rustType := "*const ZxFutex", width := .x64, loc := .reg 0 }, { name := "koid", rustType := "*mut ZxKoid", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_thread_start_regs : SyscallAbi :=
  { cName := "zx_thread_start_regs", shortSuffix := "thread_start_regs", upperName := "ZX_THREAD_START_REGS", slot := 122, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "pc", rustType := "u64", width := .x64, loc := .reg 1 }, { name := "sp", rustType := "u64", width := .x64, loc := .reg 2 }, { name := "arg1", rustType := "u64", width := .x64, loc := .reg 3 }, { name := "arg2", rustType := "u64", width := .x64, loc := .reg 4 }, { name := "tp", rustType := "u64", width := .x64, loc := .reg 5 }, { name := "abi_reg", rustType := "u64", width := .x64, loc := .reg 6 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_interrupt_create : SyscallAbi :=
  { cName := "zx_interrupt_create", shortSuffix := "interrupt_create", upperName := "ZX_INTERRUPT_CREATE", slot := 123, params := [{ name := "src_obj", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "src_num", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 2 }, { name := "out_handle", rustType := "*mut ZxHandle", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_interrupt_bind : SyscallAbi :=
  { cName := "zx_interrupt_bind", shortSuffix := "interrupt_bind", upperName := "ZX_INTERRUPT_BIND", slot := 124, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "port_handle", rustType := "ZxHandle", width := .w32, loc := .reg 1 }, { name := "key", rustType := "u64", width := .x64, loc := .reg 2 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_interrupt_wait : SyscallAbi :=
  { cName := "zx_interrupt_wait", shortSuffix := "interrupt_wait", upperName := "ZX_INTERRUPT_WAIT", slot := 125, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "out_timestamp", rustType := "*mut ZxTime", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := true }
def abi_zx_interrupt_ack : SyscallAbi :=
  { cName := "zx_interrupt_ack", shortSuffix := "interrupt_ack", upperName := "ZX_INTERRUPT_ACK", slot := 126, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_interrupt_trigger : SyscallAbi :=
  { cName := "zx_interrupt_trigger", shortSuffix := "interrupt_trigger", upperName := "ZX_INTERRUPT_TRIGGER", slot := 127, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "timestamp", rustType := "ZxTime", width := .x64, loc := .reg 2 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_interrupt_destroy : SyscallAbi :=
  { cName := "zx_interrupt_destroy", shortSuffix := "interrupt_destroy", upperName := "ZX_INTERRUPT_DESTROY", slot := 128, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmo_create_physical : SyscallAbi :=
  { cName := "zx_vmo_create_physical", shortSuffix := "vmo_create_physical", upperName := "ZX_VMO_CREATE_PHYSICAL", slot := 129, params := [{ name := "resource", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "paddr", rustType := "ZxPaddr", width := .x64, loc := .reg 1 }, { name := "size", rustType := "usize", width := .x64, loc := .reg 2 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmo_set_cache_policy : SyscallAbi :=
  { cName := "zx_vmo_set_cache_policy", shortSuffix := "vmo_set_cache_policy", upperName := "ZX_VMO_SET_CACHE_POLICY", slot := 130, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "cache_policy", rustType := "u32", width := .w32, loc := .reg 1 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_vmo_create_contiguous : SyscallAbi :=
  { cName := "zx_vmo_create_contiguous", shortSuffix := "vmo_create_contiguous", upperName := "ZX_VMO_CREATE_CONTIGUOUS", slot := 131, params := [{ name := "bti", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "size", rustType := "usize", width := .x64, loc := .reg 1 }, { name := "alignment_log2", rustType := "u32", width := .w32, loc := .reg 2 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_iommu_create : SyscallAbi :=
  { cName := "zx_iommu_create", shortSuffix := "iommu_create", upperName := "ZX_IOMMU_CREATE", slot := 132, params := [{ name := "resource", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "type_", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "desc", rustType := "*const u8", width := .x64, loc := .reg 2 }, { name := "desc_size", rustType := "usize", width := .x64, loc := .reg 3 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 4 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_bti_create : SyscallAbi :=
  { cName := "zx_bti_create", shortSuffix := "bti_create", upperName := "ZX_BTI_CREATE", slot := 133, params := [{ name := "iommu", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "bti_id", rustType := "u64", width := .x64, loc := .reg 2 }, { name := "out", rustType := "*mut ZxHandle", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_bti_pin : SyscallAbi :=
  { cName := "zx_bti_pin", shortSuffix := "bti_pin", upperName := "ZX_BTI_PIN", slot := 134, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "vmo", rustType := "ZxHandle", width := .w32, loc := .reg 2 }, { name := "offset", rustType := "u64", width := .x64, loc := .reg 3 }, { name := "size", rustType := "u64", width := .x64, loc := .reg 4 }, { name := "addrs", rustType := "*mut ZxPaddr", width := .x64, loc := .reg 5 }, { name := "num_addrs", rustType := "usize", width := .x64, loc := .reg 6 }, { name := "pmt", rustType := "*mut ZxHandle", width := .x64, loc := .reg 7 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_bti_release_quarantine : SyscallAbi :=
  { cName := "zx_bti_release_quarantine", shortSuffix := "bti_release_quarantine", upperName := "ZX_BTI_RELEASE_QUARANTINE", slot := 135, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_pmt_unpin : SyscallAbi :=
  { cName := "zx_pmt_unpin", shortSuffix := "pmt_unpin", upperName := "ZX_PMT_UNPIN", slot := 136, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }], rustRet := "ZxStatus", category := .basic, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_cprng_draw_once : SyscallAbi :=
  { cName := "zx_cprng_draw_once", shortSuffix := "cprng_draw_once", upperName := "ZX_CPRNG_DRAW_ONCE", slot := 137, params := [{ name := "buffer", rustType := "*mut u8", width := .x64, loc := .reg 0 }, { name := "buffer_size", rustType := "usize", width := .x64, loc := .reg 1 }], rustRet := "ZxStatus", category := .internal, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_call_noretry : SyscallAbi :=
  { cName := "zx_channel_call_noretry", shortSuffix := "channel_call_noretry", upperName := "ZX_CHANNEL_CALL_NORETRY", slot := 138, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "deadline", rustType := "ZxInstantMono", width := .x64, loc := .reg 2 }, { name := "args", rustType := "*const ZxChannelCallArgs", width := .x64, loc := .reg 3 }, { name := "actual_bytes", rustType := "*mut u32", width := .x64, loc := .reg 4 }, { name := "actual_handles", rustType := "*mut u32", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .internal, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_call_finish : SyscallAbi :=
  { cName := "zx_channel_call_finish", shortSuffix := "channel_call_finish", upperName := "ZX_CHANNEL_CALL_FINISH", slot := 139, params := [{ name := "deadline", rustType := "ZxInstantMono", width := .x64, loc := .reg 0 }, { name := "args", rustType := "*const ZxChannelCallArgs", width := .x64, loc := .reg 1 }, { name := "actual_bytes", rustType := "*mut u32", width := .x64, loc := .reg 2 }, { name := "actual_handles", rustType := "*mut u32", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .internal, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_call_etc_noretry : SyscallAbi :=
  { cName := "zx_channel_call_etc_noretry", shortSuffix := "channel_call_etc_noretry", upperName := "ZX_CHANNEL_CALL_ETC_NORETRY", slot := 140, params := [{ name := "handle", rustType := "ZxHandle", width := .w32, loc := .reg 0 }, { name := "options", rustType := "u32", width := .w32, loc := .reg 1 }, { name := "deadline", rustType := "ZxInstantMono", width := .x64, loc := .reg 2 }, { name := "args", rustType := "*mut ZxChannelCallEtcArgs", width := .x64, loc := .reg 3 }, { name := "actual_bytes", rustType := "*mut u32", width := .x64, loc := .reg 4 }, { name := "actual_handles", rustType := "*mut u32", width := .x64, loc := .reg 5 }], rustRet := "ZxStatus", category := .internal, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }
def abi_zx_channel_call_etc_finish : SyscallAbi :=
  { cName := "zx_channel_call_etc_finish", shortSuffix := "channel_call_etc_finish", upperName := "ZX_CHANNEL_CALL_ETC_FINISH", slot := 141, params := [{ name := "deadline", rustType := "ZxInstantMono", width := .x64, loc := .reg 0 }, { name := "args", rustType := "*mut ZxChannelCallEtcArgs", width := .x64, loc := .reg 1 }, { name := "actual_bytes", rustType := "*mut u32", width := .x64, loc := .reg 2 }, { name := "actual_handles", rustType := "*mut u32", width := .x64, loc := .reg 3 }], rustRet := "ZxStatus", category := .internal, isVdsocall := false, isConst := false, isTestonly := false, noreturn := false, blocking := false }

def syscallCount : Nat := 142

def syscallAbis : List SyscallAbi := [
  abi_zx_process_exit,
  abi_zx_handle_close,
  abi_zx_handle_duplicate,
  abi_zx_channel_create,
  abi_zx_channel_read,
  abi_zx_channel_write,
  abi_zx_channel_read_etc,
  abi_zx_channel_write_etc,
  abi_zx_eventpair_create,
  abi_zx_object_wait_one,
  abi_zx_object_wait_async,
  abi_zx_port_create,
  abi_zx_port_wait,
  abi_zx_vmo_create,
  abi_zx_vmar_map,
  abi_zx_vmar_unmap,
  abi_zx_channel_call,
  abi_zx_process_create,
  abi_zx_thread_create,
  abi_zx_process_start,
  abi_zx_vmar_allocate,
  abi_zx_vmar_destroy,
  abi_zx_vmo_read,
  abi_zx_vmo_write,
  abi_zx_vmo_create_child,
  abi_zx_vmo_get_size,
  abi_zx_system_get_page_size,
  abi_zx_object_get_property,
  abi_zx_object_set_property,
  abi_zx_handle_replace,
  abi_zx_vmo_replace_as_executable,
  abi_zx_resource_create,
  abi_zx_iob_writev,
  abi_zx_stream_create,
  abi_zx_stream_readv,
  abi_zx_stream_readv_at,
  abi_zx_stream_writev,
  abi_zx_stream_writev_at,
  abi_zx_stream_seek,
  abi_zx_event_create,
  abi_zx_object_signal,
  abi_zx_object_signal_peer,
  abi_zx_clock_get_monotonic,
  abi_zx_system_get_event,
  abi_zx_profile_create,
  abi_zx_object_set_profile,
  abi_zx_clock_get_boot,
  abi_zx_port_cancel_key,
  abi_zx_vmar_protect,
  abi_zx_cprng_draw,
  abi_zx_port_queue,
  abi_zx_thread_start,
  abi_zx_thread_exit,
  abi_zx_object_get_info,
  abi_zx_object_get_child,
  abi_zx_object_wait_many,
  abi_zx_job_create,
  abi_zx_job_set_policy,
  abi_zx_job_set_critical,
  abi_zx_task_kill,
  abi_zx_task_suspend,
  abi_zx_task_create_exception_channel,
  abi_zx_exception_get_thread,
  abi_zx_exception_get_process,
  abi_zx_process_read_memory,
  abi_zx_process_write_memory,
  abi_zx_socket_create,
  abi_zx_socket_read,
  abi_zx_socket_write,
  abi_zx_socket_set_disposition,
  abi_zx_fifo_create,
  abi_zx_fifo_read,
  abi_zx_fifo_write,
  abi_zx_iob_create,
  abi_zx_counter_create,
  abi_zx_counter_add,
  abi_zx_counter_read,
  abi_zx_counter_write,
  abi_zx_channel_call_etc,
  abi_zx_handle_close_many,
  abi_zx_handle_check_valid,
  abi_zx_timer_create,
  abi_zx_timer_set,
  abi_zx_timer_cancel,
  abi_zx_clock_create,
  abi_zx_clock_read,
  abi_zx_clock_update,
  abi_zx_clock_get_details,
  abi_zx_nanosleep,
  abi_zx_deadline_after,
  abi_zx_ticks_get,
  abi_zx_ticks_get_boot,
  abi_zx_ticks_per_second,
  abi_zx_debuglog_create,
  abi_zx_debuglog_write,
  abi_zx_debuglog_read,
  abi_zx_vmo_set_size,
  abi_zx_vmo_get_stream_size,
  abi_zx_vmo_set_stream_size,
  abi_zx_vmo_op_range,
  abi_zx_vmo_transfer_data,
  abi_zx_vmar_op_range,
  abi_zx_vmar_map_clock,
  abi_zx_vmar_map_iob,
  abi_zx_system_powerctl,
  abi_zx_system_get_num_cpus,
  abi_zx_system_get_physmem,
  abi_zx_system_get_features,
  abi_zx_system_get_dcache_line_size,
  abi_zx_system_get_version_string,
  abi_zx_system_watch_memory_stall,
  abi_zx_cache_flush,
  abi_zx_thread_legacy_yield,
  abi_zx_thread_read_state,
  abi_zx_debug_read,
  abi_zx_debug_write,
  abi_zx_futex_wait,
  abi_zx_futex_wake,
  abi_zx_futex_requeue,
  abi_zx_futex_wake_single_owner,
  abi_zx_futex_requeue_single_owner,
  abi_zx_futex_get_owner,
  abi_zx_thread_start_regs,
  abi_zx_interrupt_create,
  abi_zx_interrupt_bind,
  abi_zx_interrupt_wait,
  abi_zx_interrupt_ack,
  abi_zx_interrupt_trigger,
  abi_zx_interrupt_destroy,
  abi_zx_vmo_create_physical,
  abi_zx_vmo_set_cache_policy,
  abi_zx_vmo_create_contiguous,
  abi_zx_iommu_create,
  abi_zx_bti_create,
  abi_zx_bti_pin,
  abi_zx_bti_release_quarantine,
  abi_zx_pmt_unpin,
  abi_zx_cprng_draw_once,
  abi_zx_channel_call_noretry,
  abi_zx_channel_call_finish,
  abi_zx_channel_call_etc_noretry,
  abi_zx_channel_call_etc_finish
]

def syscallNames : List String := [
  "zx_process_exit",
  "zx_handle_close",
  "zx_handle_duplicate",
  "zx_channel_create",
  "zx_channel_read",
  "zx_channel_write",
  "zx_channel_read_etc",
  "zx_channel_write_etc",
  "zx_eventpair_create",
  "zx_object_wait_one",
  "zx_object_wait_async",
  "zx_port_create",
  "zx_port_wait",
  "zx_vmo_create",
  "zx_vmar_map",
  "zx_vmar_unmap",
  "zx_channel_call",
  "zx_process_create",
  "zx_thread_create",
  "zx_process_start",
  "zx_vmar_allocate",
  "zx_vmar_destroy",
  "zx_vmo_read",
  "zx_vmo_write",
  "zx_vmo_create_child",
  "zx_vmo_get_size",
  "zx_system_get_page_size",
  "zx_object_get_property",
  "zx_object_set_property",
  "zx_handle_replace",
  "zx_vmo_replace_as_executable",
  "zx_resource_create",
  "zx_iob_writev",
  "zx_stream_create",
  "zx_stream_readv",
  "zx_stream_readv_at",
  "zx_stream_writev",
  "zx_stream_writev_at",
  "zx_stream_seek",
  "zx_event_create",
  "zx_object_signal",
  "zx_object_signal_peer",
  "zx_clock_get_monotonic",
  "zx_system_get_event",
  "zx_profile_create",
  "zx_object_set_profile",
  "zx_clock_get_boot",
  "zx_port_cancel_key",
  "zx_vmar_protect",
  "zx_cprng_draw",
  "zx_port_queue",
  "zx_thread_start",
  "zx_thread_exit",
  "zx_object_get_info",
  "zx_object_get_child",
  "zx_object_wait_many",
  "zx_job_create",
  "zx_job_set_policy",
  "zx_job_set_critical",
  "zx_task_kill",
  "zx_task_suspend",
  "zx_task_create_exception_channel",
  "zx_exception_get_thread",
  "zx_exception_get_process",
  "zx_process_read_memory",
  "zx_process_write_memory",
  "zx_socket_create",
  "zx_socket_read",
  "zx_socket_write",
  "zx_socket_set_disposition",
  "zx_fifo_create",
  "zx_fifo_read",
  "zx_fifo_write",
  "zx_iob_create",
  "zx_counter_create",
  "zx_counter_add",
  "zx_counter_read",
  "zx_counter_write",
  "zx_channel_call_etc",
  "zx_handle_close_many",
  "zx_handle_check_valid",
  "zx_timer_create",
  "zx_timer_set",
  "zx_timer_cancel",
  "zx_clock_create",
  "zx_clock_read",
  "zx_clock_update",
  "zx_clock_get_details",
  "zx_nanosleep",
  "zx_deadline_after",
  "zx_ticks_get",
  "zx_ticks_get_boot",
  "zx_ticks_per_second",
  "zx_debuglog_create",
  "zx_debuglog_write",
  "zx_debuglog_read",
  "zx_vmo_set_size",
  "zx_vmo_get_stream_size",
  "zx_vmo_set_stream_size",
  "zx_vmo_op_range",
  "zx_vmo_transfer_data",
  "zx_vmar_op_range",
  "zx_vmar_map_clock",
  "zx_vmar_map_iob",
  "zx_system_powerctl",
  "zx_system_get_num_cpus",
  "zx_system_get_physmem",
  "zx_system_get_features",
  "zx_system_get_dcache_line_size",
  "zx_system_get_version_string",
  "zx_system_watch_memory_stall",
  "zx_cache_flush",
  "zx_thread_legacy_yield",
  "zx_thread_read_state",
  "zx_debug_read",
  "zx_debug_write",
  "zx_futex_wait",
  "zx_futex_wake",
  "zx_futex_requeue",
  "zx_futex_wake_single_owner",
  "zx_futex_requeue_single_owner",
  "zx_futex_get_owner",
  "zx_thread_start_regs",
  "zx_interrupt_create",
  "zx_interrupt_bind",
  "zx_interrupt_wait",
  "zx_interrupt_ack",
  "zx_interrupt_trigger",
  "zx_interrupt_destroy",
  "zx_vmo_create_physical",
  "zx_vmo_set_cache_policy",
  "zx_vmo_create_contiguous",
  "zx_iommu_create",
  "zx_bti_create",
  "zx_bti_pin",
  "zx_bti_release_quarantine",
  "zx_pmt_unpin",
  "zx_cprng_draw_once",
  "zx_channel_call_noretry",
  "zx_channel_call_finish",
  "zx_channel_call_etc_noretry",
  "zx_channel_call_etc_finish"
]

end

end Sdk.Vx.Tcb.Zircon.Types
