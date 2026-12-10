// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async/cpp/wait.h>
#include <lib/fdio/spawn.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/zx/channel.h>
#include <lib/zx/exception.h>
#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <lib/zx/thread.h>
#include <lib/zx/time.h>
#include <lib/zx/vmar.h>
#include <lib/zx/vmo.h>
#include <zircon/rights.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/debug.h>
#include <zircon/syscalls/exception.h>
#include <zircon/syscalls/object.h>

#include <cstdint>
#include <cstring>
#include <iterator>
#include <map>
#include <memory>
#include <optional>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/debug/debug_agent/component_manager.h"
#include "src/developer/debug/debug_agent/debug_agent.h"
#include "src/developer/debug/debug_agent/debugged_process.h"
#include "src/developer/debug/debug_agent/debugged_thread.h"
#include "src/developer/debug/debug_agent/exception_handle.h"
#include "src/developer/debug/debug_agent/job_debugger_exception_test_helpers.h"
#include "src/developer/debug/debug_agent/job_exception_channel_type.h"
#include "src/developer/debug/debug_agent/job_exception_observer.h"
#include "src/developer/debug/debug_agent/job_handle.h"
#include "src/developer/debug/debug_agent/limbo_provider.h"
#include "src/developer/debug/debug_agent/mock_stream_backend.h"
#include "src/developer/debug/debug_agent/system_interface.h"
#include "src/developer/debug/debug_agent/test_utils.h"
#include "src/developer/debug/debug_agent/zircon_exception_handle.h"
#include "src/developer/debug/debug_agent/zircon_job_handle.h"
#include "src/developer/debug/debug_agent/zircon_utils.h"
#include "src/developer/debug/ipc/protocol.h"
#include "src/developer/debug/ipc/records.h"
#include "src/developer/debug/shared/logging/logging.h"
#include "src/developer/debug/shared/message_loop_fuchsia.h"
#include "src/developer/debug/shared/test_with_loop.h"
#include "src/lib/debug/backtrace-request.h"
#include "src/lib/fxl/macros.h"

namespace debug_agent {
namespace {

using ::testing::ElementsAre;

constexpr zx_rights_t kSameRights = ZX_RIGHT_SAME_RIGHTS;
constexpr zx_signals_t kProcessTerminated = ZX_PROCESS_TERMINATED;
constexpr uint32_t kInfoProcess = ZX_INFO_PROCESS;

template <typename T>
volatile T* VaddrToPtr(zx_vaddr_t addr) {
  return reinterpret_cast<volatile T*>(addr);  // NOLINT(performance-no-int-to-ptr)
}

zx_status_t SpawnChildHelper(const zx::job& job, const char* process_name, const char* filter_arg,
                             zx::process* out_proc, zx_koid_t* out_koid) {
  const char* argv[] = {
      "/pkg/test/debug_agent_unit_tests",
      "--gtest_also_run_disabled_tests",
      filter_arg,
      nullptr,
  };
  const fdio_spawn_action_t actions[] = {
      {
          .action = FDIO_SPAWN_ACTION_SET_NAME,
          .name = {.data = process_name},
      },
  };
  char err_msg[FDIO_SPAWN_ERR_MSG_MAX_LENGTH] = {};
  zx_status_t status = fdio_spawn_etc(
      job.get(), FDIO_SPAWN_CLONE_ALL, "/pkg/test/debug_agent_unit_tests", argv, nullptr,
      std::size(actions), actions, out_proc->reset_and_get_address(), err_msg);
  if (status != ZX_OK) {
    ADD_FAILURE() << "fdio_spawn_etc(" << process_name
                  << ") failed: " << zx_status_get_string(status) << ": " << err_msg;
    return status;
  }
  *out_koid = zircon::KoidForObject(*out_proc);
  return ZX_OK;
}

void WaitForProcessExit(debug::MessageLoop& loop, const zx::process& process,
                        int64_t* out_return_code) {
  bool terminated = false;

  async::Wait wait(process.get(), kProcessTerminated);
  wait.set_handler([&](async_dispatcher_t* dispatcher, async::Wait* w, zx_status_t wait_status,
                       const zx_packet_signal_t* signal) {
    if (wait_status == ZX_ERR_CANCELED) {
      return;
    }
    EXPECT_ZX_EQ(wait_status, ZX_OK);
    terminated = true;
    loop.QuitNow();
  });
  auto cancel_wait = fit::defer([&wait] { wait.Cancel(); });

  ASSERT_ZX_EQ(wait.Begin(debug::MessageLoopFuchsia::Current()->dispatcher()), ZX_OK);
  ASSERT_TRUE(RunLoopWithTimeout(loop));
  ASSERT_TRUE(terminated);

  zx_info_process_t info = {};
  ASSERT_ZX_EQ(process.get_info(kInfoProcess, &info, sizeof(info), nullptr, nullptr), ZX_OK);
  *out_return_code = info.return_code;
}

std::unique_ptr<ZirconJobHandle> DuplicateZirconJobHandle(const zx::job& job) {
  zx::job dup;
  zx_status_t dup_status = job.duplicate(kSameRights, &dup);
  EXPECT_ZX_EQ(dup_status, ZX_OK);
  if (dup_status != ZX_OK) {
    return nullptr;
  }
  return std::make_unique<ZirconJobHandle>(std::move(dup));
}

// Thin SystemInterface rooted at a test-owned live zx::job so DebugAgent attaches and traverses
// live child jobs through its real root_job_ and jobs_ registries.
class ChildJobSystemInterface final : public SystemInterface {
 public:
  explicit ChildJobSystemInterface(zx::job root_job)
      : root_job_(std::move(root_job)), component_manager_(this) {}

  uint32_t GetNumCpus() const override { return zx_system_get_num_cpus(); }
  uint64_t GetPhysicalMemory() const override { return zx_system_get_physmem(); }
  std::unique_ptr<JobHandle> GetRootJob() const override {
    zx::job dup;
    if (root_job_.duplicate(kSameRights, &dup) != ZX_OK) {
      return nullptr;
    }
    return std::make_unique<ZirconJobHandle>(std::move(dup));
  }
  std::unique_ptr<BinaryLauncher> GetLauncher() const override { return nullptr; }
  ComponentManager& GetComponentManager() override { return component_manager_; }
  LimboProvider& GetLimboProvider() override { return limbo_provider_; }
  std::string GetSystemVersion() override { return "Test"; }
  zx_koid_t GetCurrentProcessKoid() const override {
    return zircon::KoidForObject(*zx::process::self());
  }

