// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_DEBUG_AGENT_DEBUGGED_PROCESS_H_
#define SRC_DEVELOPER_DEBUG_DEBUG_AGENT_DEBUGGED_PROCESS_H_

#include <zircon/types.h>

#include <map>
#include <memory>
#include <set>
#include <vector>

#include <fbl/unique_fd.h>

#include "src/developer/debug/debug_agent/debugged_thread.h"
#include "src/developer/debug/debug_agent/module_list.h"
#include "src/developer/debug/debug_agent/process_handle.h"
#include "src/developer/debug/debug_agent/process_handle_observer.h"
#include "src/developer/debug/debug_agent/stdio_handles.h"
#include "src/developer/debug/debug_agent/suspend_handle.h"
#include "src/developer/debug/debug_agent/time.h"
#include "src/developer/debug/ipc/protocol.h"
#include "src/developer/debug/shared/message_loop.h"
#include "src/lib/fxl/macros.h"
#include "src/lib/fxl/memory/weak_ptr.h"

namespace debug_agent {

class Breakpoint;
class DebugAgent;
class HardwareBreakpoint;
class ProcessBreakpoint;
class ProcessWatchpoint;
class SoftwareBreakpoint;
class Watchpoint;

struct DebuggedProcessCreateInfo {
  explicit DebuggedProcessCreateInfo(std::unique_ptr<ProcessHandle> handle);

  // Required.
  std::unique_ptr<ProcessHandle> handle;

  // Optional.
  StdioHandles stdio;

  // Whether this process was obtained via a process limbo.
  // This is relevant when attempting to kill the process, as handles obtained via the limbo do not
  // have the ZX_RIGHT_DESTROY right. The way to "kill" them is to re send them to the limbo and
  // then release it from it.
  bool from_limbo = false;

  // See documentation in AttachConfig.
  debug_ipc::AttachConfig::Priority priority = debug_ipc::AttachConfig::Priority::kStrong;
};

class DebuggedProcess : public ProcessHandleObserver {
 public:
  using WatchpointMap =
      std::map<debug::AddressRange, std::unique_ptr<Watchpoint>, debug::AddressRangeBeginCmp>;

  // Caller must call Init after construction.
  explicit DebuggedProcess(DebugAgent*);
  virtual ~DebuggedProcess();

  zx_koid_t koid() const { return process_handle_->GetKoid(); }
  DebugAgent* debug_agent() const { return debug_agent_; }

  const ProcessHandle& process_handle() const { return *process_handle_; }
  ProcessHandle& process_handle() { return *process_handle_; }

  // TODO(brettw) remove this and have all callers use thread_handle().
  NativeProcessHandle& handle() { return process_handle_->GetNativeHandle(); }
  const NativeProcessHandle& handle() const { return process_handle_->GetNativeHandle(); }

  const ModuleList& module_list() const { return module_list_; }

  // The object is not usable if |Init| is not called or fails.
  debug::Status Init(DebuggedProcessCreateInfo create_info);

  // Upgrades a minimally tracked (!IsAttached()) process to claim its debugger exception channel
  // with |priority| (must be > kMinimal).
  debug::Status AttachNow(
      debug_ipc::AttachConfig::Priority priority = debug_ipc::AttachConfig::Priority::kStrong);
  bool IsAttached() const;
  debug_ipc::AttachConfig::Priority GetAttachPriority() const;

  void SetStdout(OwnedStdioHandle handle);
  void SetStderr(OwnedStdioHandle handle);

  // IPC handlers.
  void OnResume(const debug_ipc::ResumeRequest& request);
  void OnReadMemory(const debug_ipc::ReadMemoryRequest& request, debug_ipc::ReadMemoryReply* reply);
  void OnKill(const debug_ipc::KillRequest& request, debug_ipc::KillReply* reply);
  void OnAddressSpace(const debug_ipc::AddressSpaceRequest& request,
                      debug_ipc::AddressSpaceReply* reply);
  void OnModules(debug_ipc::ModulesReply* reply);
  void OnWriteMemory(const debug_ipc::WriteMemoryRequest& request,
                     debug_ipc::WriteMemoryReply* reply);
  void OnLoadInfoHandleTable(const debug_ipc::LoadInfoHandleTableRequest& request,
                             debug_ipc::LoadInfoHandleTableReply* reply);
  void OnSaveMinidump(const debug_ipc::SaveMinidumpRequest& request,
                      debug_ipc::SaveMinidumpReply* reply);

