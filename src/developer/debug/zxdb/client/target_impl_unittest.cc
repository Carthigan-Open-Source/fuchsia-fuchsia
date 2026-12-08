// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/client/target_impl.h"

#include <deque>

#include <gtest/gtest.h>

#include "src/developer/debug/shared/platform_message_loop.h"
#include "src/developer/debug/shared/test_stream_buffer.h"
#include "src/developer/debug/shared/zx_status.h"
#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/client/process_observer.h"
#include "src/developer/debug/zxdb/client/remote_api.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/client/thread.h"
#include "src/developer/debug/zxdb/client/thread_observer.h"
#include "src/developer/debug/zxdb/common/test_with_loop.h"
#include "src/developer/debug/zxdb/symbols/process_symbols.h"

namespace zxdb {

namespace {

using debug::MessageLoop;

class TargetSink : public RemoteAPI {
 public:
  TargetSink() = default;
  ~TargetSink() = default;

  void set_launch_err(const Err& err) { launch_err_ = err; }
  void set_launch_reply(const debug_ipc::RunBinaryReply& reply) { launch_reply_ = reply; }

  void set_attach_err(const Err& err) { attach_err_ = err; }
  void set_attach_reply(const debug_ipc::AttachReply& reply) { attach_reply_ = reply; }
  void set_defer_attach_reply(bool defer) { defer_attach_reply_ = defer; }
  void CompleteDeferredAttachReply() {
    ASSERT_FALSE(deferred_attach_cbs_.empty());
    auto cb = std::move(deferred_attach_cbs_.front());
    deferred_attach_cbs_.pop_front();
    cb(attach_err_, attach_reply_);
  }

  const std::vector<debug_ipc::AttachRequest>& attach_requests() const { return attach_requests_; }
  int modules_call_count() const { return static_cast<int>(modules_request_koids_.size()); }
  const std::vector<uint64_t>& modules_request_koids() const { return modules_request_koids_; }
  int resume_call_count() const { return resume_call_count_; }

  void RunBinary(const debug_ipc::RunBinaryRequest& request,
                 fit::callback<void(const Err&, debug_ipc::RunBinaryReply)> cb) override {
    MessageLoop::Current()->PostTask(
        FROM_HERE, [this, cb = std::move(cb)]() mutable { cb(launch_err_, launch_reply_); });
  }

  void Kill(const debug_ipc::KillRequest& request,
            fit::callback<void(const Err&, debug_ipc::KillReply)> cb) override {
    MessageLoop::Current()->PostTask(FROM_HERE, [cb = std::move(cb)]() mutable {
      // For now, always report success.
      cb(Err(), debug_ipc::KillReply());
    });
  }

  void Attach(const debug_ipc::AttachRequest& request,
              fit::callback<void(const Err&, debug_ipc::AttachReply)> cb) override {
    attach_requests_.push_back(request);
    if (defer_attach_reply_) {
      deferred_attach_cbs_.push_back(std::move(cb));
      return;
    }
    MessageLoop::Current()->PostTask(
        FROM_HERE, [this, cb = std::move(cb)]() mutable { cb(attach_err_, attach_reply_); });
  }

  void Modules(const debug_ipc::ModulesRequest& request,
               fit::callback<void(const Err&, debug_ipc::ModulesReply)> cb) override {
    modules_request_koids_.push_back(request.process_koid);
    MessageLoop::Current()->PostTask(FROM_HERE, [cb = std::move(cb)] mutable { cb(Err(), {}); });
  }

  void Threads(const debug_ipc::ThreadsRequest& request,
               fit::callback<void(const Err&, debug_ipc::ThreadsReply)> cb) override {
    MessageLoop::Current()->PostTask(FROM_HERE, [cb = std::move(cb)] mutable { cb(Err(), {}); });
  }

