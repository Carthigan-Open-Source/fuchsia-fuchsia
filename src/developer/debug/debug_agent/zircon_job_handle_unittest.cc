// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/zircon_job_handle.h"

#include <lib/async/cpp/wait.h>
#include <lib/fdio/spawn.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/channel.h>
#include <lib/zx/event.h>
#include <lib/zx/exception.h>
#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <lib/zx/suspend_token.h>
#include <lib/zx/thread.h>
#include <lib/zx/vmar.h>
#include <lib/zx/vmo.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/debug.h>
#include <zircon/syscalls/exception.h>

#include <atomic>
#include <cstdint>
#include <iterator>
#include <memory>
#include <mutex>
#include <thread>
#include <vector>

#include <gtest/gtest.h>

#include "src/developer/debug/debug_agent/exception_handle.h"
#include "src/developer/debug/debug_agent/job_exception_observer.h"
#include "src/developer/debug/debug_agent/process_handle.h"
#include "src/developer/debug/debug_agent/test_utils.h"
#include "src/developer/debug/debug_agent/thread_handle.h"
#include "src/developer/debug/debug_agent/zircon_utils.h"
#include "src/developer/debug/shared/message_loop_fuchsia.h"
#include "src/developer/debug/shared/test_with_loop.h"

namespace debug_agent {

namespace {

constexpr zx_signals_t kChannelReadySignal = ZX_USER_SIGNAL_0;

template <typename T>
volatile T* VaddrToPtr(zx_vaddr_t addr) {
  return reinterpret_cast<volatile T*>(addr);  // NOLINT(performance-no-int-to-ptr)
}

zx_status_t WaitAndReadException(const zx::channel& channel, zx::time deadline,
                                 zx_exception_info_t* out_info, zx::exception* out_exception) {
  zx_signals_t observed = 0;
  zx_status_t status = channel.wait_one(ZX_CHANNEL_READABLE, deadline, &observed);
  if (status != ZX_OK) {
    return status;
  }
  return channel.read(0, out_info, out_exception->reset_and_get_address(), sizeof(*out_info), 1,
                      nullptr, nullptr);
}

void ExpectAndDropProcessStarting(const zx::channel& channel, zx_koid_t expected_pid) {
  zx_exception_info_t info = {};
  zx::exception exception;
  ASSERT_ZX_EQ(WaitAndReadException(channel, zx::deadline_after(zx::sec(10)), &info, &exception),
               ZX_OK);
  EXPECT_EQ(info.pid, expected_pid);
  EXPECT_EQ(info.type, static_cast<uint32_t>(ZX_EXCP_PROCESS_STARTING));
  exception.reset();
}

void ExpectAndHandlePageFault(const zx::channel& channel, const zx::process& proc,
                              zx_koid_t expected_pid) {
  zx_exception_info_t info = {};
  zx::exception exception;
  ASSERT_ZX_EQ(WaitAndReadException(channel, zx::deadline_after(zx::sec(10)), &info, &exception),
               ZX_OK);
  EXPECT_EQ(info.pid, expected_pid);
  EXPECT_EQ(info.type, static_cast<uint32_t>(ZX_EXCP_FATAL_PAGE_FAULT));
  EXPECT_ZX_EQ(proc.kill(), ZX_OK);
  uint32_t state = ZX_EXCEPTION_STATE_HANDLED;
  EXPECT_ZX_EQ(exception.set_property(ZX_PROP_EXCEPTION_STATE, &state, sizeof(state)), ZX_OK);
  exception.reset();
}

enum class QueuedTaskDropMode : uint8_t {
  kDetachAndReattach,
  kDestroy,
};

class UnhandledExceptionObserver : public JobExceptionObserver {
 public:
  explicit UnhandledExceptionObserver(fit::function<void(std::unique_ptr<ExceptionHandle>)> cb)
      : cb_(std::move(cb)) {}

  void OnProcessStarting(std::unique_ptr<ProcessHandle> process,
                         std::unique_ptr<ExceptionHandle> exception) override {
    ADD_FAILURE() << "Unexpected OnProcessStarting on kException observer";
  }
  void OnProcessNameChanged(std::unique_ptr<ProcessHandle> process,
                            std::unique_ptr<ExceptionHandle> exception) override {
    ADD_FAILURE() << "Unexpected OnProcessNameChanged on kException observer";
  }
  void OnUnhandledException(std::unique_ptr<ExceptionHandle> exception) override {
    unhandled_exception_count_++;
    if (cb_) {
      cb_(std::move(exception));
    }
  }

  int unhandled_exception_count() const { return unhandled_exception_count_; }