  void InjectThreadForTest(std::unique_ptr<DebuggedThread> thread);

  // Holds the in-flight state between BeginClientSuspendAllThreads and
  // FinishClientSuspendAllThreads so callers suspending multiple processes can issue kernel
  // suspends concurrently before waiting for threads to stop.
  struct PendingProcessSuspend {
    std::unique_ptr<SuspendHandle> process_suspend;
    std::vector<debug_ipc::ProcessThreadId> newly_suspended_threads;
  };

  // Begins suspending all threads in the process without waiting for them to stop. When
  // except_thread is ZX_KOID_INVALID and the platform supports process-level suspension, this
  // acquires a temporary process suspend token that FinishClientSuspendAllThreads converts to
  // per-thread suspend tokens after coalescing newly spawned threads.
  PendingProcessSuspend BeginClientSuspendAllThreads(zx_koid_t except_thread);

  // Completes a suspend started by BeginClientSuspendAllThreads against the given shared deadline,
  // coalescing any threads spawned while the process was stopping.
  std::vector<debug_ipc::ProcessThreadId> FinishClientSuspendAllThreads(
      PendingProcessSuspend pending, TickTimePoint deadline);

  // Synchronously pauses all threads in the process from the perspective of the client, waiting up
  // to |deadline| for each thread to settle. When |except_thread| is ZX_KOID_INVALID and the
  // process handle supports process-level suspension, acquires a temporary process suspend token to
  // coalesce newly spawned threads before handing off to per-thread client suspend tokens;
  // otherwise falls back to bounded per-thread coalescing passes.
  //
  // Newly discovered untracked threads are adopted and reported via NotifyThreadStarting (unless
  // attached and held in ZX_EXCP_THREAD_STARTING, which is deferred to OnThreadStarting).
  //
  // The affected threads are returned. Threads already in a client suspend or whose suspend fails
  // are omitted.
  std::vector<debug_ipc::ProcessThreadId> ClientSuspendAllThreads(
      zx_koid_t except_thread = ZX_KOID_INVALID,
      TickTimePoint deadline = DebuggedThread::DefaultSuspendDeadline());

  // Returns the thread or null if there is no known thread for this koid.
  DebuggedThread* GetThread(zx_koid_t thread_koid) const;
  std::vector<DebuggedThread*> GetThreads() const;

  // Populates the thread map with the current threads for this process.
  // This function notifies the client of newly discovered threads. When |running_thread_koid|
  // matches a newly discovered thread, that thread is reported as running without querying OS
  // state.
  void PopulateCurrentThreads(zx_koid_t running_thread_koid = ZX_KOID_INVALID);

  // Returns the information for all current threads. This gets minimal stacks.
  std::vector<debug_ipc::ThreadRecord> GetThreadRecords() const;

  // ProcessHandleObserver implementation.
  void OnProcessTerminated() override;
  void OnThreadStarting(std::unique_ptr<ExceptionHandle> exception) override;
  void OnThreadExiting(std::unique_ptr<ExceptionHandle> exception) override;
  void OnException(std::unique_ptr<ExceptionHandle> exception) override;
  void OnException(std::unique_ptr<ExceptionHandle> exception, bool supports_second_chance);
  void OnProcessStarting(std::unique_ptr<ProcessHandle> new_process_handle) override;

  // Checks if a breakpoint at the given address is the loader's internal one.
  // If it is, handles it and returns true. If it's not, does nothing and returns false.
  bool HandleLoaderBreakpoint(uint64_t address);

  // Refreshes the module list and sends a NotifyModules notification with |should_resume|.
  void SendModules(bool should_resume);

  // Suspends all threads and sends the refreshed module list with should_resume = true.
  // The client expects the threads to be suspended so it can resolve breakpoints and resume them.
  virtual void SuspendAndSendModules();