 private:
  class NoopComponentManager final : public ComponentManager {
   public:
    explicit NoopComponentManager(SystemInterface* system_interface)
        : ComponentManager(system_interface) {}
    void SetDebugAgent(DebugAgent*) override {}
    std::vector<debug_ipc::ComponentInfo> FindComponentInfo(zx_koid_t) const override { return {}; }
    const std::map<std::string, debug_ipc::ComponentInfo>& GetNonElfComponentInfo() const override {
      return non_elf_;
    }
    debug::Status LaunchComponent(std::string) override { return debug::Status("Unsupported"); }
    debug::Status LaunchTest(std::string, std::optional<std::string>,
                             std::vector<std::string>) override {
      return debug::Status("Unsupported");
    }
    bool OnProcessStart(const ProcessHandle&, StdioHandles*, std::string*) override {
      return false;
    }
    void AddReadyCallback(fit::callback<void()>) override {}

   private:
    std::vector<debug_ipc::ComponentInfo> FindComponentInfoWithComparator(
        fit::function<bool(const debug_ipc::ComponentInfo&)>) const override {
      return {};
    }

    std::map<std::string, debug_ipc::ComponentInfo> non_elf_;
  };

  class NoopLimboProvider final : public LimboProvider {
   public:
    bool Valid() const override { return false; }
    bool IsProcessInLimbo(zx_koid_t) const override { return false; }
    const RecordMap& GetLimboRecords() const override { return empty_records_; }
    fit::result<debug::Status, RetrievedException> RetrieveException(zx_koid_t) override {
      return fit::error(debug::Status("Unsupported"));
    }
    debug::Status ReleaseProcess(zx_koid_t) override { return debug::Status("Unsupported"); }

   private:
    RecordMap empty_records_;
  };

  zx::job root_job_;
  NoopComponentManager component_manager_;
  NoopLimboProvider limbo_provider_;
};

// Owns a live child zx::job and kills it on destruction.
class ScopedZxJob {
 public:
  ScopedZxJob() = default;
  ~ScopedZxJob() { Reset(); }

  zx_status_t Init(const zx::job& parent) {
    zx_status_t status = zx::job::create(parent, 0, &job_);
    if (status != ZX_OK) {
      ADD_FAILURE() << "zx::job::create failed: " << zx_status_get_string(status);
    }
    return status;
  }

  void Reset() {
    if (job_.is_valid()) {
      job_.kill();
      job_.reset();
    }
  }

  const zx::job& get() const { return job_; }
  zx_koid_t koid() const { return zircon::KoidForObject(job_); }

 private:
  zx::job job_;

  FXL_DISALLOW_COPY_AND_ASSIGN(ScopedZxJob);
};

// Sets up a live DebugAgent rooted at a test-owned zx::job so child jobs attach in agent->jobs_.
class LiveTestHarness {
 public:
  explicit LiveTestHarness(bool connected = true, DebugAgentOptions options = {}) {
    EXPECT_ZX_EQ(test_root_job_.Init(*zx::job::default_job()), ZX_OK);
    zx::job root_dup;
    if (test_root_job_.get().is_valid()) {
      EXPECT_ZX_EQ(test_root_job_.get().duplicate(kSameRights, &root_dup), ZX_OK);
    }
    agent_ = std::make_unique<DebugAgent>(
        std::make_unique<ChildJobSystemInterface>(std::move(root_dup)), options);
    if (connected) {
      auto stream_backend = std::make_unique<MockStreamBackend>();
      stream_backend_ = stream_backend.get();
      agent_->TakeAndConnectRemoteAPIStream(std::move(stream_backend));

      debug_ipc::HelloRequest request;
      request.version = debug_ipc::kCurrentProtocolVersion;
      debug_ipc::HelloReply reply;
      agent_->OnHello(request, &reply);
    }
  }

  ~LiveTestHarness() {
    test_root_job_.Reset();
    if (agent_) {
      agent_->ClearState();
      agent_.reset();
    }
    debug::LogBackend::Unset();
  }

  DebugAgent* debug_agent() { return agent_.get(); }
  MockStreamBackend* stream_backend() { return stream_backend_; }
  const zx::job& root_zx_job() const { return test_root_job_.get(); }

  DebuggedJob* AttachJob(zx_koid_t job_koid, debug_ipc::AttachConfig::Priority priority =
                                                 debug_ipc::AttachConfig::Priority::kWeak) {
    debug_ipc::AttachRequest request;
    request.koid = job_koid;
    request.config.target = debug_ipc::TaskType::kJob;
    request.config.priority = priority;
    debug_ipc::AttachReply reply;
    agent_->OnAttach(request, &reply);
    EXPECT_TRUE(reply.status.ok()) << reply.status.message();
    DebuggedJob* job = agent_->GetDebuggedJob(job_koid);
    EXPECT_NE(job, nullptr);
    return reply.status.ok() ? job : nullptr;
  }

  zx_status_t CreateAndAttachJob(
      ScopedZxJob* out_job,
      debug_ipc::AttachConfig::Priority priority = debug_ipc::AttachConfig::Priority::kStrong) {
    if (zx_status_t status = out_job->Init(test_root_job_.get()); status != ZX_OK) {
      return status;
    }
    return AttachJob(out_job->koid(), priority) ? ZX_OK : ZX_ERR_INTERNAL;
  }

  void Resume(debug_ipc::ResumeRequest::How how, zx_koid_t process_koid, zx_koid_t thread_koid) {
    debug_ipc::ResumeRequest request;
    request.how = how;
    request.ids.push_back({.process = process_koid, .thread = thread_koid});
    debug_ipc::ResumeReply reply;
    agent_->OnResume(request, &reply);
  }

 private:
  ScopedZxJob test_root_job_;
  MockStreamBackend* stream_backend_ = nullptr;
  std::unique_ptr<DebugAgent> agent_;

  FXL_DISALLOW_COPY_AND_ASSIGN(LiveTestHarness);
};

// Attaches a local kException channel on a live job so TRY_NEXT faults never escape to crashsvc.
class ScopedJobExceptionFallback final : public JobExceptionObserver {
 public:
  using Callback = fit::function<void(std::unique_ptr<ExceptionHandle>)>;

  ScopedJobExceptionFallback() = default;
  ~ScopedJobExceptionFallback() { Reset(); }

  zx_status_t Init(const zx::job& job, Callback cb) {
    cb_ = std::move(cb);
    std::unique_ptr<ZirconJobHandle> handle = DuplicateZirconJobHandle(job);
    if (!handle) {
      return ZX_ERR_BAD_HANDLE;
    }
    JobHandle::AttachConfig cfg;
    cfg.exception_channel_type = JobExceptionChannelType::kException;
    if (debug::Status status = handle->Attach(this, cfg); status.has_error()) {
      ADD_FAILURE() << "Fallback Attach failed: " << status.message();
      return ZX_ERR_INTERNAL;
    }
    handle_ = std::move(handle);
    return ZX_OK;
  }

  void Reset() {
    if (handle_) {
      JobHandle::AttachConfig none_cfg;
      none_cfg.exception_channel_type = JobExceptionChannelType::kNone;
      handle_->Attach(nullptr, none_cfg);
      handle_.reset();
    }
  }

  size_t exception_count() const { return exception_count_; }