 private:
  int unhandled_exception_count_ = 0;
  fit::function<void(std::unique_ptr<ExceptionHandle>)> cb_;
};

zx_status_t SpawnChildProcess(const zx::job& job, const char* name, zx::process* out_proc,
                              zx_koid_t* out_koid) {
  const char* argv[] = {"/pkg/test/debug_agent_unit_tests", "--gtest_filter=NonExistent", nullptr};
  const fdio_spawn_action_t actions[] = {
      {
          .action = FDIO_SPAWN_ACTION_SET_NAME,
          .name = {.data = name},
      },
  };
  char err_msg[FDIO_SPAWN_ERR_MSG_MAX_LENGTH] = {};
  zx_status_t status = fdio_spawn_etc(
      job.get(), FDIO_SPAWN_CLONE_ALL, "/pkg/test/debug_agent_unit_tests", argv, nullptr,
      std::size(actions), actions, out_proc->reset_and_get_address(), err_msg);
  if (status != ZX_OK) {
    ADD_FAILURE() << "fdio_spawn_etc(" << name << ") failed: " << zx_status_get_string(status)
                  << ": " << err_msg;
    return status;
  }
  *out_koid = zircon::KoidForObject(*out_proc);
  return ZX_OK;
}

void ZeroThreadInstructionPointer(ExceptionHandle* start_exception) {
  std::unique_ptr<ThreadHandle> thread = start_exception->GetThreadHandle();
  ASSERT_NE(thread, nullptr);
  zx_thread_state_general_regs_t regs = {};
  ASSERT_ZX_EQ(
      thread->GetNativeHandle().read_state(ZX_THREAD_STATE_GENERAL_REGS, &regs, sizeof(regs)),
      ZX_OK);
#ifdef __x86_64__
  regs.rip = 0;
#elif defined(__aarch64__) || defined(__riscv)
  regs.pc = 0;
#else
#error Unsupported architecture
#endif
  ASSERT_ZX_EQ(
      thread->GetNativeHandle().write_state(ZX_THREAD_STATE_GENERAL_REGS, &regs, sizeof(regs)),
      ZX_OK);
}

auto MakeDetachGuard(ZirconJobHandle& handle) {
  return fit::defer([&handle] {
    JobHandle::AttachConfig config_none;
    config_none.exception_channel_type = JobExceptionChannelType::kNone;
    handle.Attach(nullptr, config_none);
  });
}

// Owns a child zx::job and provides a LIFO kill guard so tests kill spawned processes before
// channels, watches, or suspend tokens tear down.
class ScopedChildJob {
 public:
  ScopedChildJob() = default;
  ScopedChildJob(const ScopedChildJob&) = delete;
  ScopedChildJob& operator=(const ScopedChildJob&) = delete;
  ~ScopedChildJob() { Kill(); }

  zx_status_t Init() { return zx::job::create(*zx::job::default_job(), 0, &job_); }

  void Kill() {
    if (job_.is_valid()) {
      job_.kill();
    }
  }

  auto MakeKillGuard() {
    return fit::defer([this] { Kill(); });
  }

  std::unique_ptr<ZirconJobHandle> CreateJobHandle() const {
    zx::job dup;
    zx_status_t dup_status = job_.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup);
    EXPECT_ZX_EQ(dup_status, ZX_OK);
    if (dup_status != ZX_OK) {
      return nullptr;
    }
    return std::make_unique<ZirconJobHandle>(std::move(dup));
  }

  zx_status_t CreateDebuggerChannel(zx::channel* out) const {
    return job_.create_exception_channel(ZX_EXCEPTION_CHANNEL_DEBUGGER, out);
  }

  zx_status_t CreateExceptionChannel(zx::channel* out) const {
    return job_.create_exception_channel(0, out);
  }

  const zx::job& get() const { return job_; }

 private:
  zx::job job_;
};

}  // namespace

class ZirconJobHandleTest : public debug::TestWithLoop, public JobExceptionObserver {
 public:
  // JobExceptionObserver implementation.
  void OnProcessStarting(std::unique_ptr<ProcessHandle> process,
                         std::unique_ptr<ExceptionHandle> exception) override {
    zx_koid_t koid = process->GetKoid();
    process_starting_koids_.push_back(koid);
    if (on_process_starting_) {
      on_process_starting_(koid, exception.get());
    }
  }
  void OnProcessNameChanged(std::unique_ptr<ProcessHandle> process,
                            std::unique_ptr<ExceptionHandle> exception) override {
    process_name_changed_count_++;
  }
  void OnUnhandledException(std::unique_ptr<ExceptionHandle> exception) override {
    unhandled_exception_count_++;
    if (on_unhandled_exception_) {
      on_unhandled_exception_(std::move(exception));
    }
  }

  const std::vector<zx_koid_t>& process_starting_koids() const { return process_starting_koids_; }
  int process_name_changed_count() const { return process_name_changed_count_; }
  int unhandled_exception_count() const { return unhandled_exception_count_; }
  void set_on_process_starting(fit::function<void(zx_koid_t, ExceptionHandle*)> cb) {
    on_process_starting_ = std::move(cb);
  }
  void set_on_unhandled_exception(fit::function<void(std::unique_ptr<ExceptionHandle>)> cb) {
    on_unhandled_exception_ = std::move(cb);
  }

 protected:
  static void DeliverJobException(ZirconJobHandle& handle, zx::exception exception_token,
                                  zx_exception_info_t exception_info) {
    handle.OnJobException(std::move(exception_token), exception_info);
  }

  void ArmZeroPcSuspendAndQuit(const zx::process& proc, const zx_koid_t& expected_pid,
                               zx::suspend_token* out_suspend);
  void RunQueuedTaskDropTest(QueuedTaskDropMode mode);

 private:
  std::vector<zx_koid_t> process_starting_koids_;
  int process_name_changed_count_ = 0;
  int unhandled_exception_count_ = 0;
  fit::function<void(zx_koid_t, ExceptionHandle*)> on_process_starting_;
  fit::function<void(std::unique_ptr<ExceptionHandle>)> on_unhandled_exception_;
};