  // Looks for breakpoints at the given address. Null if no breakpoints are at that address.
  virtual SoftwareBreakpoint* FindSoftwareBreakpoint(uint64_t address) const;
  virtual HardwareBreakpoint* FindHardwareBreakpoint(uint64_t address) const;
  virtual Watchpoint* FindWatchpoint(const debug::AddressRange&) const;

  debug::Status RegisterBreakpoint(Breakpoint* bp, uint64_t address);
  void UnregisterBreakpoint(Breakpoint* bp, uint64_t address);

  debug::Status RegisterWatchpoint(Breakpoint* bp, const debug::AddressRange& range);
  void UnregisterWatchpoint(Breakpoint* bp, const debug::AddressRange& range);

  // Each time a thread attempts to step over a breakpoint, the breakpoint will enqueue itself and
  // the thread into the step over queue. The step over queue is used so that there is only one
  // breakpoint being stepped over at a time.
  //
  // Enqueuing the breakpoint does not mean that the step over begins immediately, but rather the
  // process will call the |ExecuteStepOver| method on the breakpoint once its turn has come up in
  // the queue.
  //
  // In some error cases this might happen twice for the same thread. For example, if there is an
  // error clearing the breakpoint instruction, attempting to clear it and then single-step it will
  // just hit the same breakpoint again and the "step over" will never complete.
  //
  // If this happens the original "step over" request will be silently dropped. Otherwise, the
  // step queue will be recursively waiting for itself and can never continue. All other breakpoints
  // will still be waiting behind this failed step, but at least it could theoretically continue if
  // the breakpoint clearing works in a future try.
  void EnqueueStepOver(ProcessBreakpoint* process_breakpoint, DebuggedThread* thread);

  // Called by the currently stepping over breakpoint when it's done. It will execute the next
  // enqueued breakpoint. If there are no more breakpoints enqueued, this will let all the
  // breakpoints know so that it can resume the stepped over threads.
  void OnBreakpointFinishedSteppingOver();

  // Gracefully detaches from the underlying zircon process:
  //
  // 1. Remove all installed breakpoints (software, hardware, and watchpoints) and clear
  // step_over_queue_; OnProcessDetaching() clears each thread's current_breakpoint_
  // unconditionally.
  //
  // 2. Detach each thread via DebuggedThread::OnProcessDetaching(). Debugger-owned exceptions
  // resolve as handled, while non-debug, limbo, and unmatched debug exceptions release with
  // TRY_NEXT (restoring any rewound software breakpoint IP) without altering strategy so downstream
  // handlers observe them. Active single-step state and client suspensions are also cleared.
  //
  // 3. Unbind from process notifications.
  void DetachFromProcess();

  // Queue of breakpoints that are currently being stepped over.
  //
  // As stepping over requires suspending all the threads, doing multiple at a time has a fair
  // chance of introducing deadlocks. We use this queue to serialize the stepping over, so only
  // one process breakpoint is being stepped over at a time.
  struct StepOverTicket {
    fxl::WeakPtr<ProcessBreakpoint> process_breakpoint;
    fxl::WeakPtr<DebuggedThread> thread;

    bool is_valid() const { return !!process_breakpoint && !!thread; }
  };
  const std::deque<StepOverTicket>& step_over_queue() const { return step_over_queue_; }

  const std::map<uint64_t, std::unique_ptr<SoftwareBreakpoint>>& software_breakpoints() const {
    return software_breakpoints_;
  }

  const std::map<uint64_t, std::unique_ptr<HardwareBreakpoint>>& hardware_breakpoints() const {
    return hardware_breakpoints_;
  }

  const WatchpointMap& watchpoints() const { return watchpoints_; }

  bool from_limbo() const { return from_limbo_; }

 private:
  // Enumerates untracked suspendable threads from process_handle_, adopts them into threads_, and
  // returns their KOIDs. Skips dying/dead threads and, when attached, untracked threads blocked in
  // ZX_EXCP_THREAD_STARTING (which will arrive via OnThreadStarting). Requires
  // process_handle_->SupportsSuspendTimeThreadDiscovery() to be true.
  std::vector<zx_koid_t> DiscoverSuspendableThreads();

  // Issues asynchronous ClientSuspend(false) for tracked threads (excluding |except_thread| and
  // already client-suspended threads) and returns those that acquired a client suspend token.
  std::vector<debug_ipc::ProcessThreadId> SuspendAllTrackedThreads(zx_koid_t except_thread);