  void OnProcessStarting(std::unique_ptr<ProcessHandle> process,
                         std::unique_ptr<ExceptionHandle> exception) override {
    ADD_FAILURE() << "Unexpected OnProcessStarting on kException fallback";
  }
  void OnProcessNameChanged(std::unique_ptr<ProcessHandle> process,
                            std::unique_ptr<ExceptionHandle> exception) override {
    ADD_FAILURE() << "Unexpected OnProcessNameChanged on kException fallback";
  }
  void OnUnhandledException(std::unique_ptr<ExceptionHandle> exception) override {
    exception_count_++;
    if (cb_) {
      cb_(std::move(exception));
    }
  }

 private:
  Callback cb_;
  std::unique_ptr<ZirconJobHandle> handle_;
  size_t exception_count_ = 0;

  FXL_DISALLOW_COPY_AND_ASSIGN(ScopedJobExceptionFallback);
};

void InstallProcessNameFilter(DebugAgent* agent, const std::string& process_name, bool weak) {
  debug_ipc::UpdateFilterRequest request;
  auto& filter = request.filters.emplace_back();
  filter.type = debug_ipc::Filter::Type::kProcessName;
  filter.pattern = process_name;
  filter.id = debug_ipc::Filter::Identifier(1, debug_ipc::Filter::Originator::kUnknown);
  filter.config.weak = weak;

  debug_ipc::UpdateFilterReply reply;
  agent->OnUpdateFilter(request, &reply);
}

class JobDebuggerExceptionLiveTest : public debug::TestWithLoop {
 protected:
  void InitFailOnEscapeFallback(ScopedJobExceptionFallback* fallback, const zx::job& job,
                                const zx::process* child_proc, const char* failure_msg) {
    ASSERT_ZX_EQ(
        fallback->Init(job,
                       [this, child_proc, failure_msg](std::unique_ptr<ExceptionHandle> exception) {
                         ADD_FAILURE() << failure_msg;
                         if (child_proc && child_proc->is_valid()) {
                           child_proc->kill();
                         }
                         exception->SetResolution(ExceptionHandle::Resolution::kHandled);
                         loop().QuitNow();
                       }),
        ZX_OK);
  }

  void InitKillOnFallback(ScopedJobExceptionFallback* fallback, const zx::job& job,
                          const zx::process* child_proc, const zx_koid_t* child_koid,
                          bool quit_loop = false) {
    ASSERT_ZX_EQ(
        fallback->Init(
            job,
            [this, child_proc, child_koid, quit_loop](std::unique_ptr<ExceptionHandle> exception) {
              EXPECT_EQ(exception->GetPid(), *child_koid);
              std::unique_ptr<ThreadHandle> thread = exception->GetThreadHandle();
              ASSERT_NE(thread, nullptr);
              EXPECT_EQ(exception->GetType(*thread), debug_ipc::ExceptionType::kPageFault);
              EXPECT_ZX_EQ(child_proc->kill(), ZX_OK);
              EXPECT_TRUE(exception->SetResolution(ExceptionHandle::Resolution::kHandled).ok());
              if (quit_loop) {
                loop().QuitNow();
              }
            }),
        ZX_OK);
  }

  static void SpawnFaultingChild(const zx::job& job, const char* process_name,
                                 zx::process* out_proc, zx_koid_t* out_koid) {
    ASSERT_EQ(SpawnChildHelper(job, process_name,
                               "--gtest_filter=JobDebuggerExceptionChildHelper.DISABLED_PageFault",
                               out_proc, out_koid),
              ZX_OK);
  }

  void WaitForNextException(RecordingNotificationObserver& observer) {
    const size_t prev_count = observer.exceptions().size();
    bool got_exception = false;
    observer.set_on_exception([this, &got_exception](const debug_ipc::NotifyException&) {
      got_exception = true;
      loop().QuitNow();
    });
    auto clear_cb = fit::defer([&observer] { observer.set_on_exception({}); });

    ASSERT_TRUE(RunLoopWithTimeout(loop()));
    ASSERT_TRUE(got_exception);
    ASSERT_EQ(observer.exceptions().size(), prev_count + 1);
  }