void ZirconJobHandleTest::ArmZeroPcSuspendAndQuit(const zx::process& proc,
                                                  const zx_koid_t& expected_pid,
                                                  zx::suspend_token* out_suspend) {
  set_on_process_starting(
      [this, &proc, &expected_pid, out_suspend](zx_koid_t pid, ExceptionHandle* start_exception) {
        if (pid != expected_pid) {
          return;
        }
        auto fail_cleanup = fit::defer([this, &proc] {
          proc.kill();
          loop().QuitNow();
        });
        ASSERT_NO_FATAL_FAILURE(ZeroThreadInstructionPointer(start_exception));
        ASSERT_ZX_EQ(proc.suspend(out_suspend), ZX_OK);
        fail_cleanup.cancel();
        loop().QuitNow();
      });
}

void ZirconJobHandleTest::RunQueuedTaskDropTest(QueuedTaskDropMode mode) {
  ScopedChildJob child_job;
  ASSERT_ZX_EQ(child_job.Init(), ZX_OK);

  // Declare task_posted before job_handle so job_handle stops its watcher thread before
  // task_posted goes out of scope on any exit path, and declare kill_job last among resources so
  // child_job.kill() runs before channels or job_handle tear down.
  libsync::Completion task_posted;
  zx::channel first_dbg_channel;
  ASSERT_ZX_EQ(child_job.CreateDebuggerChannel(&first_dbg_channel), ZX_OK);

  zx::channel fallback_channel;
  ASSERT_ZX_EQ(child_job.CreateExceptionChannel(&fallback_channel), ZX_OK);

  std::unique_ptr<ZirconJobHandle> job_handle = child_job.CreateJobHandle();
  ASSERT_NE(job_handle, nullptr);
  JobHandle::AttachConfig config_dbg;
  config_dbg.exception_channel_type = JobExceptionChannelType::kDebugger;
  config_dbg.catch_exceptions = true;
  ASSERT_TRUE(job_handle->Attach(this, config_dbg).ok());
  auto kill_job = child_job.MakeKillGuard();

  zx::process faulting_proc;
  zx_koid_t faulting_proc_koid = ZX_KOID_INVALID;
  set_on_process_starting([&](zx_koid_t pid, ExceptionHandle* start_exception) {
    if (pid == faulting_proc_koid) {
      ASSERT_NO_FATAL_FAILURE(ZeroThreadInstructionPointer(start_exception));
      loop().QuitNow();
    }
  });
  auto clear_callback = fit::defer([this] { set_on_process_starting({}); });

  ASSERT_ZX_EQ(
      SpawnChildProcess(child_job.get(), "queued-drop-child", &faulting_proc, &faulting_proc_koid),
      ZX_OK);

  // Drain ZX_EXCP_PROCESS_STARTING from first_dbg_channel so job_handle receives it and zeros PC.
  ASSERT_NO_FATAL_FAILURE(ExpectAndDropProcessStarting(first_dbg_channel, faulting_proc_koid));
  ASSERT_TRUE(RunLoopWithTimeout(loop()));

  // Read the fault on first_dbg_channel, arm the deterministic PostTask completion, and close the
  // token to forward the fault to job_handle.
  zx_exception_info_t dbg_info = {};
  zx::exception dbg_exc;
  ASSERT_ZX_EQ(
      WaitAndReadException(first_dbg_channel, zx::deadline_after(zx::sec(10)), &dbg_info, &dbg_exc),
      ZX_OK);
  EXPECT_EQ(dbg_info.pid, faulting_proc_koid);
  EXPECT_EQ(dbg_info.type, static_cast<uint32_t>(ZX_EXCP_FATAL_PAGE_FAULT));

  job_handle->SetTaskPostedCompletionForTest(&task_posted);
  dbg_exc.reset();
  ASSERT_ZX_EQ(task_posted.Wait(zx::sec(10)), ZX_OK);

  if (mode == QueuedTaskDropMode::kDetachAndReattach) {
    JobHandle::AttachConfig config_none;
    config_none.exception_channel_type = JobExceptionChannelType::kNone;
    ASSERT_TRUE(job_handle->Attach(nullptr, config_none).ok());
    job_handle->SetTaskPostedCompletionForTest(nullptr);
    ASSERT_TRUE(job_handle->Attach(this, config_dbg).ok());
  } else {
    job_handle.reset();
  }

  // Confirm the exception token is still held inside main_loop's pending task queue.
  EXPECT_ZX_EQ(fallback_channel.wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(), nullptr),
               ZX_ERR_TIMED_OUT);

  loop().RunUntilNoTasks();

  ASSERT_NO_FATAL_FAILURE(
      ExpectAndHandlePageFault(fallback_channel, faulting_proc, faulting_proc_koid));
  EXPECT_EQ(unhandled_exception_count(), 0);
}

namespace {

TEST_F(ZirconJobHandleTest, Attach_DowngradeAndUnregister) {
  zx::job child_job;
  ASSERT_EQ(zx::job::create(*zx::job::default_job(), 0, &child_job), ZX_OK);

  // Duplicate the job handle so we can test exception channel availability directly.
  zx::job child_job_copy;
  ASSERT_EQ(child_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &child_job_copy), ZX_OK);

  ZirconJobHandle job_handle(std::move(child_job));

  JobHandle::AttachConfig config_exc;
  config_exc.exception_channel_type = JobExceptionChannelType::kException;
  EXPECT_TRUE(job_handle.Attach(this, config_exc).ok());

