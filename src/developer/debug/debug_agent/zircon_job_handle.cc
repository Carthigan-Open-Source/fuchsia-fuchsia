// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/zircon_job_handle.h"

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/async/cpp/wait.h>
#include <lib/fit/result.h>
#include <lib/sync/cpp/completion.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/channel.h>
#include <lib/zx/exception.h>
#include <lib/zx/process.h>
#include <lib/zx/thread.h>
#include <zircon/status.h>
#include <zircon/syscalls/exception.h>

#include <atomic>
#include <mutex>
#include <utility>

#include "src/developer/debug/debug_agent/zircon_exception_handle.h"
#include "src/developer/debug/debug_agent/zircon_process_handle.h"
#include "src/developer/debug/debug_agent/zircon_utils.h"
#include "src/developer/debug/shared/logging/logging.h"
#include "src/developer/debug/shared/message_loop.h"

namespace debug_agent {

namespace {

constexpr zx_signals_t kChannelReadable = ZX_CHANNEL_READABLE;
constexpr zx_signals_t kChannelPeerClosed = ZX_CHANNEL_PEER_CLOSED;

zx_koid_t SelfPid() {
  static const zx_koid_t kSelfPid = zircon::KoidForObject(*zx::process::self());
  return kSelfPid;
}

bool ShouldForwardJobException(JobExceptionChannelType channel_type, bool catch_exceptions,
                               const zx_exception_info_t& info) {
  if (SelfPid() != ZX_KOID_INVALID && info.pid == SelfPid()) {
    return false;
  }
  if (info.type == ZX_EXCP_PROCESS_STARTING || info.type == ZX_EXCP_USER) {
    return true;
  }
  return channel_type == JobExceptionChannelType::kException ||
         (channel_type == JobExceptionChannelType::kDebugger && catch_exceptions);
}

}  // namespace

// Shared background loop that drains job exception channels off the main message loop.
//
// Only main-thread ZirconJobHandle::watcher_thread_ members may hold shared_ptr references so
// ~WatcherThread() never runs on the watcher thread and deadlocks in loop_.Shutdown().
class ZirconJobHandle::WatcherThread {
 public:
  static fit::result<debug::Status, std::shared_ptr<WatcherThread>> Acquire() {
    struct Singleton {
      std::mutex mutex;
      std::weak_ptr<WatcherThread> instance;
    };
    static auto* const kSingleton = new Singleton();

    std::scoped_lock lock(kSingleton->mutex);
    if (std::shared_ptr<WatcherThread> existing = kSingleton->instance.lock()) {
      return fit::ok(std::move(existing));
    }

    std::shared_ptr<WatcherThread> created(new WatcherThread());
    if (zx_status_t status = created->loop_.StartThread("job-exceptions"); status != ZX_OK) {
      return fit::error(debug::ZxStatus(status));
    }
    kSingleton->instance = created;
    return fit::ok(std::move(created));
  }

  ~WatcherThread() { loop_.Shutdown(); }

  WatcherThread(const WatcherThread&) = delete;
  WatcherThread& operator=(const WatcherThread&) = delete;

  async_dispatcher_t* dispatcher() const { return loop_.dispatcher(); }

 private:
  WatcherThread() = default;

  async::Loop loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
};

// Owns the kernel exception channel and async wait for one ZirconJobHandle watch.
//
// Start(), Stop(), and OnChannelSignal() run strictly on the watcher thread so wait registration
// and cancellation stay serialized with channel reads.
class ZirconJobHandle::WatchState {
 public:
  WatchState(zx::channel exception_channel, JobExceptionChannelType channel_type,
             bool catch_exceptions, debug::MessageLoop* main_loop,
             fxl::WeakPtr<ZirconJobHandle> weak_handle)
      : exception_channel_(std::move(exception_channel)),
        channel_type_(channel_type),
        catch_exceptions_(catch_exceptions),
        main_loop_(main_loop),
        weak_handle_(std::move(weak_handle)) {
    FX_DCHECK(main_loop_);
  }

  zx_status_t Start(async_dispatcher_t* dispatcher) {
    wait_.set_object(exception_channel_.get());
    wait_.set_trigger(kChannelReadable | kChannelPeerClosed);
    return wait_.Begin(dispatcher);
  }

  void Stop() {
    (void)wait_.Cancel();
    exception_channel_.reset();
  }

  JobExceptionChannelType channel_type() const { return channel_type_; }
  bool catch_exceptions() const { return catch_exceptions_.load(std::memory_order_relaxed); }

  void SetCatchExceptions(bool value) { catch_exceptions_.store(value, std::memory_order_relaxed); }

  void SetTaskPostedCompletionForTest(libsync::Completion* completion) {
    task_posted_for_test_.store(completion, std::memory_order_release);
  }