  void SpawnFaultingChildAndWaitForException(const zx::job& job, const char* process_name,
                                             RecordingNotificationObserver& observer,
                                             zx::process* out_proc, zx_koid_t* out_koid) {
    ASSERT_NO_FATAL_FAILURE(SpawnFaultingChild(job, process_name, out_proc, out_koid));
    ASSERT_NO_FATAL_FAILURE(WaitForNextException(observer));
  }
};

// Child helper tests invoked via fdio_spawn_etc with --gtest_also_run_disabled_tests.

TEST(JobDebuggerExceptionChildHelper, DISABLED_PageFault) {
  zx::vmar unmapped_vmar;
  zx_vaddr_t fault_addr = 0;
  // Reserve an unmapped page in a child VMAR so writing to it raises ZX_EXCP_FATAL_PAGE_FAULT.
  ASSERT_ZX_EQ(
      zx::vmar::root_self()->allocate(0, 0, zx_system_get_page_size(), &unmapped_vmar, &fault_addr),
      ZX_OK);
  *VaddrToPtr<uint8_t>(fault_addr) = 1;
  ADD_FAILURE() << "Faulting write unexpectedly succeeded";
}

TEST(JobDebuggerExceptionChildHelper, DISABLED_InProcessPageFaultHandler) {
  const uint32_t page_size = zx_system_get_page_size();
  constexpr zx_vm_option_t kAllocOpts =
      ZX_VM_CAN_MAP_SPECIFIC | ZX_VM_CAN_MAP_READ | ZX_VM_CAN_MAP_WRITE;
  constexpr zx_vm_option_t kMapOpts = ZX_VM_PERM_READ | ZX_VM_PERM_WRITE | ZX_VM_SPECIFIC;

  zx::vmar fault_vmar;
  zx_vaddr_t fault_addr = 0;
  ASSERT_ZX_EQ(zx::vmar::root_self()->allocate(kAllocOpts, 0, page_size, &fault_vmar, &fault_addr),
               ZX_OK);

  zx::channel proc_exc_channel;
  ASSERT_ZX_EQ(zx::process::self()->create_exception_channel(0, &proc_exc_channel), ZX_OK);

  std::thread worker([fault_addr] { *VaddrToPtr<uint32_t>(fault_addr) = 0x12345678; });
  auto detach_worker = fit::defer([&worker] {
    if (worker.joinable()) {
      worker.detach();
    }
  });

  constexpr zx_signals_t kChannelReadable = ZX_CHANNEL_READABLE;
  zx_signals_t observed = 0;
  ASSERT_ZX_EQ(
      proc_exc_channel.wait_one(kChannelReadable, zx::deadline_after(zx::sec(10)), &observed),
      ZX_OK);

  zx_exception_info_t info = {};
  zx::exception exception;
  ASSERT_ZX_EQ(proc_exc_channel.read(0, &info, exception.reset_and_get_address(), sizeof(info), 1,
                                     nullptr, nullptr),
               ZX_OK);
  ASSERT_EQ(info.type, static_cast<uint32_t>(ZX_EXCP_FATAL_PAGE_FAULT));

  // Map backing memory at the faulting address and resolve the exception so the write succeeds.
  zx::vmo backing_vmo;
  ASSERT_ZX_EQ(zx::vmo::create(page_size, 0, &backing_vmo), ZX_OK);
  zx_vaddr_t mapped_addr = 0;
  ASSERT_ZX_EQ(fault_vmar.map(kMapOpts, 0, backing_vmo, 0, page_size, &mapped_addr), ZX_OK);
  ASSERT_EQ(mapped_addr, fault_addr);

  uint32_t state = ZX_EXCEPTION_STATE_HANDLED;
  ASSERT_ZX_EQ(exception.set_property(ZX_PROP_EXCEPTION_STATE, &state, sizeof(state)), ZX_OK);
  exception.reset();

  worker.join();
  EXPECT_EQ(*VaddrToPtr<uint32_t>(fault_addr), 0x12345678u);
}

TEST(JobDebuggerExceptionChildHelper, DISABLED_BacktraceRequest) {
  backtrace_request_current_thread();
}

TEST(JobDebuggerExceptionChildHelper, DISABLED_SoftwareBreakpoint) { __builtin_debugtrap(); }

TEST_F(JobDebuggerExceptionLiveTest, LiveDirectChildFaultInteractive) {
  LiveTestHarness harness;
  bool got_process_exit = false;
  RecordingNotificationObserver observer(harness.debug_agent());

  zx::process child_proc;
  zx_koid_t child_koid = ZX_KOID_INVALID;
  ScopedJobExceptionFallback fallback;
  ScopedZxJob child_job;
  ASSERT_ZX_EQ(harness.CreateAndAttachJob(&child_job), ZX_OK);
  ASSERT_NO_FATAL_FAILURE(InitFailOnEscapeFallback(
      &fallback, child_job.get(), &child_proc, "Unexpected fault escaped DebuggedJob to fallback"));

  observer.set_on_process_exiting([&](const debug_ipc::NotifyProcessExiting& notify) {
    got_process_exit = true;
    loop().QuitNow();
  });

  ASSERT_NO_FATAL_FAILURE(SpawnFaultingChildAndWaitForException(
      child_job.get(), "live-direct-fault", observer, &child_proc, &child_koid));
  EXPECT_THAT(observer.events(), ElementsAre("process_starting", "thread_starting", "exception"));

  ASSERT_EQ(harness.stream_backend()->exceptions().size(), 1u);
  const auto& exc_notify = harness.stream_backend()->exceptions()[0];
  EXPECT_FALSE(exc_notify.job_only);
  EXPECT_EQ(exc_notify.type, debug_ipc::ExceptionType::kPageFault);
  EXPECT_EQ(exc_notify.thread.id.process, child_koid);

  DebuggedProcess* proc = harness.debug_agent()->GetDebuggedProcess(child_koid);
  ASSERT_NE(proc, nullptr);
  EXPECT_FALSE(proc->IsAttached());

  DebuggedThread* thread = proc->GetThread(exc_notify.thread.id.thread);
  ASSERT_NE(thread, nullptr);
  EXPECT_TRUE(thread->in_exception());
  ASSERT_NE(thread->exception_handle(), nullptr);
  EXPECT_NE(thread->exception_handle()->GetKoid(), ZX_KOID_INVALID);

  zx_info_thread_t thread_info = {};
  ASSERT_ZX_EQ(thread->thread_handle().GetNativeHandle().get_info(
                   ZX_INFO_THREAD, &thread_info, sizeof(thread_info), nullptr, nullptr),
               ZX_OK);
  EXPECT_EQ(thread_info.state, ZX_THREAD_STATE_BLOCKED_EXCEPTION);

  // Killing the faulting process releases the live exception and triggers OnProcessTerminated.
  ASSERT_ZX_EQ(child_proc.kill(), ZX_OK);
  ASSERT_TRUE(RunLoopWithTimeout(loop()));
  EXPECT_TRUE(got_process_exit);
  EXPECT_EQ(fallback.exception_count(), 0u);
  EXPECT_EQ(harness.debug_agent()->GetDebuggedProcess(child_koid), nullptr);
}

TEST_F(JobDebuggerExceptionLiveTest, LiveAncestorJobFaultUnderGlobalSecondChance) {
  LiveTestHarness harness;

  const debug_ipc::UpdateGlobalSettingsRequest settings_req = {
      .exception_strategies = {
          {
              .type = debug_ipc::ExceptionType::kPageFault,
              .value = debug_ipc::ExceptionStrategy::kSecondChance,
          },
      },
  };
  debug_ipc::UpdateGlobalSettingsReply settings_reply;
  harness.debug_agent()->OnUpdateGlobalSettings(settings_req, &settings_reply);
  ASSERT_TRUE(settings_reply.status.ok());

  zx::process child_proc;
  zx_koid_t child_koid = ZX_KOID_INVALID;
  ScopedJobExceptionFallback fallback;
  ScopedZxJob grandparent_job;
  ASSERT_ZX_EQ(harness.CreateAndAttachJob(&grandparent_job), ZX_OK);
  ASSERT_NO_FATAL_FAILURE(
      InitFailOnEscapeFallback(&fallback, grandparent_job.get(), &child_proc,
                               "Unexpected fault escaped grandparent DebuggedJob to fallback"));

  ScopedZxJob parent_job;
  ASSERT_ZX_EQ(parent_job.Init(grandparent_job.get()), ZX_OK);

  RecordingNotificationObserver observer(harness.debug_agent());
  ASSERT_NO_FATAL_FAILURE(SpawnFaultingChildAndWaitForException(
      parent_job.get(), "live-ancestor-fault", observer, &child_proc, &child_koid));
  ASSERT_EQ(harness.stream_backend()->exceptions().size(), 1u);
  const auto& exc = harness.stream_backend()->exceptions()[0];
  EXPECT_EQ(exc.type, debug_ipc::ExceptionType::kPageFault);
  EXPECT_FALSE(exc.job_only);
  EXPECT_EQ(exc.exception.strategy, debug_ipc::ExceptionStrategy::kFirstChance);
  EXPECT_EQ(exc.thread.id.process, child_koid);

  ASSERT_ZX_EQ(child_proc.kill(), ZX_OK);
  int64_t return_code = 0;
  ASSERT_NO_FATAL_FAILURE(WaitForProcessExit(loop(), child_proc, &return_code));
  EXPECT_EQ(fallback.exception_count(), 0u);
}

TEST_F(JobDebuggerExceptionLiveTest, LiveHeadlessDirectChildInProcessHandlerExitsCleanly) {
  LiveTestHarness harness(/*connected=*/false);
  ASSERT_FALSE(harness.debug_agent()->is_connected());

  RecordingNotificationObserver observer(harness.debug_agent());

  ScopedZxJob child_job;
  ASSERT_ZX_EQ(harness.CreateAndAttachJob(&child_job), ZX_OK);

  zx::process child_proc;
  zx_koid_t child_koid = ZX_KOID_INVALID;
  ASSERT_EQ(SpawnChildHelper(
                child_job.get(), "live-inproc-handler",
                "--gtest_filter=JobDebuggerExceptionChildHelper.DISABLED_InProcessPageFaultHandler",
                &child_proc, &child_koid),
            ZX_OK);

  int64_t return_code = -1;
  ASSERT_NO_FATAL_FAILURE(WaitForProcessExit(loop(), child_proc, &return_code));

  EXPECT_EQ(return_code, 0);
  EXPECT_TRUE(observer.process_starts().empty());
  EXPECT_TRUE(observer.exceptions().empty());
  EXPECT_EQ(harness.debug_agent()->GetDebuggedProcess(child_koid), nullptr);
}

TEST_F(JobDebuggerExceptionLiveTest, LiveHeadlessUnhandledFaultTeardownKillsProcessCleanly) {
  LiveTestHarness harness(/*connected=*/false);
  ASSERT_FALSE(harness.debug_agent()->is_connected());

  bool got_fatal_event = false;
  bool process_terminated = false;
  ScopedFidlFatalClient fidl_client(harness.debug_agent(), &loop(), [&] {
    got_fatal_event = true;
    if (process_terminated) {
      loop().QuitNow();
    }
  });

  zx::process child_proc;
  zx_koid_t child_koid = ZX_KOID_INVALID;
  ScopedJobExceptionFallback fallback;
  ScopedZxJob child_job;
  ASSERT_ZX_EQ(harness.CreateAndAttachJob(&child_job), ZX_OK);
  ASSERT_NO_FATAL_FAILURE(InitKillOnFallback(&fallback, child_job.get(), &child_proc, &child_koid));

  ASSERT_NO_FATAL_FAILURE(
      SpawnFaultingChild(child_job.get(), "live-headless-crash", &child_proc, &child_koid));

  async::Wait term_wait(child_proc.get(), kProcessTerminated);
  term_wait.set_handler([&](async_dispatcher_t* dispatcher, async::Wait* w, zx_status_t wait_status,
                            const zx_packet_signal_t* signal) {
    if (wait_status == ZX_ERR_CANCELED) {
      return;
    }
    EXPECT_ZX_EQ(wait_status, ZX_OK);
    process_terminated = true;
    if (got_fatal_event) {
      loop().QuitNow();
    }
  });
  auto cancel_wait = fit::defer([&term_wait] { term_wait.Cancel(); });
  ASSERT_ZX_EQ(term_wait.Begin(debug::MessageLoopFuchsia::Current()->dispatcher()), ZX_OK);

  ASSERT_TRUE(RunLoopWithTimeout(loop()));
  loop().RunUntilNoTasks();

  EXPECT_TRUE(got_fatal_event);
  EXPECT_TRUE(process_terminated);
  EXPECT_EQ(fallback.exception_count(), 1u);
  ASSERT_EQ(fidl_client.exceptions().size(), 1u);
  ASSERT_TRUE(fidl_client.exceptions()[0].thread().has_value());
  EXPECT_NE(fidl_client.exceptions()[0].thread().value_or(ZX_KOID_INVALID), ZX_KOID_INVALID);

  zx_info_process_t info = {};
  ASSERT_ZX_EQ(child_proc.get_info(kInfoProcess, &info, sizeof(info), nullptr, nullptr), ZX_OK);
  EXPECT_EQ(info.return_code, ZX_TASK_RETCODE_SYSCALL_KILL);
  EXPECT_EQ(harness.debug_agent()->GetDebuggedProcess(child_koid), nullptr);
}

TEST_F(JobDebuggerExceptionLiveTest, LiveAlreadyAttachedProcessDoesNotDuplicateWithParentJob) {
  constexpr char kProcName[] = "live_attached_fault";

  LiveTestHarness harness;
  RecordingNotificationObserver observer(harness.debug_agent());

  zx::process child_proc;
  zx_koid_t child_koid = ZX_KOID_INVALID;
  ScopedJobExceptionFallback fallback;
  ScopedZxJob child_job;
  ASSERT_ZX_EQ(harness.CreateAndAttachJob(&child_job), ZX_OK);
  ASSERT_NO_FATAL_FAILURE(InitKillOnFallback(&fallback, child_job.get(), &child_proc, &child_koid));

  // Match the child process weakly on startup so DebuggedProcess claims its exception channel.
  InstallProcessNameFilter(harness.debug_agent(), kProcName, /*weak=*/true);

  ASSERT_NO_FATAL_FAILURE(SpawnFaultingChildAndWaitForException(
      child_job.get(), kProcName, observer, &child_proc, &child_koid));
  ASSERT_EQ(harness.stream_backend()->exceptions().size(), 1u);
  EXPECT_EQ(harness.stream_backend()->exceptions()[0].type, debug_ipc::ExceptionType::kPageFault);
  EXPECT_EQ(harness.stream_backend()->exceptions()[0].exception.strategy,
            debug_ipc::ExceptionStrategy::kFirstChance);
  EXPECT_FALSE(harness.stream_backend()->exceptions()[0].job_only);

  DebuggedProcess* proc = harness.debug_agent()->GetDebuggedProcess(child_koid);
  ASSERT_NE(proc, nullptr);
  ASSERT_TRUE(proc->IsAttached());
  const zx_koid_t thread_koid = harness.stream_backend()->exceptions()[0].thread.id.thread;

  // Forward first-chance to get second-chance from DebuggedProcess.
  harness.Resume(debug_ipc::ResumeRequest::How::kForwardAndContinue, child_koid, thread_koid);
  ASSERT_NO_FATAL_FAILURE(WaitForNextException(observer));
  ASSERT_EQ(harness.stream_backend()->exceptions().size(), 2u);
  EXPECT_EQ(harness.stream_backend()->exceptions()[1].exception.strategy,
            debug_ipc::ExceptionStrategy::kSecondChance);

  // Forward second-chance; parent DebuggedJob sees IsAttached() == true and drops it untouched.
  harness.Resume(debug_ipc::ResumeRequest::How::kForwardAndContinue, child_koid, thread_koid);

  int64_t return_code = 0;
  ASSERT_NO_FATAL_FAILURE(WaitForProcessExit(loop(), child_proc, &return_code));
  loop().RunUntilNoTasks();

  EXPECT_EQ(fallback.exception_count(), 1u);
  EXPECT_EQ(return_code, ZX_TASK_RETCODE_SYSCALL_KILL);
  EXPECT_EQ(harness.stream_backend()->exceptions().size(), 2u);
}

TEST_F(JobDebuggerExceptionLiveTest, LiveDetachFromProcessDoesNotRecatchOnParentJob) {
  constexpr char kProcName[] = "live_detach_fault";

  LiveTestHarness harness;
  RecordingNotificationObserver observer(harness.debug_agent());

  zx::process child_proc;
  zx_koid_t child_koid = ZX_KOID_INVALID;
  ScopedJobExceptionFallback fallback;
  ScopedZxJob child_job;
  ASSERT_ZX_EQ(harness.CreateAndAttachJob(&child_job), ZX_OK);
  ASSERT_NO_FATAL_FAILURE(InitKillOnFallback(&fallback, child_job.get(), &child_proc, &child_koid,
                                             /*quit_loop=*/true));

  InstallProcessNameFilter(harness.debug_agent(), kProcName, /*weak=*/true);

  ASSERT_NO_FATAL_FAILURE(SpawnFaultingChildAndWaitForException(
      child_job.get(), kProcName, observer, &child_proc, &child_koid));
  ASSERT_EQ(observer.process_starts().size(), 1u);
  ASSERT_EQ(observer.exceptions().size(), 1u);

  DebuggedProcess* proc = harness.debug_agent()->GetDebuggedProcess(child_koid);
  ASSERT_NE(proc, nullptr);
  ASSERT_TRUE(proc->IsAttached());

  DetachTask(harness.debug_agent(), child_koid);
  ASSERT_EQ(harness.debug_agent()->GetDebuggedProcess(child_koid), nullptr);

  // Released TRY_NEXT exception must bypass child_job's JOB_DEBUGGER and reach fallback directly.
  ASSERT_TRUE(RunLoopWithTimeout(loop()));
  EXPECT_EQ(fallback.exception_count(), 1u);

  int64_t return_code = 0;
  ASSERT_NO_FATAL_FAILURE(WaitForProcessExit(loop(), child_proc, &return_code));
  loop().RunUntilNoTasks();

  EXPECT_EQ(return_code, ZX_TASK_RETCODE_SYSCALL_KILL);
  EXPECT_EQ(observer.process_starts().size(), 1u);
  EXPECT_EQ(observer.exceptions().size(), 1u);
  EXPECT_EQ(harness.debug_agent()->GetDebuggedProcess(child_koid), nullptr);
}

TEST_F(JobDebuggerExceptionLiveTest,
       LiveUpgradeMinimallyTrackedProcessStoppedOnJobExceptionPreservesStop) {
  LiveTestHarness harness;
  RecordingNotificationObserver observer(harness.debug_agent());

  zx::process child_proc;
  zx_koid_t child_koid = ZX_KOID_INVALID;
  ScopedJobExceptionFallback fallback;
  ScopedZxJob grandparent_job;
  ASSERT_ZX_EQ(harness.CreateAndAttachJob(&grandparent_job), ZX_OK);
  ASSERT_NO_FATAL_FAILURE(
      InitFailOnEscapeFallback(&fallback, grandparent_job.get(), &child_proc,
                               "Unexpected fault escaped grandparent DebuggedJob to fallback"));

  ScopedZxJob parent_job;
  ASSERT_ZX_EQ(parent_job.Init(grandparent_job.get()), ZX_OK);

  ASSERT_NO_FATAL_FAILURE(SpawnFaultingChildAndWaitForException(
      parent_job.get(), "live-upgrade-stop", observer, &child_proc, &child_koid));
  ASSERT_EQ(harness.stream_backend()->exceptions().size(), 1u);
  const zx_koid_t thread_koid = harness.stream_backend()->exceptions()[0].thread.id.thread;

  DebuggedProcess* proc = harness.debug_agent()->GetDebuggedProcess(child_koid);
  ASSERT_NE(proc, nullptr);
  EXPECT_FALSE(proc->IsAttached());
  DebuggedThread* thread = proc->GetThread(thread_koid);
  ASSERT_NE(thread, nullptr);
  ASSERT_TRUE(thread->in_exception());

  debug_ipc::AttachRequest attach_request;
  attach_request.koid = child_koid;
  attach_request.config.target = debug_ipc::TaskType::kProcess;
  attach_request.config.priority = debug_ipc::AttachConfig::Priority::kStrong;
  debug_ipc::AttachReply attach_reply;
  harness.debug_agent()->OnAttach(attach_request, &attach_reply);
  ASSERT_TRUE(attach_reply.status.ok()) << attach_reply.status.message();

  loop().RunUntilNoTasks();

  EXPECT_TRUE(proc->IsAttached());
  EXPECT_TRUE(thread->in_exception());
  EXPECT_FALSE(thread->is_client_suspended());
  ASSERT_EQ(harness.stream_backend()->modules().size(), 1u);
  EXPECT_FALSE(harness.stream_backend()->modules()[0].should_resume);

  zx_info_thread_t thread_info = {};
  ASSERT_ZX_EQ(thread->thread_handle().GetNativeHandle().get_info(
                   ZX_INFO_THREAD, &thread_info, sizeof(thread_info), nullptr, nullptr),
               ZX_OK);
  EXPECT_EQ(thread_info.state, ZX_THREAD_STATE_BLOCKED_EXCEPTION);

  ASSERT_ZX_EQ(child_proc.kill(), ZX_OK);
  int64_t return_code = 0;
  ASSERT_NO_FATAL_FAILURE(WaitForProcessExit(loop(), child_proc, &return_code));
  EXPECT_EQ(fallback.exception_count(), 0u);
}

TEST_F(JobDebuggerExceptionLiveTest,
       LiveKillAttachedProcessStoppedOnExceptionDoesNotRecatchOnParentJob) {
  constexpr char kProcName[] = "live_kill_fault";

  LiveTestHarness harness;
  RecordingNotificationObserver observer(harness.debug_agent());

  zx::process child_proc;
  zx_koid_t child_koid = ZX_KOID_INVALID;
  ScopedJobExceptionFallback fallback;
  ScopedZxJob child_job;
  ASSERT_ZX_EQ(harness.CreateAndAttachJob(&child_job), ZX_OK);
  ASSERT_NO_FATAL_FAILURE(
      InitFailOnEscapeFallback(&fallback, child_job.get(), &child_proc,
                               "Unexpected exception reached fallback after OnKill"));

  InstallProcessNameFilter(harness.debug_agent(), kProcName, /*weak=*/true);

  ASSERT_NO_FATAL_FAILURE(SpawnFaultingChildAndWaitForException(
      child_job.get(), kProcName, observer, &child_proc, &child_koid));
  ASSERT_EQ(observer.exceptions().size(), 1u);

  DebuggedProcess* proc = harness.debug_agent()->GetDebuggedProcess(child_koid);
  ASSERT_NE(proc, nullptr);
  ASSERT_TRUE(proc->IsAttached());

  debug_ipc::KillRequest kill_request;
  kill_request.process_koid = child_koid;
  debug_ipc::KillReply kill_reply;
  harness.debug_agent()->OnKill(kill_request, &kill_reply);
  EXPECT_TRUE(kill_reply.status.ok()) << kill_reply.status.message();
  EXPECT_EQ(harness.debug_agent()->GetDebuggedProcess(child_koid), nullptr);

  int64_t return_code = 0;
  ASSERT_NO_FATAL_FAILURE(WaitForProcessExit(loop(), child_proc, &return_code));
  loop().RunUntilNoTasks();

  EXPECT_EQ(return_code, ZX_TASK_RETCODE_SYSCALL_KILL);
  EXPECT_EQ(fallback.exception_count(), 0u);
  EXPECT_EQ(observer.exceptions().size(), 1u);
}

TEST_F(JobDebuggerExceptionLiveTest, LiveZirconExceptionHandleBacktraceRequest) {
  constexpr zx_signals_t kChannelReadySignal = ZX_USER_SIGNAL_0;
  constexpr zx_signals_t kReturnedSignal = ZX_USER_SIGNAL_1;
  constexpr zx_signals_t kChannelReadable = ZX_CHANNEL_READABLE;

  zx::event event;
  ASSERT_ZX_EQ(zx::event::create(0, &event), ZX_OK);

  zx::channel exc_channel;
  std::thread worker([&] {
    ASSERT_ZX_EQ(zx::thread::self()->create_exception_channel(0, &exc_channel), ZX_OK);
    ASSERT_ZX_EQ(event.signal(0, kChannelReadySignal), ZX_OK);
    backtrace_request_current_thread();
    ASSERT_ZX_EQ(event.signal(0, kReturnedSignal), ZX_OK);
  });
  auto join_worker = fit::defer([&worker] {
    if (worker.joinable()) {
      worker.join();
    }
  });

  ASSERT_ZX_EQ(event.wait_one(kChannelReadySignal, zx::deadline_after(zx::sec(10)), nullptr),
               ZX_OK);
  // Close the exception channel before joining worker so any early assertion failure cannot leave
  // worker blocked on an unread exception.
  auto close_channel = fit::defer([&exc_channel] { exc_channel.reset(); });
  ASSERT_ZX_EQ(exc_channel.wait_one(kChannelReadable, zx::deadline_after(zx::sec(10)), nullptr),
               ZX_OK);

  zx_exception_info_t info = {};
  zx::exception exception;
  ASSERT_ZX_EQ(exc_channel.read(0, &info, exception.reset_and_get_address(), sizeof(info), 1,
                                nullptr, nullptr),
               ZX_OK);

  {
    ZirconExceptionHandle handle(std::move(exception), info, std::nullopt);
    auto backtrace_result = handle.HandleBacktraceRequest(/*consume=*/true);
    EXPECT_TRUE(backtrace_result.is_ok() && backtrace_result.value());
    auto resolution = handle.GetResolution();
    EXPECT_TRUE(resolution.is_ok());
    if (resolution.is_ok()) {
      EXPECT_EQ(resolution.value(), ExceptionHandle::Resolution::kHandled);
    }
  }

  EXPECT_ZX_EQ(event.wait_one(kReturnedSignal, zx::deadline_after(zx::sec(10)), nullptr), ZX_OK);
}

TEST_F(JobDebuggerExceptionLiveTest,
       LiveZirconExceptionHandleSoftwareBreakpointIsNotBacktraceRequest) {
  constexpr zx_signals_t kChannelReadable = ZX_CHANNEL_READABLE;

  zx::job child_job;
  ASSERT_ZX_EQ(zx::job::create(*zx::job::default_job(), 0, &child_job), ZX_OK);
  zx::channel exc_channel;
  ASSERT_ZX_EQ(child_job.create_exception_channel(0, &exc_channel), ZX_OK);
  auto kill_job = fit::defer([&child_job] {
    if (child_job.is_valid()) {
      child_job.kill();
    }
  });

  zx::process child_proc;
  zx_koid_t child_koid = ZX_KOID_INVALID;
  ASSERT_EQ(
      SpawnChildHelper(child_job, "live-sw-bp",
                       "--gtest_filter=JobDebuggerExceptionChildHelper.DISABLED_SoftwareBreakpoint",
                       &child_proc, &child_koid),
      ZX_OK);

  ASSERT_ZX_EQ(exc_channel.wait_one(kChannelReadable, zx::deadline_after(zx::sec(10)), nullptr),
               ZX_OK);

  zx_exception_info_t info = {};
  zx::exception exception;
  ASSERT_ZX_EQ(exc_channel.read(0, &info, exception.reset_and_get_address(), sizeof(info), 1,
                                nullptr, nullptr),
               ZX_OK);
  ASSERT_EQ(info.pid, child_koid);
  ASSERT_EQ(info.type, static_cast<uint32_t>(ZX_EXCP_SW_BREAKPOINT));

  {
    ZirconExceptionHandle handle(std::move(exception), info, std::nullopt);
    auto backtrace_result = handle.HandleBacktraceRequest(/*consume=*/true);
    EXPECT_TRUE(backtrace_result.is_ok() && !backtrace_result.value());
    auto resolution = handle.GetResolution();
    EXPECT_TRUE(resolution.is_ok());
    if (resolution.is_ok()) {
      EXPECT_EQ(resolution.value(), ExceptionHandle::Resolution::kTryNext);
    }
    EXPECT_ZX_EQ(child_proc.kill(), ZX_OK);
    EXPECT_TRUE(handle.SetResolution(ExceptionHandle::Resolution::kHandled).ok());
  }

  int64_t return_code = 0;
  ASSERT_NO_FATAL_FAILURE(WaitForProcessExit(loop(), child_proc, &return_code));
  EXPECT_EQ(return_code, ZX_TASK_RETCODE_SYSCALL_KILL);
}

TEST_F(JobDebuggerExceptionLiveTest,
       LiveZirconExceptionHandleBacktraceRequestRollsBackOnSetResolutionFailure) {
  constexpr zx_signals_t kChannelReadable = ZX_CHANNEL_READABLE;

  ScopedZxJob child_job;
  ASSERT_ZX_EQ(child_job.Init(*zx::job::default_job()), ZX_OK);

  zx::channel debugger_channel;
  ASSERT_ZX_EQ(
      child_job.get().create_exception_channel(ZX_EXCEPTION_CHANNEL_DEBUGGER, &debugger_channel),
      ZX_OK);
  zx::channel fallback_channel;
  ASSERT_ZX_EQ(child_job.get().create_exception_channel(0, &fallback_channel), ZX_OK);

  zx::process child_proc;
  zx_koid_t child_koid = ZX_KOID_INVALID;
  ASSERT_EQ(
      SpawnChildHelper(child_job.get(), "live-backtrace-rollback",
                       "--gtest_filter=JobDebuggerExceptionChildHelper.DISABLED_BacktraceRequest",
                       &child_proc, &child_koid),
      ZX_OK);

  // Release ZX_EXCP_PROCESS_STARTING so the child executes its backtrace request.
  ASSERT_ZX_EQ(
      debugger_channel.wait_one(kChannelReadable, zx::deadline_after(zx::sec(10)), nullptr), ZX_OK);
  zx_exception_info_t start_info = {};
  zx::exception start_exception;
  ASSERT_ZX_EQ(debugger_channel.read(0, &start_info, start_exception.reset_and_get_address(),
                                     sizeof(start_info), 1, nullptr, nullptr),
               ZX_OK);
  ASSERT_EQ(start_info.pid, child_koid);
  ASSERT_EQ(start_info.type, static_cast<uint32_t>(ZX_EXCP_PROCESS_STARTING));
  start_exception.reset();

  ASSERT_ZX_EQ(
      debugger_channel.wait_one(kChannelReadable, zx::deadline_after(zx::sec(10)), nullptr), ZX_OK);
  zx_exception_info_t info = {};
  zx::exception exception;
  ASSERT_ZX_EQ(debugger_channel.read(0, &info, exception.reset_and_get_address(), sizeof(info), 1,
                                     nullptr, nullptr),
               ZX_OK);
  ASSERT_EQ(info.pid, child_koid);
  ASSERT_EQ(info.type, static_cast<uint32_t>(ZX_EXCP_SW_BREAKPOINT));

  zx::thread thread;
  ASSERT_ZX_EQ(exception.get_thread(&thread), ZX_OK);
  zx_thread_state_general_regs_t expected_regs = {};
  ASSERT_ZX_EQ(
      thread.read_state(ZX_THREAD_STATE_GENERAL_REGS, &expected_regs, sizeof(expected_regs)),
      ZX_OK);

  zx::exception restricted_exception;
  ASSERT_ZX_EQ(exception.replace(ZX_DEFAULT_EXCEPTION_RIGHTS & ~ZX_RIGHT_SET_PROPERTY,
                                 &restricted_exception),
               ZX_OK);

  {
    ZirconExceptionHandle restricted_handle(std::move(restricted_exception), info, std::nullopt);
    auto backtrace_result = restricted_handle.HandleBacktraceRequest(/*consume=*/true);
    ASSERT_TRUE(backtrace_result.is_error());
    EXPECT_EQ(backtrace_result.error_value().type(), debug::Status::kPlatformError);
    EXPECT_EQ(backtrace_result.error_value().platform_error(), ZX_ERR_ACCESS_DENIED);

    auto resolution = restricted_handle.GetResolution();
    ASSERT_TRUE(resolution.is_ok());
    EXPECT_EQ(resolution.value(), ExceptionHandle::Resolution::kTryNext);

    zx_thread_state_general_regs_t actual_regs = {};
    ASSERT_ZX_EQ(thread.read_state(ZX_THREAD_STATE_GENERAL_REGS, &actual_regs, sizeof(actual_regs)),
                 ZX_OK);
    EXPECT_EQ(std::memcmp(&actual_regs, &expected_regs, sizeof(expected_regs)), 0);
  }

  ASSERT_ZX_EQ(
      fallback_channel.wait_one(kChannelReadable, zx::deadline_after(zx::sec(10)), nullptr), ZX_OK);
  zx_exception_info_t fallback_info = {};
  zx::exception fallback_exception;
  ASSERT_ZX_EQ(fallback_channel.read(0, &fallback_info, fallback_exception.reset_and_get_address(),
                                     sizeof(fallback_info), 1, nullptr, nullptr),
               ZX_OK);
  ASSERT_EQ(fallback_info.pid, child_koid);
  ASSERT_EQ(fallback_info.type, static_cast<uint32_t>(ZX_EXCP_SW_BREAKPOINT));

  {
    ZirconExceptionHandle fallback_handle(std::move(fallback_exception), fallback_info,
                                          std::nullopt);
    auto backtrace_result = fallback_handle.HandleBacktraceRequest(/*consume=*/true);
    ASSERT_TRUE(backtrace_result.is_ok());
    EXPECT_TRUE(backtrace_result.value());
    auto resolution = fallback_handle.GetResolution();
    ASSERT_TRUE(resolution.is_ok());
    EXPECT_EQ(resolution.value(), ExceptionHandle::Resolution::kHandled);
  }

  int64_t return_code = -1;
  ASSERT_NO_FATAL_FAILURE(WaitForProcessExit(loop(), child_proc, &return_code));
  EXPECT_EQ(return_code, 0);
}

TEST_F(JobDebuggerExceptionLiveTest, LiveBacktraceRequestForwardedFromClientJobToRootJob) {
  LiveTestHarness harness(/*connected=*/true, DebugAgentOptions{.monitor_root_job = false});
  RecordingNotificationObserver observer(harness.debug_agent());

  zx::process child_proc;
  zx_koid_t child_koid = ZX_KOID_INVALID;
  ScopedJobExceptionFallback root_sentinel;
  ScopedJobExceptionFallback child_sentinel;
  ScopedZxJob child_job;

  // Attach child_job first, then test_root_job_ (matching DebugAgent::IsRootJob) so child_job
  // stays active alongside the catching root job.
  ASSERT_ZX_EQ(harness.CreateAndAttachJob(&child_job), ZX_OK);
  ASSERT_NE(harness.AttachJob(zircon::KoidForObject(harness.root_zx_job())), nullptr);

  // Bind a kException sentinel on test_root_job_ to prove it consumes the backtrace request before
  // it can escape to crashsvc.
  ASSERT_NO_FATAL_FAILURE(InitFailOnEscapeFallback(
      &root_sentinel, harness.root_zx_job(), &child_proc, "Unexpected exception escaped root job"));

  // Bind a kException sentinel on child_job (leaving TRY_NEXT) to verify child_job forwarded the
  // backtrace request untouched without consuming or cleaning it up.
  ASSERT_ZX_EQ(child_sentinel.Init(
                   child_job.get(),
                   [&](std::unique_ptr<ExceptionHandle> exception) {
                     EXPECT_EQ(exception->GetPid(), child_koid);
                     auto backtrace_result = exception->HandleBacktraceRequest(/*consume=*/false);
                     EXPECT_TRUE(backtrace_result.is_ok() && backtrace_result.value());
                     // Leave at default TRY_NEXT so it propagates to root.
                   }),
               ZX_OK);

  ASSERT_EQ(
      SpawnChildHelper(child_job.get(), "live-backtrace-req",
                       "--gtest_filter=JobDebuggerExceptionChildHelper.DISABLED_BacktraceRequest",
                       &child_proc, &child_koid),
      ZX_OK);

  int64_t return_code = -1;
  ASSERT_NO_FATAL_FAILURE(WaitForProcessExit(loop(), child_proc, &return_code));
  loop().RunUntilNoTasks();

  EXPECT_EQ(return_code, 0);
  EXPECT_EQ(child_sentinel.exception_count(), 1u);
  EXPECT_EQ(root_sentinel.exception_count(), 0u);
  EXPECT_TRUE(observer.process_starts().empty());
  EXPECT_TRUE(observer.exceptions().empty());
  EXPECT_EQ(harness.debug_agent()->GetDebuggedProcess(child_koid), nullptr);
}

}  // namespace
}  // namespace debug_agent