  // Verify that the exception channel is bound (creating another returns ALREADY_BOUND).
  zx::channel test_ch;
  EXPECT_EQ(child_job_copy.create_exception_channel(0, &test_ch), ZX_ERR_ALREADY_BOUND);

  JobHandle::AttachConfig config_none;
  config_none.exception_channel_type = JobExceptionChannelType::kNone;
  EXPECT_TRUE(job_handle.Attach(this, config_none).ok());

  // Verify that the exception channel was released.
  EXPECT_EQ(child_job_copy.create_exception_channel(0, &test_ch), ZX_OK);
  test_ch.reset();

  EXPECT_TRUE(job_handle.Attach(this, config_exc).ok());
  EXPECT_EQ(child_job_copy.create_exception_channel(0, &test_ch), ZX_ERR_ALREADY_BOUND);

  EXPECT_TRUE(job_handle.Attach(nullptr, config_exc).ok());
  EXPECT_EQ(child_job_copy.create_exception_channel(0, &test_ch), ZX_OK);
}

TEST_F(ZirconJobHandleTest, Attach_SwitchChannelType) {
  zx::job child_job;
  ASSERT_EQ(zx::job::create(*zx::job::default_job(), 0, &child_job), ZX_OK);

  // Duplicate the job handle so we can test exception channel availability directly.
  zx::job child_job_copy;
  ASSERT_EQ(child_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &child_job_copy), ZX_OK);

  ZirconJobHandle job_handle(std::move(child_job));

  JobHandle::AttachConfig config_exc;
  config_exc.exception_channel_type = JobExceptionChannelType::kException;
  EXPECT_TRUE(job_handle.Attach(this, config_exc).ok());

  // Verify that the exception channel is bound (creating another returns ALREADY_BOUND).
  zx::channel test_ch;
  EXPECT_EQ(child_job_copy.create_exception_channel(0, &test_ch), ZX_ERR_ALREADY_BOUND);

  JobHandle::AttachConfig config_dbg;
  config_dbg.exception_channel_type = JobExceptionChannelType::kDebugger;
  EXPECT_TRUE(job_handle.Attach(this, config_dbg).ok());

  // Verify that the non-debugger exception channel was released.
  EXPECT_EQ(child_job_copy.create_exception_channel(0, &test_ch), ZX_OK);
  test_ch.reset();

  EXPECT_TRUE(job_handle.Attach(nullptr, config_exc).ok());
}