 private:
  void OnChannelSignal(async_dispatcher_t* dispatcher, async::WaitBase* wait, zx_status_t status,
                       const zx_packet_signal_t* signal) {
    if (status == ZX_ERR_CANCELED) {
      return;
    }
    if (status != ZX_OK) {
      FX_LOGS(WARNING) << "Job exception wait failed: " << zx_status_get_string(status);
      exception_channel_.reset();
      return;
    }

    FX_DCHECK(signal);
    // Check READABLE before PEER_CLOSED so queued exceptions drain before teardown.
    if (!(signal->observed & kChannelReadable)) {
      exception_channel_.reset();
      return;
    }

    zx_exception_info_t info = {};
    zx::exception exception;
    uint32_t actual_bytes = 0;
    uint32_t actual_handles = 0;
    zx_status_t read_status =
        exception_channel_.read(0, &info, exception.reset_and_get_address(), sizeof(info), 1,
                                &actual_bytes, &actual_handles);
    if (read_status != ZX_OK && read_status != ZX_ERR_SHOULD_WAIT) {
      if (read_status != ZX_ERR_PEER_CLOSED) {
        FX_LOGS(WARNING) << "Failed to read job exception channel: "
                         << zx_status_get_string(read_status);
      }
      exception_channel_.reset();
      return;
    }

    RearmWait(dispatcher);
    if (read_status == ZX_ERR_SHOULD_WAIT) {
      return;
    }
    if (actual_bytes != sizeof(info) || actual_handles != 1) {
      FX_LOGS(WARNING) << "Unexpected job exception message size: bytes=" << actual_bytes
                       << " handles=" << actual_handles;
      return;
    }

    // Drop self-process and ignored non-start, non-user exceptions immediately at TRY_NEXT.
    if (!ShouldForwardJobException(channel_type_, catch_exceptions_.load(std::memory_order_relaxed),
                                   info)) {
      return;
    }

    main_loop_->PostTask(FROM_HERE,
                         [weak = weak_handle_, exc = std::move(exception), info] mutable {
                           if (!weak) {
                             return;
                           }
                           weak->OnJobException(std::move(exc), info);
                         });
    if (libsync::Completion* completion = task_posted_for_test_.load(std::memory_order_acquire)) {
      completion->Signal();
    }
  }

  void RearmWait(async_dispatcher_t* dispatcher) {
    zx_status_t begin_status = wait_.Begin(dispatcher);
    if (begin_status != ZX_OK && begin_status != ZX_ERR_BAD_STATE) {
      FX_LOGS(WARNING) << "Failed to re-arm job exception wait: "
                       << zx_status_get_string(begin_status);
    }
  }