  void Resume(const debug_ipc::ResumeRequest& request,
              fit::callback<void(const Err&, debug_ipc::ResumeReply)> cb) override {
    resume_call_count_++;
    MessageLoop::Current()->PostTask(FROM_HERE, [cb = std::move(cb)] mutable { cb(Err(), {}); });
  }

  void Detach(const debug_ipc::DetachRequest& request,
              fit::callback<void(const Err&, debug_ipc::DetachReply)> cb) override {
    MessageLoop::Current()->PostTask(FROM_HERE, [cb = std::move(cb)]() mutable {
      // For now, always report success.
      cb(Err(), debug_ipc::DetachReply());
    });
  }

 private:
  // These two variables are returned from Launch().
  Err launch_err_;
  debug_ipc::RunBinaryReply launch_reply_;

  // These two variables are returned from Attach().
  Err attach_err_;
  debug_ipc::AttachReply attach_reply_;
  bool defer_attach_reply_ = false;
  std::deque<fit::callback<void(const Err&, debug_ipc::AttachReply)>> deferred_attach_cbs_;
  std::vector<debug_ipc::AttachRequest> attach_requests_;
  std::vector<uint64_t> modules_request_koids_;
  int resume_call_count_ = 0;
};

class TargetImplTest : public TestWithLoop {
 public:
  TargetImplTest() {
    sink_ = new TargetSink;
    session_ = std::make_unique<Session>(std::unique_ptr<RemoteAPI>(sink_), debug::Arch::kX64,
                                         debug::Platform::kFuchsia, 4096);
  }
  ~TargetImplTest() { session_.reset(); }

  debug::TestStreamBuffer& stream() { return stream_; }
  TargetSink& sink() { return *sink_; }
  Session& session() { return *session_; }

  TargetImpl* DispatchMinimalProcess(uint64_t koid, const std::string& name) {
    debug_ipc::NotifyProcessStarting notify;
    notify.type = debug_ipc::NotifyProcessStarting::Type::kAttach;
    notify.koid = koid;
    notify.name = name;
    notify.attach_config = {
        .priority = debug_ipc::AttachConfig::Priority::kMinimal,
        .target = debug_ipc::TaskType::kJob,
    };
    session().DispatchNotifyProcessStarting(notify);
    Process* proc = session().system().ProcessFromKoid(koid);
    EXPECT_NE(proc, nullptr);
    return proc ? static_cast<TargetImpl*>(proc->GetTarget()) : nullptr;
  }

  struct AttachResult {
    bool called = false;
    Err err;
  };

  static debug_ipc::AttachConfig ProcessAttachConfig(
      debug_ipc::AttachConfig::Priority priority = debug_ipc::AttachConfig::Priority::kStrong) {
    return {.priority = priority, .target = debug_ipc::TaskType::kProcess};
  }

  Err AttachSync(TargetImpl* target, uint64_t koid,
                 const debug_ipc::AttachConfig& config = ProcessAttachConfig()) {
    Err out_err;
    target->Attach(koid, config, [&out_err](const fxl::WeakPtr<Target>&, const Err& err, uint64_t) {
      out_err = err;
      MessageLoop::Current()->QuitNow();
    });
    loop().Run();
    return out_err;
  }

  static void StartAttach(TargetImpl* target, uint64_t koid, AttachResult* result,
                          const debug_ipc::AttachConfig& config = ProcessAttachConfig()) {
    target->Attach(koid, config, [result](const fxl::WeakPtr<Target>&, const Err& err, uint64_t) {
      result->called = true;
      result->err = err;
    });
  }

  TargetImpl* AssignPreviousConnectedProcess(
      uint64_t koid, const std::string& name, debug_ipc::AttachConfig::Priority priority,
      debug_ipc::ThreadRecord::State thread_state = debug_ipc::ThreadRecord::State::kRunning,
      debug_ipc::ThreadRecord::BlockedReason blocked_reason =
          debug_ipc::ThreadRecord::BlockedReason::kNotBlocked) {
    debug_ipc::ProcessRecord record;
    record.process_koid = koid;
    record.process_name = name;
    record.attach_priority = priority;
    record.threads.push_back({
        .id = {.process = koid, .thread = koid + 1},
        .state = thread_state,
        .blocked_reason = blocked_reason,
    });

    TargetImpl* target = session().system().GetTargetImpls()[0];
    target->AssignPreviousConnectedProcess(record);
    return target;
  }