TEST_F(ZirconJobHandleTest, DebuggerChannelIgnoresFaultAndRemainsArmed) {
  zx::job child_job;
  ASSERT_ZX_EQ(zx::job::create(*zx::job::default_job(), 0, &child_job), ZX_OK);

  zx::job debugger_job;
  ASSERT_ZX_EQ(child_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &debugger_job), ZX_OK);
  zx::job exception_job;
  ASSERT_ZX_EQ(child_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &exception_job), ZX_OK);

  zx::process faulting_proc;
  zx_koid_t faulting_proc_koid = ZX_KOID_INVALID;
  zx::process second_proc;
  zx_koid_t second_proc_koid = ZX_KOID_INVALID;
  bool process_channel_received_fault = false;

  UnhandledExceptionObserver normal_observer([&](std::unique_ptr<ExceptionHandle> exception) {
    auto fail_cleanup = fit::defer([&] {
      faulting_proc.kill();
      exception->SetResolution(ExceptionHandle::Resolution::kHandled);
      loop().QuitNow();
    });

    EXPECT_EQ(exception->GetPid(), faulting_proc_koid);
    std::unique_ptr<ThreadHandle> thread = exception->GetThreadHandle();
    ASSERT_NE(thread, nullptr);
    EXPECT_EQ(exception->GetType(*thread), debug_ipc::ExceptionType::kPageFault);
    EXPECT_ZX_EQ(faulting_proc.kill(), ZX_OK);
    EXPECT_TRUE(exception->SetResolution(ExceptionHandle::Resolution::kHandled).ok());
    fail_cleanup.cancel();

    if (SpawnChildProcess(child_job, "second-child", &second_proc, &second_proc_koid) != ZX_OK) {
      loop().QuitNow();
    }
  });

  ZirconJobHandle job_handle(std::move(debugger_job));
  JobHandle::AttachConfig config_dbg;
  config_dbg.exception_channel_type = JobExceptionChannelType::kDebugger;
  ASSERT_TRUE(job_handle.Attach(this, config_dbg).ok());
  auto detach_job = MakeDetachGuard(job_handle);

  // Bind a second ZirconJobHandle in kException mode so any fault released by the kDebugger watch
  // with TRY_NEXT is caught locally instead of propagating up the job tree.
  ZirconJobHandle exception_job_handle(std::move(exception_job));
  JobHandle::AttachConfig config_exc;
  config_exc.exception_channel_type = JobExceptionChannelType::kException;
  ASSERT_TRUE(exception_job_handle.Attach(&normal_observer, config_exc).ok());
  auto detach_exception_job = MakeDetachGuard(exception_job_handle);

  set_on_process_starting([&](zx_koid_t pid, ExceptionHandle* start_exception) {
    if (pid == faulting_proc_koid) {
      auto fail_cleanup = fit::defer([&] {
        faulting_proc.kill();
        loop().QuitNow();
      });

      // Redirect the initial thread to an unmapped PC so it raises ZX_EXCP_FATAL_PAGE_FAULT as
      // soon as the start exception is released.
      ASSERT_NO_FATAL_FAILURE(ZeroThreadInstructionPointer(start_exception));
      fail_cleanup.cancel();
    } else if (pid == second_proc_koid) {
      EXPECT_ZX_EQ(second_proc.kill(), ZX_OK);
      loop().QuitNow();
    }
  });
  auto clear_callback = fit::defer([this] { set_on_process_starting({}); });
  zx::channel process_exception_channel;
  auto kill_job = fit::defer([&child_job] {
    if (child_job.is_valid()) {
      child_job.kill();
    }
  });

  ASSERT_ZX_EQ(SpawnChildProcess(child_job, "faulting-child", &faulting_proc, &faulting_proc_koid),
               ZX_OK);

  // Intercept the live fault on the process exception channel first and pass it directly to the
  // kDebugger ZirconJobHandle watcher so this test exercises the non-kException guard even before
  // kernel debugger-channel fault delivery is enabled.
  ASSERT_ZX_EQ(faulting_proc.create_exception_channel(0, &process_exception_channel), ZX_OK);

  async::Wait process_wait(process_exception_channel.get(),
                           ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED);
  process_wait.set_handler([&](async_dispatcher_t* dispatcher, async::Wait* wait,
                               zx_status_t status, const zx_packet_signal_t* signal) {
    if (status == ZX_ERR_CANCELED) {
      return;
    }
    if (status != ZX_OK || !(signal->observed & ZX_CHANNEL_READABLE)) {
      ADD_FAILURE() << "Unexpected wait status on process exception channel: "
                    << zx_status_get_string(status);
      loop().QuitNow();
      return;
    }

    zx_exception_info_t info = {};
    zx::exception exception;
    zx_status_t read_status = process_exception_channel.read(
        0, &info, exception.reset_and_get_address(), sizeof(info), 1, nullptr, nullptr);
    if (read_status != ZX_OK) {
      ADD_FAILURE() << "Failed to read process exception channel: "
                    << zx_status_get_string(read_status);
      loop().QuitNow();
      return;
    }

    EXPECT_EQ(info.pid, faulting_proc_koid);
    EXPECT_EQ(info.type, static_cast<uint32_t>(ZX_EXCP_FATAL_PAGE_FAULT));
    process_channel_received_fault = true;

    DeliverJobException(job_handle, std::move(exception), info);
  });
  auto cancel_wait = fit::defer([&process_wait] { process_wait.Cancel(); });

  ASSERT_ZX_EQ(process_wait.Begin(debug::MessageLoopFuchsia::Current()->dispatcher()), ZX_OK);

  EXPECT_TRUE(RunLoopWithTimeout(loop()));
  EXPECT_EQ(unhandled_exception_count(), 0);
  EXPECT_TRUE(process_channel_received_fault);
  EXPECT_EQ(normal_observer.unhandled_exception_count(), 1);
  ASSERT_EQ(process_starting_koids().size(), 2u);
  EXPECT_EQ(process_starting_koids()[0], faulting_proc_koid);
  EXPECT_EQ(process_starting_koids()[1], second_proc_koid);
}

