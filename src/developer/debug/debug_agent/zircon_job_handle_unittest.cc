// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/zircon_job_handle.h"

#include <lib/async/cpp/wait.h>
#include <lib/fdio/spawn.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/zx/channel.h>
#include <lib/zx/exception.h>
#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <lib/zx/thread.h>
#include <zircon/syscalls/debug.h>
#include <zircon/syscalls/exception.h>

#include <iterator>
#include <memory>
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
#include "src/developer/debug/shared/zircon_exception_watcher.h"

namespace debug_agent {

namespace {

constexpr zx_rights_t kSameRights = ZX_RIGHT_SAME_RIGHTS;       // NOLINT(bugprone-signed-bitwise)
constexpr zx_signals_t kChannelReadable = ZX_CHANNEL_READABLE;  // NOLINT(bugprone-signed-bitwise)
constexpr zx_signals_t kChannelPeerClosed =
    ZX_CHANNEL_PEER_CLOSED;  // NOLINT(bugprone-signed-bitwise)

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
                            std::unique_ptr<ExceptionHandle> exception) override {}
  void OnUnhandledException(std::unique_ptr<ExceptionHandle> exception) override {
    unhandled_exception_count_++;
    if (on_unhandled_exception_) {
      on_unhandled_exception_(std::move(exception));
    }
  }

  const std::vector<zx_koid_t>& process_starting_koids() const { return process_starting_koids_; }
  int unhandled_exception_count() const { return unhandled_exception_count_; }
  void set_on_process_starting(fit::function<void(zx_koid_t, ExceptionHandle*)> cb) {
    on_process_starting_ = std::move(cb);
  }
  void set_on_unhandled_exception(fit::function<void(std::unique_ptr<ExceptionHandle>)> cb) {
    on_unhandled_exception_ = std::move(cb);
  }

 private:
  std::vector<zx_koid_t> process_starting_koids_;
  int unhandled_exception_count_ = 0;
  fit::function<void(zx_koid_t, ExceptionHandle*)> on_process_starting_;
  fit::function<void(std::unique_ptr<ExceptionHandle>)> on_unhandled_exception_;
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

TEST_F(ZirconJobHandleTest, Attach_DowngradeAndUnregister) {
  zx::job child_job;
  ASSERT_EQ(zx::job::create(*zx::job::default_job(), 0, &child_job), ZX_OK);

  // Duplicate the job handle so we can test exception channel availability directly.
  zx::job child_job_copy;
  ASSERT_EQ(child_job.duplicate(kSameRights, &child_job_copy), ZX_OK);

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
  ASSERT_EQ(child_job.duplicate(kSameRights, &child_job_copy), ZX_OK);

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
  ASSERT_ZX_EQ(child_job.duplicate(kSameRights, &debugger_job), ZX_OK);
  zx::job exception_job;
  ASSERT_ZX_EQ(child_job.duplicate(kSameRights, &exception_job), ZX_OK);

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

  async::Wait process_wait(process_exception_channel.get(), kChannelReadable | kChannelPeerClosed);
  process_wait.set_handler([&](async_dispatcher_t* dispatcher, async::Wait* wait,
                               zx_status_t status, const zx_packet_signal_t* signal) {
    if (status == ZX_ERR_CANCELED) {
      return;
    }
    if (status != ZX_OK || !(signal->observed & kChannelReadable)) {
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

    static_cast<debug::ZirconExceptionWatcher&>(job_handle)
        .OnJobException(std::move(exception), info);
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
  zx::job child_job;
  ASSERT_ZX_EQ(zx::job::create(*zx::job::default_job(), 0, &child_job), ZX_OK);

  zx::job debugger_job;
  ASSERT_ZX_EQ(child_job.duplicate(kSameRights, &debugger_job), ZX_OK);
  zx::job exception_job;
  ASSERT_ZX_EQ(child_job.duplicate(kSameRights, &exception_job), ZX_OK);

  ZirconJobHandle job_handle(std::move(debugger_job));
  JobHandle::AttachConfig config_dbg;
  config_dbg.exception_channel_type = JobExceptionChannelType::kDebugger;
  config_dbg.catch_exceptions = false;
  ASSERT_TRUE(job_handle.Attach(this, config_dbg).ok());
  auto detach_job = MakeDetachGuard(job_handle);

  zx::process faulting_proc;
  zx_koid_t faulting_proc_koid = ZX_KOID_INVALID;
  auto handle_fault = [&](std::unique_ptr<ExceptionHandle> exception) {
    EXPECT_NE(exception->GetKoid(), ZX_KOID_INVALID);
    EXPECT_EQ(exception->GetPid(), faulting_proc_koid);
    EXPECT_ZX_EQ(faulting_proc.kill(), ZX_OK);
    EXPECT_TRUE(exception->SetResolution(ExceptionHandle::Resolution::kHandled).ok());
    loop().QuitNow();
  };

  UnhandledExceptionObserver normal_observer(handle_fault);

  ZirconJobHandle exception_job_handle(std::move(exception_job));
  JobHandle::AttachConfig config_exc;
  config_exc.exception_channel_type = JobExceptionChannelType::kException;
  ASSERT_TRUE(exception_job_handle.Attach(&normal_observer, config_exc).ok());
  auto detach_exception_job = MakeDetachGuard(exception_job_handle);

  set_on_process_starting([&](zx_koid_t pid, ExceptionHandle* start_exception) {
    if (pid == faulting_proc_koid) {
      ZeroThreadInstructionPointer(start_exception);
    }
  });
  auto clear_callbacks = fit::defer([this] {
    set_on_process_starting({});
    set_on_unhandled_exception({});
  });
  auto kill_job = fit::defer([&child_job] {
    if (child_job.is_valid()) {
      child_job.kill();
    }
  });

  ASSERT_ZX_EQ(SpawnChildProcess(child_job, "toggle-fault", &faulting_proc, &faulting_proc_koid),
               ZX_OK);

  ASSERT_TRUE(RunLoopWithTimeout(loop()));
  EXPECT_EQ(unhandled_exception_count(), 0);
  EXPECT_EQ(normal_observer.unhandled_exception_count(), 1);

  // Toggle catch_exceptions = true in place on the same kDebugger watch while keeping the
  // kException fallback bound, then spawn another faulting process to verify live kernel delivery
  // to OnUnhandledException without letting a regression escape to crashsvc.
  config_dbg.catch_exceptions = true;
  ASSERT_TRUE(job_handle.Attach(this, config_dbg).ok());

  zx::process faulting_proc2;
  set_on_unhandled_exception(handle_fault);
  ASSERT_ZX_EQ(SpawnChildProcess(child_job, "toggle-fault-2", &faulting_proc2, &faulting_proc_koid),
               ZX_OK);
  faulting_proc = std::move(faulting_proc2);

  EXPECT_TRUE(RunLoopWithTimeout(loop()));
  EXPECT_EQ(unhandled_exception_count(), 1);
  EXPECT_EQ(normal_observer.unhandled_exception_count(), 1);
}

}  // namespace
}  // namespace debug_agent