 private:
  debug::TestStreamBuffer stream_;

  TargetSink* sink_;  // Owned by the session_.

  std::unique_ptr<Session> session_;
};

// Tests that the process state is updated when trying to launch with no
// connection to the remote system.
TEST_F(TargetImplTest, LaunchNoConnection) {
  auto target_impls = session().system().GetTargetImpls();
  ASSERT_EQ(1u, target_impls.size());
  TargetImpl* target = target_impls[0];

  Err expected_err(ErrType::kNoConnection, "No connection.");
  sink().set_launch_err(expected_err);

  Err out_err;
  target->SetArgs(std::vector<std::string>({"foo_test", "--arg"}));
  target->Launch([&out_err](fxl::WeakPtr<Target> target, const Err& err, uint64_t timestamp) {
    out_err = err;
    MessageLoop::Current()->QuitNow();
  });

  // Should be in the process of launching.
  EXPECT_EQ(Target::State::kStarting, target->GetState());

  loop().Run();

  // Expect the launch to have failed and be in a non-running state.
  EXPECT_EQ(expected_err, out_err);
  EXPECT_EQ(Target::State::kNone, target->GetState());
}

// Tests a successful launch and kill.
TEST_F(TargetImplTest, LaunchKill) {
  auto target_impls = session().system().GetTargetImpls();
  ASSERT_EQ(1u, target_impls.size());
  TargetImpl* target = target_impls[0];

  // Specify a successful reply.
  const uint64_t kKoid = 1234;
  sink().set_launch_err(Err());
  debug_ipc::RunBinaryReply requested_reply;
  requested_reply.process_id = kKoid;
  requested_reply.process_name = "my name";
  sink().set_launch_reply(requested_reply);

  Err out_err;
  target->SetArgs(std::vector<std::string>({"foo_test", "--arg"}));
  target->Launch([&out_err](fxl::WeakPtr<Target> target, const Err& err, uint64_t timestamp) {
    out_err = err;
    MessageLoop::Current()->QuitNow();
  });

  // Should be in the process of launching.
  EXPECT_EQ(Target::State::kStarting, target->GetState());

  // Try to launch another one in the pending state.
  Err second_launch_err;
  target->Launch(
      [&second_launch_err](fxl::WeakPtr<Target> target, const Err& err, uint64_t timestamp) {
        second_launch_err = err;
        MessageLoop::Current()->QuitNow();
      });

  // We should have two tasks posted the first pending attach and the second pending launch (that we
  // expect to fail). They will both quit so the loop need to be run twice.
  loop().Run();
  loop().Run();

  // Expect good launch, it should have made a process.
  EXPECT_FALSE(out_err.has_error());
  EXPECT_EQ(Target::State::kRunning, target->GetState());
  ASSERT_TRUE(target->GetProcess());
  EXPECT_EQ(kKoid, target->GetProcess()->GetKoid());

  // The second launch should have failed.
  EXPECT_TRUE(second_launch_err.has_error());

  // Should not be able to launch another one. It should error out before trying to send IPC.
  target->Launch([&out_err](fxl::WeakPtr<Target> target, const Err& err, uint64_t timestamp) {
    out_err = err;
    MessageLoop::Current()->QuitNow();
  });

  loop().Run();
  EXPECT_TRUE(out_err.has_error());

  // Should not be able to attach.
  target->Attach(1234, debug_ipc::AttachConfig(),
                 [&out_err](fxl::WeakPtr<Target> target, const Err& err, uint64_t timestamp) {
                   out_err = err;
                   MessageLoop::Current()->QuitNow();
                 });

  loop().Run();
  EXPECT_TRUE(out_err.has_error());

  // Kill the process.
  target->Kill([&out_err](fxl::WeakPtr<Target> target, const Err& err) {
    out_err = err;
    MessageLoop::Current()->QuitNow();
  });
  loop().Run();

  // Should have succeeded.
  EXPECT_FALSE(out_err.has_error());
  EXPECT_EQ(Target::State::kNone, target->GetState());
}

// Tests a successful attach and detach.
TEST_F(TargetImplTest, AttachDetach) {
  auto target_impls = session().system().GetTargetImpls();
  ASSERT_EQ(1u, target_impls.size());
  TargetImpl* target = target_impls[0];

  // Specify a successful reply.
  const uint64_t kKoid = 1234;
  sink().set_attach_err(Err());

  Err out_err;
  target->Attach(kKoid, debug_ipc::AttachConfig(),
                 [&out_err](fxl::WeakPtr<Target> target, const Err& err, uint64_t timestamp) {
                   out_err = err;
                   MessageLoop::Current()->QuitNow();
                 });

  // Should be in the process of launching.
  EXPECT_EQ(Target::State::kAttaching, target->GetState());

  // Try to launch another one in the pending state.
  Err second_launch_err;
  target->Launch(
      [&second_launch_err](fxl::WeakPtr<Target> target, const Err& err, uint64_t timestamp) {
        second_launch_err = err;
        MessageLoop::Current()->QuitNow();
      });

  // We should have two tasks posted the first pending attach and the second pending launch (that we
  // expect to fail). They will both quit so the loop need to be run twice.
  loop().Run();
  loop().Run();

  // Expect good attach, it should have made a process.
  EXPECT_FALSE(out_err.has_error());
  EXPECT_EQ(Target::State::kRunning, target->GetState());
  ASSERT_TRUE(target->GetProcess());
  EXPECT_EQ(kKoid, target->GetProcess()->GetKoid());

  // The second we launch should have failed.
  EXPECT_TRUE(second_launch_err.has_error());

  // Detach.
  target->Detach([&out_err](fxl::WeakPtr<Target> target, const Err& err) {
    out_err = err;
    MessageLoop::Current()->QuitNow();
  });
  loop().Run();

  // Should be in a non-running state.
  EXPECT_EQ(Target::State::kNone, target->GetState());
}

TEST_F(TargetImplTest, AssignPreviousConnectedProcessOrder) {
  // An observer that requires the process to be created before any threads are created.
  class EnforcedOrderObserver : public ProcessObserver, public ThreadObserver {
   public:
    void DidCreateProcess(Process* process, uint64_t timestamp) override {
      process_created = true;
      last_process = process;
    }
    void DidCreateThread(Thread* thread) override {
      // This is the core requirement: Process should be created before threads.
      EXPECT_TRUE(process_created);
      EXPECT_EQ(last_process, thread->GetProcess());
      thread_created = true;
      last_thread_koid = thread->GetKoid();
    }

    bool process_created = false;
    bool thread_created = false;
    Process* last_process = nullptr;
    uint64_t last_thread_koid = 0;
  };

  EnforcedOrderObserver observer;
  session().process_observers().AddObserver(&observer);
  session().thread_observers().AddObserver(&observer);

  constexpr uint64_t kProcessKoid = 1234;
  constexpr uint64_t kThreadKoid = 5678;

  debug_ipc::ProcessRecord record;
  record.process_koid = kProcessKoid;
  record.process_name = "process";
  record.threads.resize(1);
  record.threads[0].id = {.process = kProcessKoid, .thread = kThreadKoid};

  TargetImpl* target = session().system().GetTargetImpls()[0];
  target->AssignPreviousConnectedProcess(record);

  EXPECT_TRUE(observer.process_created);
  EXPECT_TRUE(observer.thread_created);

  EXPECT_EQ(target->GetProcess(), observer.last_process);
  EXPECT_EQ(kThreadKoid, observer.last_thread_koid);

  session().process_observers().RemoveObserver(&observer);
  session().thread_observers().RemoveObserver(&observer);
}

TEST_F(TargetImplTest, UpgradeMinimalAttach) {
  constexpr uint64_t kKoid = 4321;
  constexpr uint64_t kThreadKoid = 9876;

  class CountingProcessObserver : public ProcessObserver {
   public:
    void DidCreateProcess(Process*, uint64_t) override { count++; }
    int count = 0;
  };

  // Strong upgrade on a running process updates priority without re-firing DidCreateProcess.
  {
    TargetImpl* target = DispatchMinimalProcess(kKoid, "minimal-proc");
    ASSERT_NE(target, nullptr);
    ASSERT_EQ(target->GetProcess()->attach_priority(), debug_ipc::AttachConfig::Priority::kMinimal);

    CountingProcessObserver observer;
    session().process_observers().AddObserver(&observer);

    Err out_err = AttachSync(target, kKoid);

    EXPECT_FALSE(out_err.has_error()) << out_err.msg();
    EXPECT_EQ(observer.count, 0);
    EXPECT_EQ(target->GetState(), Target::State::kRunning);
    EXPECT_EQ(target->GetProcess()->attach_priority(), debug_ipc::AttachConfig::Priority::kStrong);
    EXPECT_EQ(sink().modules_call_count(), 0);
    EXPECT_EQ(sink().resume_call_count(), 0);

    // Already-attached kStrong process rejects a subsequent attach without sending an RPC.
    const size_t prior_requests = sink().attach_requests().size();
    Err dup_err = AttachSync(target, kKoid);
    EXPECT_TRUE(dup_err.has_error());
    EXPECT_EQ(sink().attach_requests().size(), prior_requests);

    session().process_observers().RemoveObserver(&observer);
    target->ImplicitlyDetach();
  }

  // Weak upgrade updates priority to kWeak and rejects subsequent attach.
  {
    TargetImpl* target = DispatchMinimalProcess(kKoid + 1, "minimal-weak");
    ASSERT_NE(target, nullptr);

    Err out_err = AttachSync(target, kKoid + 1,
                             ProcessAttachConfig(debug_ipc::AttachConfig::Priority::kWeak));

    EXPECT_FALSE(out_err.has_error()) << out_err.msg();
    EXPECT_EQ(target->GetProcess()->attach_priority(), debug_ipc::AttachConfig::Priority::kWeak);
    target->ImplicitlyDetach();
  }

  // Stopped-thread strong upgrade loads NotifyModules{should_resume = false} without Resume or
  // client GetModules.
  {
    TargetImpl* target = DispatchMinimalProcess(kKoid + 2, "minimal-stopped");
    ASSERT_NE(target, nullptr);

    debug_ipc::NotifyThreadStarting thread_start;
    thread_start.record.id = {.process = kKoid + 2, .thread = kThreadKoid};
    thread_start.record.state = debug_ipc::ThreadRecord::State::kRunning;
    session().DispatchNotifyThreadStarting(thread_start);

    debug_ipc::NotifyException exc;
    exc.type = debug_ipc::ExceptionType::kPageFault;
    exc.job_only = true;
    exc.thread.id = {.process = kKoid + 2, .thread = kThreadKoid};
    exc.thread.state = debug_ipc::ThreadRecord::State::kBlocked;
    exc.thread.blocked_reason = debug_ipc::ThreadRecord::BlockedReason::kException;
    session().DispatchNotifyException(exc);

    Err out_err = AttachSync(target, kKoid + 2);

    EXPECT_FALSE(out_err.has_error()) << out_err.msg();
    debug_ipc::NotifyModules notify_modules;
    notify_modules.process_koid = kKoid + 2;
    notify_modules.should_resume = false;
    notify_modules.modules.push_back({.name = "app", .base = 0x1000, .build_id = "app-build-id"});
    session().DispatchNotifyModules(notify_modules);

    loop().RunUntilNoTasks();
    EXPECT_TRUE(target->GetProcess()->HasLoadedSymbols());
    EXPECT_EQ(sink().modules_call_count(), 0);
    EXPECT_EQ(sink().resume_call_count(), 0);
    target->ImplicitlyDetach();
  }

  // Backend failure leaves process intact at kMinimal.
  {
    TargetImpl* target = DispatchMinimalProcess(kKoid + 3, "minimal-fail");
    ASSERT_NE(target, nullptr);

    debug_ipc::AttachReply fail_reply;
    fail_reply.status = debug::Status(debug::Status::kAlreadyExists, "already claimed");
    sink().set_attach_reply(fail_reply);

    Err out_err = AttachSync(target, kKoid + 3);

    EXPECT_EQ(out_err.type(), ErrType::kAlreadyExists);
    EXPECT_EQ(out_err.msg(),
              "Process " + std::to_string(kKoid + 3) + " is already being debugged.");
    EXPECT_EQ(target->GetState(), Target::State::kRunning);
    EXPECT_EQ(target->GetProcess()->attach_priority(), debug_ipc::AttachConfig::Priority::kMinimal);
    sink().set_attach_reply(debug_ipc::AttachReply());
    target->ImplicitlyDetach();
  }

  // Concurrent upgrade is rejected while an upgrade RPC is in flight.
  {
    TargetImpl* target = DispatchMinimalProcess(kKoid + 4, "minimal-concurrent");
    ASSERT_NE(target, nullptr);
    sink().set_defer_attach_reply(true);

    AttachResult first;
    StartAttach(target, kKoid + 4, &first);

    AttachResult second;
    StartAttach(target, kKoid + 4, &second);

    loop().RunUntilNoTasks();
    EXPECT_FALSE(first.called);
    EXPECT_TRUE(second.called);
    EXPECT_TRUE(second.err.has_error());

    sink().CompleteDeferredAttachReply();
    EXPECT_TRUE(first.called);
    EXPECT_FALSE(first.err.has_error()) << first.err.msg();
    EXPECT_EQ(target->GetProcess()->attach_priority(), debug_ipc::AttachConfig::Priority::kStrong);
    sink().set_defer_attach_reply(false);
    target->ImplicitlyDetach();
  }

  // Process exiting mid-upgrade does not crash and reports an error.
  {
    TargetImpl* target = DispatchMinimalProcess(kKoid + 5, "minimal-exit-race");
    ASSERT_NE(target, nullptr);
    sink().set_defer_attach_reply(true);

    AttachResult result;
    StartAttach(target, kKoid + 5, &result);

    target->OnProcessExiting(0, 0);
    EXPECT_EQ(target->GetState(), Target::State::kNone);
    EXPECT_EQ(target->GetProcess(), nullptr);

    sink().CompleteDeferredAttachReply();
    EXPECT_TRUE(result.called);
    EXPECT_TRUE(result.err.has_error());
    EXPECT_EQ(target->GetState(), Target::State::kNone);
    EXPECT_EQ(target->GetProcess(), nullptr);
    sink().set_defer_attach_reply(false);
  }
}

TEST_F(TargetImplTest, StaleUpgradeAttachReplyDoesNotClobberReusedTarget) {
  constexpr uint64_t kOldKoid = 5100;
  constexpr uint64_t kNewKoid = 5101;

  TargetImpl* target = DispatchMinimalProcess(kOldKoid, "minimal-old");
  ASSERT_NE(target, nullptr);
  sink().set_defer_attach_reply(true);

  AttachResult stale;
  StartAttach(target, kOldKoid, &stale);

  target->OnProcessExiting(0, 0);
  ASSERT_EQ(target->GetState(), Target::State::kNone);

  TargetImpl* reused_target = DispatchMinimalProcess(kNewKoid, "minimal-new");
  ASSERT_EQ(reused_target, target);

  AttachResult active;
  StartAttach(target, kNewKoid, &active);

  // Deliver the stale reply for kOldKoid; it must fail without clearing the active upgrade.
  sink().CompleteDeferredAttachReply();
  EXPECT_TRUE(stale.called);
  EXPECT_TRUE(stale.err.has_error());
  EXPECT_EQ(target->GetState(), Target::State::kRunning);
  ASSERT_NE(target->GetProcess(), nullptr);
  EXPECT_EQ(target->GetProcess()->GetKoid(), kNewKoid);
  EXPECT_EQ(target->GetProcess()->attach_priority(), debug_ipc::AttachConfig::Priority::kMinimal);
  EXPECT_FALSE(active.called);

  // Verify the active upgrade on kNewKoid is still tracked and rejects a concurrent attach.
  const size_t prior_requests = sink().attach_requests().size();
  AttachResult dup;
  StartAttach(target, kNewKoid, &dup);
  loop().RunUntilNoTasks();
  EXPECT_TRUE(dup.called);
  EXPECT_TRUE(dup.err.has_error());
  EXPECT_EQ(sink().attach_requests().size(), prior_requests);

  // Complete the active upgrade for kNewKoid.
  sink().CompleteDeferredAttachReply();
  EXPECT_TRUE(active.called);
  EXPECT_FALSE(active.err.has_error()) << active.err.msg();
  EXPECT_EQ(target->GetProcess()->attach_priority(), debug_ipc::AttachConfig::Priority::kStrong);
  sink().set_defer_attach_reply(false);
  target->ImplicitlyDetach();
}

TEST_F(TargetImplTest, HandleExceptionUpdatesOtherAffectedThreadsOnMinimalProcess) {
  constexpr uint64_t kOtherKoid = 6100;
  constexpr uint64_t kOtherThreadKoid = 6101;
  constexpr uint64_t kMinKoid = 6200;
  constexpr uint64_t kMinThreadKoid = 6201;

  // Set up an attached process with loaded symbols that will hit a Stop::kAll breakpoint.
  TargetImpl* other_target = session().system().GetTargetImpls()[0];
  other_target->CreateProcessForTesting(kOtherKoid, "other-proc");
  ASSERT_NE(other_target->GetProcess(), nullptr);
  other_target->GetProcess()->GetSymbols()->SetModules(
      {debug_ipc::Module{.name = "other", .base = 0x1000, .build_id = "other-build-id"}}, false);

  debug_ipc::NotifyThreadStarting other_thread_start;
  other_thread_start.record.id = {.process = kOtherKoid, .thread = kOtherThreadKoid};
  other_thread_start.record.state = debug_ipc::ThreadRecord::State::kRunning;
  session().DispatchNotifyThreadStarting(other_thread_start);

  // Set up a minimally tracked process with a running thread.
  TargetImpl* min_target = DispatchMinimalProcess(kMinKoid, "minimal-stop-all");
  ASSERT_NE(min_target, nullptr);
  ASSERT_NE(min_target->GetProcess(), nullptr);

  debug_ipc::NotifyThreadStarting min_thread_start;
  min_thread_start.record.id = {.process = kMinKoid, .thread = kMinThreadKoid};
  min_thread_start.record.state = debug_ipc::ThreadRecord::State::kRunning;
  session().DispatchNotifyThreadStarting(min_thread_start);

  Thread* min_thread = min_target->GetProcess()->GetThreadFromKoid(kMinThreadKoid);
  ASSERT_NE(min_thread, nullptr);
  EXPECT_FALSE(min_thread->CurrentStopSupportsFrames());

  // Deliver a Stop::kAll exception on the other process that suspends the minimal process thread.
  debug_ipc::NotifyException exc;
  exc.type = debug_ipc::ExceptionType::kSoftwareBreakpoint;
  exc.thread.id = {.process = kOtherKoid, .thread = kOtherThreadKoid};
  exc.thread.state = debug_ipc::ThreadRecord::State::kBlocked;
  exc.thread.blocked_reason = debug_ipc::ThreadRecord::BlockedReason::kException;
  debug_ipc::ThreadRecord affected;
  affected.id = {.process = kMinKoid, .thread = kMinThreadKoid};
  affected.state = debug_ipc::ThreadRecord::State::kSuspended;
  affected.blocked_reason = debug_ipc::ThreadRecord::BlockedReason::kNotBlocked;
  exc.other_affected_threads.push_back(affected);
  session().DispatchNotifyException(exc);

  EXPECT_EQ(min_thread->GetState(), debug_ipc::ThreadRecord::State::kSuspended);
  EXPECT_TRUE(min_thread->CurrentStopSupportsFrames());

  min_target->ImplicitlyDetach();
  other_target->ImplicitlyDetach();
}

TEST_F(TargetImplTest, AssignPreviousConnectedProcessAttachPriority) {
  // Running kMinimal skips GetModules and allows upgrading in place.
  {
    constexpr uint64_t kMinimalKoid = 7100;
    TargetImpl* target = AssignPreviousConnectedProcess(
        kMinimalKoid, "reconnected-minimal", debug_ipc::AttachConfig::Priority::kMinimal);
    ASSERT_NE(target->GetProcess(), nullptr);
    EXPECT_EQ(target->GetProcess()->attach_priority(), debug_ipc::AttachConfig::Priority::kMinimal);
    EXPECT_EQ(sink().modules_call_count(), 0);
    EXPECT_TRUE(target->GetProcess()->CanUpgradeAttach(ProcessAttachConfig()));

    Err out_err = AttachSync(target, kMinimalKoid);

    EXPECT_FALSE(out_err.has_error()) << out_err.msg();
    EXPECT_EQ(target->GetProcess()->attach_priority(), debug_ipc::AttachConfig::Priority::kStrong);
    target->ImplicitlyDetach();
  }

  // Running kWeak skips GetModules.
  {
    constexpr uint64_t kWeakKoid = 7200;
    TargetImpl* target = AssignPreviousConnectedProcess(kWeakKoid, "reconnected-weak",
                                                        debug_ipc::AttachConfig::Priority::kWeak);
    ASSERT_NE(target->GetProcess(), nullptr);
    EXPECT_EQ(target->GetProcess()->attach_priority(), debug_ipc::AttachConfig::Priority::kWeak);
    EXPECT_EQ(sink().modules_call_count(), 0);
    target->ImplicitlyDetach();
  }

  // kStrong loads modules even when threads are running.
  {
    constexpr uint64_t kStrongKoid = 7300;
    TargetImpl* target = AssignPreviousConnectedProcess(kStrongKoid, "reconnected-strong",
                                                        debug_ipc::AttachConfig::Priority::kStrong);
    ASSERT_NE(target->GetProcess(), nullptr);
    EXPECT_EQ(target->GetProcess()->attach_priority(), debug_ipc::AttachConfig::Priority::kStrong);
    EXPECT_EQ(sink().modules_request_koids(), std::vector<uint64_t>{kStrongKoid});
    target->ImplicitlyDetach();
  }

  // Stopped kMinimal loads modules without promoting attach_priority.
  {
    constexpr uint64_t kStoppedMinimalKoid = 7400;
    TargetImpl* target = AssignPreviousConnectedProcess(
        kStoppedMinimalKoid, "reconnected-stopped-minimal",
        debug_ipc::AttachConfig::Priority::kMinimal, debug_ipc::ThreadRecord::State::kBlocked,
        debug_ipc::ThreadRecord::BlockedReason::kException);
    ASSERT_NE(target->GetProcess(), nullptr);
    EXPECT_EQ(target->GetProcess()->attach_priority(), debug_ipc::AttachConfig::Priority::kMinimal);
    EXPECT_EQ(sink().modules_request_koids(), (std::vector<uint64_t>{7300, kStoppedMinimalKoid}));
    target->ImplicitlyDetach();
  }
}

}  // namespace

}  // namespace zxdb