TEST_F(ZirconJobHandleTest, DebuggerChannelCatchExceptionsToggle) {
  ScopedChildJob child_job;
  ASSERT_ZX_EQ(child_job.Init(), ZX_OK);

  // Register job_handle first and later_dbg_channel second on child_job so catching or dropping
  // faults in place proves whether job_handle preserved its kernel channel registration order.
  zx::channel later_dbg_channel;
  zx::process active_proc;
  zx_koid_t active_proc_koid = ZX_KOID_INVALID;
  zx::suspend_token suspend_token;

  std::unique_ptr<ZirconJobHandle> job_handle = child_job.CreateJobHandle();
  ASSERT_NE(job_handle, nullptr);
  JobHandle::AttachConfig config_dbg;
  config_dbg.exception_channel_type = JobExceptionChannelType::kDebugger;
  config_dbg.catch_exceptions = false;
  ASSERT_TRUE(job_handle->Attach(this, config_dbg).ok());

  ASSERT_ZX_EQ(child_job.CreateDebuggerChannel(&later_dbg_channel), ZX_OK);

  UnhandledExceptionObserver fallback_observer([&](std::unique_ptr<ExceptionHandle> exception) {
    ADD_FAILURE() << "Unexpected fault escaped debugger channels to kException fallback";
    if (active_proc.is_valid()) {
      active_proc.kill();
    }
    exception->SetResolution(ExceptionHandle::Resolution::kHandled);
    loop().QuitNow();
  });
  std::unique_ptr<ZirconJobHandle> fallback_job_handle = child_job.CreateJobHandle();
  ASSERT_NE(fallback_job_handle, nullptr);
  JobHandle::AttachConfig config_exc;
  config_exc.exception_channel_type = JobExceptionChannelType::kException;
  ASSERT_TRUE(fallback_job_handle->Attach(&fallback_observer, config_exc).ok());

  auto kill_job = child_job.MakeKillGuard();

  set_on_process_starting([&](zx_koid_t pid, ExceptionHandle* start_exception) {
    if (pid == active_proc_koid) {
      ZeroThreadInstructionPointer(start_exception);
    }
  });
  auto clear_callbacks = fit::defer([this] {
    set_on_process_starting({});
    set_on_unhandled_exception({});
  });

  bool expect_fault_on_later_dbg = true;
  int later_dbg_fault_count = 0;
  async::Wait later_dbg_wait(later_dbg_channel.get(), ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED);
  later_dbg_wait.set_handler([&](async_dispatcher_t* dispatcher, async::Wait* wait,
                                 zx_status_t status, const zx_packet_signal_t* signal) {
    if (status == ZX_ERR_CANCELED) {
      return;
    }
    if (status != ZX_OK || !(signal->observed & ZX_CHANNEL_READABLE)) {
      ADD_FAILURE() << "Unexpected wait status on later debugger channel: "
                    << zx_status_get_string(status);
      loop().QuitNow();
      return;
    }

    zx_exception_info_t info = {};
    zx::exception exc;
    zx_status_t read_status = later_dbg_channel.read(0, &info, exc.reset_and_get_address(),
                                                     sizeof(info), 1, nullptr, nullptr);
    if (read_status != ZX_OK) {
      ADD_FAILURE() << "Failed to read later debugger channel: "
                    << zx_status_get_string(read_status);
      loop().QuitNow();
      return;
    }

    EXPECT_EQ(info.pid, active_proc_koid);
    if (info.type == ZX_EXCP_PROCESS_STARTING) {
      exc.reset();
      zx_status_t begin_status = wait->Begin(dispatcher);
      if (begin_status != ZX_OK) {
        ADD_FAILURE() << "Failed to re-arm later debugger wait: "
                      << zx_status_get_string(begin_status);
        loop().QuitNow();
      }
      return;
    }

    EXPECT_EQ(info.type, static_cast<uint32_t>(ZX_EXCP_FATAL_PAGE_FAULT));
    EXPECT_TRUE(expect_fault_on_later_dbg);
    later_dbg_fault_count++;
    EXPECT_ZX_EQ(active_proc.kill(), ZX_OK);
    uint32_t state = ZX_EXCEPTION_STATE_HANDLED;
    EXPECT_ZX_EQ(exc.set_property(ZX_PROP_EXCEPTION_STATE, &state, sizeof(state)), ZX_OK);
    exc.reset();
    loop().QuitNow();
  });
  auto cancel_later_wait = fit::defer([&later_dbg_wait] { later_dbg_wait.Cancel(); });

  // With catch_exceptions = false, job_handle drops the fault to later_dbg_channel.
  ASSERT_ZX_EQ(later_dbg_wait.Begin(debug::MessageLoopFuchsia::Current()->dispatcher()), ZX_OK);
  ASSERT_ZX_EQ(
      SpawnChildProcess(child_job.get(), "toggle-order-1", &active_proc, &active_proc_koid), ZX_OK);
  ASSERT_TRUE(RunLoopWithTimeout(loop()));
  EXPECT_EQ(unhandled_exception_count(), 0);
  EXPECT_EQ(later_dbg_fault_count, 1);

  // Toggle false -> true in place; job_handle catches the fault before later_dbg_channel.
  config_dbg.catch_exceptions = true;
  ASSERT_TRUE(job_handle->Attach(this, config_dbg).ok());
  expect_fault_on_later_dbg = false;
  set_on_unhandled_exception([&](std::unique_ptr<ExceptionHandle> exception) {
    EXPECT_NE(exception->GetKoid(), ZX_KOID_INVALID);
    EXPECT_EQ(exception->GetPid(), active_proc_koid);
    std::unique_ptr<ThreadHandle> thread = exception->GetThreadHandle();
    ASSERT_NE(thread, nullptr);
    EXPECT_EQ(exception->GetType(*thread), debug_ipc::ExceptionType::kPageFault);
    EXPECT_ZX_EQ(active_proc.kill(), ZX_OK);
    EXPECT_TRUE(exception->SetResolution(ExceptionHandle::Resolution::kHandled).ok());
    loop().QuitNow();
  });

  ASSERT_ZX_EQ(later_dbg_wait.Begin(debug::MessageLoopFuchsia::Current()->dispatcher()), ZX_OK);
  zx::process proc2;
  ASSERT_ZX_EQ(SpawnChildProcess(child_job.get(), "toggle-order-2", &proc2, &active_proc_koid),
               ZX_OK);
  active_proc = std::move(proc2);

  ASSERT_TRUE(RunLoopWithTimeout(loop()));
  later_dbg_wait.Cancel();
  loop().RunUntilNoTasks();
  EXPECT_EQ(unhandled_exception_count(), 1);
  EXPECT_EQ(later_dbg_fault_count, 1);

  // Toggle true -> false in place and verify immediate drop on the watcher thread while
  // main_loop is stopped.
  config_dbg.catch_exceptions = false;
  ASSERT_TRUE(job_handle->Attach(this, config_dbg).ok());
  set_on_unhandled_exception({});
  ArmZeroPcSuspendAndQuit(active_proc, active_proc_koid, &suspend_token);

  zx::process proc3;
  ASSERT_ZX_EQ(SpawnChildProcess(child_job.get(), "toggle-order-3", &proc3, &active_proc_koid),
               ZX_OK);
  active_proc = std::move(proc3);

  ASSERT_TRUE(RunLoopWithTimeout(loop()));
  ASSERT_TRUE(suspend_token.is_valid());

  // Release the suspend now that main_loop is stopped so proc3 can deliver
  // ZX_EXCP_PROCESS_STARTING to later_dbg_channel (a suspended thread stays parked when the first
  // job debugger closes its start exception). Hold later_dbg_channel's start exception briefly to
  // verify no page fault arrives before proc3 is released to run at PC=0.
  suspend_token.reset();
  zx_exception_info_t start_info = {};
  zx::exception start_exc;
  ASSERT_ZX_EQ(WaitAndReadException(later_dbg_channel, zx::deadline_after(zx::sec(10)), &start_info,
                                    &start_exc),
               ZX_OK);
  EXPECT_EQ(start_info.pid, active_proc_koid);
  EXPECT_EQ(start_info.type, static_cast<uint32_t>(ZX_EXCP_PROCESS_STARTING));
  EXPECT_ZX_EQ(later_dbg_channel.wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(), nullptr),
               ZX_ERR_TIMED_OUT);
  start_exc.reset();

  ASSERT_NO_FATAL_FAILURE(
      ExpectAndHandlePageFault(later_dbg_channel, active_proc, active_proc_koid));

  loop().RunUntilNoTasks();
  EXPECT_EQ(unhandled_exception_count(), 1);
  EXPECT_EQ(fallback_observer.unhandled_exception_count(), 0);
}

