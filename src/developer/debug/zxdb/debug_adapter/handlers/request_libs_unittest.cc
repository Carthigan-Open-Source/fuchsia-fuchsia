// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/handlers/request_libs.h"

#include <cstdint>
#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/developer/debug/ipc/protocol.h"
#include "src/developer/debug/shared/message_loop.h"
#include "src/developer/debug/zxdb/client/mock_remote_api.h"
#include "src/developer/debug/zxdb/client/process_observer.h"
#include "src/developer/debug/zxdb/debug_adapter/context_test.h"
#include "src/developer/debug/zxdb/symbols/mock_module_symbols.h"

namespace zxdb {

namespace {

class LibsMockRemoteAPI : public MockRemoteAPI {
 public:
  void set_modules_reply(debug_ipc::ModulesReply reply) { modules_reply_ = std::move(reply); }
  void set_modules_error(const Err& err) { modules_error_ = err; }
  void set_defer_reply(bool defer) { defer_reply_ = defer; }

  void CompleteDeferredReply() {
    if (deferred_cb_) {
      auto cb = std::move(deferred_cb_);
      cb(modules_error_, modules_reply_);
    }
  }

  const std::optional<debug_ipc::ModulesRequest>& last_modules_request() const {
    return last_modules_request_;
  }

  void Modules(const debug_ipc::ModulesRequest& request,
               fit::callback<void(const Err&, debug_ipc::ModulesReply)> cb) override {
    last_modules_request_ = request;
    if (defer_reply_) {
      deferred_cb_ = std::move(cb);
      return;
    }
    debug::MessageLoop::Current()->PostTask(
        FROM_HERE, [cb = std::move(cb), err = modules_error_, reply = modules_reply_] mutable {
          cb(err, std::move(reply));
        });
  }

 private:
  debug_ipc::ModulesReply modules_reply_;
  Err modules_error_;
  std::optional<debug_ipc::ModulesRequest> last_modules_request_;
  bool defer_reply_ = false;
  fit::callback<void(const Err&, debug_ipc::ModulesReply)> deferred_cb_;
};

class UnloadTrackingObserver : public ProcessObserver {
 public:
  void WillUnloadModuleSymbols(Process* process, LoadedModuleSymbols* module) override {
    unload_count_++;
  }

  int unload_count() const { return unload_count_; }

 private:
  int unload_count_ = 0;
};

class RequestLibsTest : public DebugAdapterContextTest {
 public:
  LibsMockRemoteAPI* libs_remote_api() const { return libs_remote_api_; }

 protected:
  std::unique_ptr<RemoteAPI> GetRemoteAPIImpl() override {
    auto remote_api = std::make_unique<LibsMockRemoteAPI>();
    libs_remote_api_ = remote_api.get();
    return remote_api;
  }

 private:
  LibsMockRemoteAPI* libs_remote_api_ = nullptr;
};

TEST_F(RequestLibsTest, GetModulesSortedByLoadAddress) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunPendingClientCalls();

  debug_ipc::ModulesReply reply;
  reply.modules = {
      {.name = "libfoo.so", .base = 0x3000, .build_id = "build_foo"},
      {.name = "main_bin", .base = 0x1000, .build_id = "build_main"},
      {.name = "libc.so", .base = 0x2000, .build_id = "build_libc"},
  };
  libs_remote_api()->set_modules_reply(std::move(reply));

  dap::ZxdbLibsRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  ASSERT_TRUE(libs_remote_api()->last_modules_request().has_value());
  EXPECT_EQ(libs_remote_api()->last_modules_request()->process_koid, kProcessKoid);

  ASSERT_EQ(got.response.modules.size(), 3u);
  EXPECT_EQ(got.response.modules[0].loadAddress, 0x1000);
  EXPECT_EQ(got.response.modules[0].name, "main_bin");
  EXPECT_EQ(got.response.modules[0].buildId, "build_main");

  EXPECT_EQ(got.response.modules[1].loadAddress, 0x2000);
  EXPECT_EQ(got.response.modules[1].name, "libc.so");
  EXPECT_EQ(got.response.modules[1].buildId, "build_libc");

  EXPECT_EQ(got.response.modules[2].loadAddress, 0x3000);
  EXPECT_EQ(got.response.modules[2].name, "libfoo.so");
  EXPECT_EQ(got.response.modules[2].buildId, "build_foo");
}

TEST_F(RequestLibsTest, GetModulesEmpty) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunPendingClientCalls();

  dap::ZxdbLibsRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  EXPECT_TRUE(got.response.modules.empty());
}

TEST_F(RequestLibsTest, ReloadSymbolsFlag) {
  InitializeDebugging();
  Process* process = InjectProcess(kProcessKoid);
  InjectMockModule(process, 0x1000, "mock_build_id", true);
  RunPendingClientCalls();

  // Match the injected mock module so SetModules only unloads on reload.
  debug_ipc::ModulesReply reply;
  reply.modules = {
      {.name = "mock_module", .base = 0x1000, .build_id = "mock_build_id"},
  };
  libs_remote_api()->set_modules_reply(std::move(reply));

  UnloadTrackingObserver observer;
  session().process_observers().AddObserver(&observer);

  // Omitted reload flag defaults to false and must not unload symbols.
  {
    dap::ZxdbLibsRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    auto response = client().send(req);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    EXPECT_FALSE(got.error);
    EXPECT_EQ(observer.unload_count(), 0);
  }

  {
    dap::ZxdbLibsRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.reload = false;
    auto response = client().send(req);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    EXPECT_FALSE(got.error);
    EXPECT_EQ(observer.unload_count(), 0);
  }

  {
    dap::ZxdbLibsRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.reload = true;
    auto response = client().send(req);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    EXPECT_FALSE(got.error);
    EXPECT_EQ(observer.unload_count(), 1);
  }

  session().process_observers().RemoveObserver(&observer);
}

TEST_F(RequestLibsTest, BackendError) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunPendingClientCalls();

  libs_remote_api()->set_modules_error(Err("Failed to read modules"));

  dap::ZxdbLibsRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_TRUE(got.error);
  EXPECT_EQ(got.error.message, "Failed to read modules");
}

TEST_F(RequestLibsTest, ProcessNotFound) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunPendingClientCalls();

  dap::ZxdbLibsRequest req;
  req.processId = 9999999;
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_TRUE(got.error);
  EXPECT_EQ(got.error.message, "Process not found");
}

TEST_F(RequestLibsTest, ProcessExitsWhileRequestInFlight) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunPendingClientCalls();

  debug_ipc::ModulesReply reply;
  reply.modules = {
      {.name = "main_bin", .base = 0x1000, .build_id = "build_main"},
  };
  libs_remote_api()->set_modules_reply(std::move(reply));
  libs_remote_api()->set_defer_reply(true);

  dap::ZxdbLibsRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();

  debug_ipc::NotifyProcessExiting exit_notify;
  exit_notify.process_koid = kProcessKoid;
  exit_notify.return_code = 0;
  session().DispatchNotifyProcessExiting(exit_notify);

  libs_remote_api()->CompleteDeferredReply();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_TRUE(got.error);
  EXPECT_EQ(got.error.message, "Process not found");
}

TEST_F(RequestLibsTest, InvalidProcessId) {
  InitializeDebugging();

  {
    dap::ZxdbLibsRequest req;
    req.processId = 0;
    auto response = client().send(req);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Process ID must be positive");
  }

  {
    dap::ZxdbLibsRequest req;
    req.processId = -10;
    auto response = client().send(req);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Process ID must be positive");
  }
}

}  // namespace

}  // namespace zxdb