  // Issues asynchronous ClientSuspend(false) for each tracked thread in |thread_koids| that is not
  // already client-suspended and returns those that acquired a client suspend token.
  std::vector<debug_ipc::ProcessThreadId> SuspendThreads(
      const std::vector<zx_koid_t>& thread_koids) const;

  // Waits up to |deadline| for each thread in |thread_ids| not present in |already_waited_koids|
  // to settle into a suspended state.
  void WaitForThreadsSuspension(const std::vector<debug_ipc::ProcessThreadId>& thread_ids,
                                TickTimePoint deadline,
                                const std::set<zx_koid_t>* already_waited_koids = nullptr) const;

  // Sends NotifyThreadStarting for each tracked thread in |thread_koids|.
  void NotifyNewThreads(const std::vector<zx_koid_t>& thread_koids) const;

  // Sends NotifyThreadExiting for |thread_id|.
  void SendThreadExitingNotification(zx_koid_t thread_id);

  void OnStdout(bool close);
  void OnStderr(bool close);

  // Sends a IO notification over to the client.
  void SendIO(debug_ipc::NotifyIO::Type, const std::vector<char>& data);

  // Deletes any elements in the step over queue that are no longer valid. This happens when either
  // the thread or the breakpoint went away while the ticket was waiting within the queue.
  //
  // If the |thread| parameter is non-null, ALL requests from that thread will be deleted in
  // addition to the normal pruning behavior.
  void PruneStepOverQueue(DebuggedThread* optional_thread);

  debug::Status RegisterSoftwareBreakpoint(Breakpoint* bp, uint64_t address);
  void UnregisterSoftwareBreakpoint(Breakpoint* bp, uint64_t address);
  debug::Status RegisterHardwareBreakpoint(Breakpoint* bp, uint64_t address);
  void UnregisterHardwareBreakpoint(Breakpoint* bp, uint64_t address);

  DebugAgent* debug_agent_ = nullptr;  // Non-owning.

  std::unique_ptr<ProcessHandle> process_handle_;

  // Current modules loaded in the process.
  ModuleList module_list_;

  std::map<zx_koid_t, std::unique_ptr<DebuggedThread>> threads_;

  // Indicates that new threads, if discovered, should be suspended.
  // New thread could be spawned even when all known threads are suspended.
  bool suspend_new_threads_ = false;

  // Maps addresses to the ProcessBreakpoint at a location.
  std::map<uint64_t, std::unique_ptr<SoftwareBreakpoint>> software_breakpoints_;
  std::map<uint64_t, std::unique_ptr<HardwareBreakpoint>> hardware_breakpoints_;
  WatchpointMap watchpoints_;

  std::deque<StepOverTicket> step_over_queue_;

  // Non-null only if the corresponding stream is hooked up.
  std::unique_ptr<BufferedStdioHandle> stdout_;
  std::unique_ptr<BufferedStdioHandle> stderr_;

  // Whether this process was obtained from limbo or not. The agent will check this information
  // when it tries to kill this process in order to determine whether the ZX_ERR_BAD_ACCESS is
  // expected (limbo handles do not have ZX_RIGHT_DESTROY right) or it is an actual error.
  bool from_limbo_ = false;

  // Whether or not we are currently "weakly" attached to this process. The process will become
  // "strongly" attached when there is a non-loader breakpoint or an exception. Note the client we
  // are talking to will never be able to install its own breakpoints until symbols are loaded, so
  // if no external event (i.e. an exception from the kernel or a manually installed breakpoint)
  // occurs then the process will exit normally.
  bool is_weakly_attached_ = false;

#ifdef __linux__
  // On Linux we need to manually set a breakpoint in the loader to observe module loads (Fuchsia
  // uses a process property to signal the loader to do it for us).
  uint64_t dl_debug_addr_ = 0;
  std::unique_ptr<Breakpoint> loader_breakpoint_;
#endif

  FXL_DISALLOW_COPY_AND_ASSIGN(DebuggedProcess);
};

}  // namespace debug_agent

#endif  // SRC_DEVELOPER_DEBUG_DEBUG_AGENT_DEBUGGED_PROCESS_H_