TEST_F(ZirconJobHandleTest, DebuggerChannelDropsChildFaultWhileMainLoopStopped) {
  ScopedChildJob child_job;
  ASSERT_ZX_EQ(child_job.Init(), ZX_OK);

  zx::channel fallback_channel;
  ASSERT_ZX_EQ(child_job.CreateExceptionChannel(&fallback_channel), ZX_OK);

  zx::suspend_token suspend_token;
  std::unique_ptr<ZirconJobHandle> job_handle = child_job.CreateJobHandle();
  ASSERT_NE(job_handle, nullptr);
  JobHandle::AttachConfig config_dbg;
  config_dbg.exception_channel_type = JobExceptionChannelType::kDebugger;
  config_dbg.catch_exceptions = false;
  ASSERT_TRUE(job_handle->Attach(this, config_dbg).ok());
  auto kill_job = child_job.MakeKillGuard();

  zx::process faulting_proc;
  zx_koid_t faulting_proc_koid = ZX_KOID_INVALID;
  ArmZeroPcSuspendAndQuit(faulting_proc, faulting_proc_koid, &suspend_token);
  auto clear_callback = fit::defer([this] { set_on_process_starting({}); });

  ASSERT_ZX_EQ(
      SpawnChildProcess(child_job.get(), "stopped-loop-child", &faulting_proc, &faulting_proc_koid),
      ZX_OK);

  ASSERT_TRUE(RunLoopWithTimeout(loop()));
  ASSERT_TRUE(suspend_token.is_valid());
  EXPECT_ZX_EQ(fallback_channel.wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(), nullptr),
               ZX_ERR_TIMED_OUT);

  // Release the suspend while main_loop is stopped so the watcher thread must drop the fault at
  // TRY_NEXT without waking or posting to the main loop.
  suspend_token.reset();

  ASSERT_NO_FATAL_FAILURE(
      ExpectAndHandlePageFault(fallback_channel, faulting_proc, faulting_proc_koid));

  loop().RunUntilNoTasks();
  EXPECT_EQ(unhandled_exception_count(), 0);
}