  zx::channel exception_channel_;
  async::WaitMethod<WatchState, &WatchState::OnChannelSignal> wait_{this};
  const JobExceptionChannelType channel_type_;
  std::atomic<bool> catch_exceptions_;
  debug::MessageLoop* const main_loop_;
  const fxl::WeakPtr<ZirconJobHandle> weak_handle_;
  std::atomic<libsync::Completion*> task_posted_for_test_{nullptr};
};

ZirconJobHandle::ZirconJobHandle(zx::job j)
    : job_koid_(zircon::KoidForObject(j)), job_(std::move(j)), weak_factory_(this) {}

ZirconJobHandle::ZirconJobHandle(const ZirconJobHandle& other)
    : job_koid_(other.job_koid_), weak_factory_(this) {
  other.job_.duplicate(ZX_RIGHT_SAME_RIGHTS, &job_);
}

ZirconJobHandle::~ZirconJobHandle() { StopWatching(); }

std::unique_ptr<JobHandle> ZirconJobHandle::Duplicate() const {
  return std::make_unique<ZirconJobHandle>(*this);
}

std::string ZirconJobHandle::GetName() const { return zircon::NameForObject(job_); }

std::vector<std::unique_ptr<JobHandle>> ZirconJobHandle::GetChildJobs() const {
  std::vector<std::unique_ptr<JobHandle>> result;
  for (auto& zx_job : zircon::GetChildJobs(job_))
    result.push_back(std::make_unique<ZirconJobHandle>(std::move(zx_job)));
  return result;
}

std::vector<std::unique_ptr<ProcessHandle>> ZirconJobHandle::GetChildProcesses() const {
  std::vector<std::unique_ptr<ProcessHandle>> result;
  for (auto& zx_process : zircon::GetChildProcesses(job_))
    result.push_back(std::make_unique<ZirconProcessHandle>(std::move(zx_process)));
  return result;
}

debug::Status ZirconJobHandle::Attach(JobExceptionObserver* observer, AttachConfig attach_config) {
  if (!observer || attach_config.exception_channel_type == JobExceptionChannelType::kNone) {
    StopWatching();
    return debug::Status();
  }

  // watch_state_ stays non-null after a wait error or PEER_CLOSED (which only happens once the
  // job is dead), so returning OK on a same-type re-Attach without rebinding is intentional.
  if (watch_state_ && watch_state_->channel_type() == attach_config.exception_channel_type) {
    exception_observer_ = observer;
    watch_state_->SetCatchExceptions(attach_config.catch_exceptions);
    return debug::Status();
  }

  StopWatching();

  DEBUG_LOG(Agent) << "Registering for JobExceptions";
  zx::channel exception_channel;
  uint32_t options = attach_config.exception_channel_type == JobExceptionChannelType::kDebugger
                         ? ZX_EXCEPTION_CHANNEL_DEBUGGER
                         : 0;
  if (zx_status_t status = job_.create_exception_channel(options, &exception_channel);
      status != ZX_OK) {
    return debug::ZxStatus(status);
  }

  fit::result<debug::Status, std::shared_ptr<WatcherThread>> watcher_result =
      WatcherThread::Acquire();
  if (watcher_result.is_error()) {
    return watcher_result.error_value();
  }
  std::shared_ptr<WatcherThread> watcher_thread = std::move(watcher_result).value();

  debug::MessageLoop* main_loop = debug::MessageLoop::Current();
  FX_DCHECK(main_loop);
  if (!main_loop) {
    return debug::Status("No current message loop.");
  }

  auto state = std::make_unique<WatchState>(
      std::move(exception_channel), attach_config.exception_channel_type,
      attach_config.catch_exceptions, main_loop, weak_factory_.GetWeakPtr());

  libsync::Completion started;
  zx_status_t begin_status = ZX_OK;
  zx_status_t post_status =
      async::PostTask(watcher_thread->dispatcher(),
                      [state_ptr = state.get(), dispatcher = watcher_thread->dispatcher(),
                       &begin_status, &started] {
                        begin_status = state_ptr->Start(dispatcher);
                        started.Signal();
                      });
  if (post_status != ZX_OK) {
    return debug::ZxStatus(post_status);
  }
  started.Wait();
  if (begin_status != ZX_OK) {
    return debug::ZxStatus(begin_status);
  }

  watcher_thread_ = std::move(watcher_thread);
  watch_state_ = std::move(state);
  exception_observer_ = observer;
  return debug::Status();
}

void ZirconJobHandle::SetTaskPostedCompletionForTest(libsync::Completion* completion) {
  if (watch_state_) {
    watch_state_->SetTaskPostedCompletionForTest(completion);
  } else {
    FX_DCHECK(!completion);
  }
}

void ZirconJobHandle::StopWatching() {
  if (watch_state_) {
    FX_DCHECK(watcher_thread_);
    libsync::Completion done;
    zx_status_t post_status = async::PostTask(watcher_thread_->dispatcher(),
                                              [state = std::move(watch_state_), &done] mutable {
                                                state->Stop();
                                                state.reset();
                                                done.Signal();
                                              });
    FX_CHECK(post_status == ZX_OK);
    done.Wait();
  }
  weak_factory_.InvalidateWeakPtrs();
  watcher_thread_.reset();
  exception_observer_ = nullptr;
}

void ZirconJobHandle::OnJobException(zx::exception exception, zx_exception_info_t exception_info) {
  if (!exception_observer_ || !watch_state_) {
    return;
  }
  if (!ShouldForwardJobException(watch_state_->channel_type(), watch_state_->catch_exceptions(),
                                 exception_info)) {
    // Non-start exceptions also arrive on kDebugger job channels under RFC-0281. Leave them at
    // default ZX_EXCEPTION_STATE_TRY_NEXT when catch_exceptions_ is false so downstream exception
    // channels handle them.
    return;
  }

  zx::thread thread;
  zx_status_t status = exception.get_thread(&thread);
  if (status != ZX_OK) {
    LOGS(Warn) << "Failed to get thread " << exception_info.tid
               << " from exception_info: " << zx_status_get_string(status);
    return;
  }

  zx_exception_report_t report = {};
  status =
      thread.get_info(ZX_INFO_THREAD_EXCEPTION_REPORT, &report, sizeof(report), nullptr, nullptr);
  if (status != ZX_OK) {
    LOGS(Warn) << "Failed to get thread exception report for thread " << exception_info.tid << ": "
               << zx_status_get_string(status);
    return;
  }

  if (exception_info.type == ZX_EXCP_USER &&
      report.context.synth_code != ZX_EXCP_USER_CODE_PROCESS_NAME_CHANGED) {
    return;
  }

  std::unique_ptr<ZirconProcessHandle> process_handle;
  if (exception_info.type == ZX_EXCP_PROCESS_STARTING || exception_info.type == ZX_EXCP_USER) {
    zx::process process;
    if (zx_status_t proc_status = exception.get_process(&process); proc_status != ZX_OK) {
      LOGS(Warn) << "Failed to get process " << exception_info.pid
                 << " from exception_info: " << zx_status_get_string(proc_status);
      return;
    }
    process_handle = std::make_unique<ZirconProcessHandle>(std::move(process));
  }

  auto exception_handle =
      std::make_unique<ZirconExceptionHandle>(std::move(exception), exception_info, report);
  if (exception_info.type == ZX_EXCP_PROCESS_STARTING) {
    exception_observer_->OnProcessStarting(std::move(process_handle), std::move(exception_handle));
  } else if (exception_info.type == ZX_EXCP_USER) {
    exception_observer_->OnProcessNameChanged(std::move(process_handle),
                                              std::move(exception_handle));
  } else {
    // We got an architectural or policy exception on a kException or opted-in kDebugger job
    // channel. Forward it to the observer for interactive or crash reporting.
    exception_observer_->OnUnhandledException(std::move(exception_handle));
  }
}

}  // namespace debug_agent