TEST_F(ZirconJobHandleTest, SelfProcessFaultDropsWhileMainLoopStopped) {
  zx::job self_job;
  ASSERT_ZX_EQ(zx::job::default_job()->duplicate(ZX_RIGHT_SAME_RIGHTS, &self_job), ZX_OK);

  ZirconJobHandle self_job_handle(std::move(self_job));
  JobHandle::AttachConfig config_dbg;
  config_dbg.exception_channel_type = JobExceptionChannelType::kDebugger;
  config_dbg.catch_exceptions = true;
  ASSERT_TRUE(self_job_handle.Attach(this, config_dbg).ok());

  const uint32_t page_size = zx_system_get_page_size();
  constexpr zx_vm_option_t kAllocOpts =
      ZX_VM_CAN_MAP_SPECIFIC | ZX_VM_CAN_MAP_READ | ZX_VM_CAN_MAP_WRITE;
  constexpr zx_vm_option_t kMapOpts = ZX_VM_PERM_READ | ZX_VM_PERM_WRITE | ZX_VM_SPECIFIC;

  zx::vmar fault_vmar;
  zx_vaddr_t fault_addr = 0;
  ASSERT_ZX_EQ(zx::vmar::root_self()->allocate(kAllocOpts, 0, page_size, &fault_vmar, &fault_addr),
               ZX_OK);
  auto destroy_vmar = fit::defer([&fault_vmar] {
    if (fault_vmar.is_valid()) {
      fault_vmar.destroy();
    }
  });

  zx::channel thread_exc_channel;
  std::mutex channel_mutex;
  zx::event channel_ready;
  ASSERT_ZX_EQ(zx::event::create(0, &channel_ready), ZX_OK);

  std::thread worker([&] {
    zx::channel local_channel;
    zx_status_t ch_status = zx::thread::self()->create_exception_channel(0, &local_channel);
    EXPECT_ZX_EQ(ch_status, ZX_OK);
    {
      std::scoped_lock lock(channel_mutex);
      thread_exc_channel = std::move(local_channel);
    }
    zx_status_t sig_status = channel_ready.signal(0, kChannelReadySignal);
    EXPECT_ZX_EQ(sig_status, ZX_OK);
    if (ch_status != ZX_OK || sig_status != ZX_OK) {
      return;
    }
    *VaddrToPtr<uint32_t>(fault_addr) = 0x12345678u;
  });
  auto join_worker = fit::defer([&worker] {
    if (worker.joinable()) {
      worker.join();
    }
  });

  zx_signals_t ready_observed = 0;
  ASSERT_ZX_EQ(
      channel_ready.wait_one(kChannelReadySignal, zx::deadline_after(zx::sec(10)), &ready_observed),
      ZX_OK);
  {
    std::scoped_lock lock(channel_mutex);
    ASSERT_TRUE(thread_exc_channel.is_valid());
  }

  // Wait synchronously without running main_loop; JOB_DEBUGGER runs before the thread exception
  // channel, so arrival here proves the watcher thread dropped the self-process fault immediately.
  zx_exception_info_t info = {};
  zx::exception exception;
  zx_status_t wait_status =
      WaitAndReadException(thread_exc_channel, zx::deadline_after(zx::sec(10)), &info, &exception);
  if (wait_status != ZX_OK) {
    JobHandle::AttachConfig config_none;
    config_none.exception_channel_type = JobExceptionChannelType::kNone;
    self_job_handle.Attach(nullptr, config_none);
    loop().RunUntilNoTasks();

    zx_exception_info_t recovery_info = {};
    zx::exception recovery_exc;
    if (WaitAndReadException(thread_exc_channel, zx::deadline_after(zx::sec(2)), &recovery_info,
                             &recovery_exc) == ZX_OK) {
      zx::vmo backing_vmo;
      zx_vaddr_t mapped_addr = 0;
      if (zx::vmo::create(page_size, 0, &backing_vmo) == ZX_OK &&
          fault_vmar.map(kMapOpts, 0, backing_vmo, 0, page_size, &mapped_addr) == ZX_OK) {
        uint32_t state = ZX_EXCEPTION_STATE_HANDLED;
        recovery_exc.set_property(ZX_PROP_EXCEPTION_STATE, &state, sizeof(state));
      }
      recovery_exc.reset();
    }
    FAIL() << "Failed waiting for self-process fault on thread exception channel: "
           << zx_status_get_string(wait_status);
  }

  EXPECT_EQ(info.pid, zircon::KoidForObject(*zx::process::self()));
  EXPECT_EQ(info.type, static_cast<uint32_t>(ZX_EXCP_FATAL_PAGE_FAULT));

  zx::vmo backing_vmo;
  ASSERT_ZX_EQ(zx::vmo::create(page_size, 0, &backing_vmo), ZX_OK);
  zx_vaddr_t mapped_addr = 0;
  ASSERT_ZX_EQ(fault_vmar.map(kMapOpts, 0, backing_vmo, 0, page_size, &mapped_addr), ZX_OK);
  EXPECT_EQ(mapped_addr, fault_addr);

  uint32_t state = ZX_EXCEPTION_STATE_HANDLED;
  EXPECT_ZX_EQ(exception.set_property(ZX_PROP_EXCEPTION_STATE, &state, sizeof(state)), ZX_OK);
  exception.reset();

  worker.join();
  EXPECT_EQ(*VaddrToPtr<uint32_t>(fault_addr), 0x12345678u);

  // Raise ZX_EXCP_USER_CODE_PROCESS_NAME_CHANGED from a worker thread with a bounded wait so a
  // regression fails cleanly instead of wedging the main thread inside the syscall.
  std::atomic<zx_status_t> user_exception_status{ZX_ERR_INTERNAL};
  libsync::Completion user_exception_done;
  std::thread user_exc_worker([&] {
    zx_exception_context_t user_context = {};
    user_context.synth_code = ZX_EXCP_USER_CODE_PROCESS_NAME_CHANGED;
    user_exception_status.store(
        zx_thread_raise_exception(ZX_EXCEPTION_TARGET_JOB_DEBUGGER, ZX_EXCP_USER, &user_context),
        std::memory_order_release);
    user_exception_done.Signal();
  });
  auto join_user_worker = fit::defer([&user_exc_worker] {
    if (user_exc_worker.joinable()) {
      user_exc_worker.join();
    }
  });

  zx_status_t user_wait_status = user_exception_done.Wait(zx::sec(10));
  if (user_wait_status != ZX_OK) {
    JobHandle::AttachConfig config_none;
    config_none.exception_channel_type = JobExceptionChannelType::kNone;
    self_job_handle.Attach(nullptr, config_none);
    loop().RunUntilNoTasks();
    user_exc_worker.join();
    FAIL() << "Timed out waiting for self-process user exception to complete: "
           << zx_status_get_string(user_wait_status);
  }
  user_exc_worker.join();
  EXPECT_ZX_EQ(user_exception_status.load(std::memory_order_acquire), ZX_OK);

  loop().RunUntilNoTasks();
  EXPECT_EQ(process_name_changed_count(), 0);
  EXPECT_EQ(unhandled_exception_count(), 0);
}

TEST_F(ZirconJobHandleTest, DetachAndReattachDropsQueuedTask) {
  RunQueuedTaskDropTest(QueuedTaskDropMode::kDetachAndReattach);
}

TEST_F(ZirconJobHandleTest, DestroyDropsQueuedTask) {
  RunQueuedTaskDropTest(QueuedTaskDropMode::kDestroy);
}

}  // namespace

}  // namespace debug_agent
