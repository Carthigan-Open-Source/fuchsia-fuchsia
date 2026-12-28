// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/handlers/request_handles.h"

#include <zircon/types.h>

#include <cstdint>
#include <cstring>
#include <memory>
#include <string>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/developer/debug/ipc/protocol.h"
#include "src/developer/debug/ipc/records.h"
#include "src/developer/debug/shared/message_loop.h"
#include "src/developer/debug/zxdb/client/mock_remote_api.h"
#include "src/developer/debug/zxdb/debug_adapter/context_test.h"

namespace zxdb {

namespace {

class HandlesMockRemoteAPI : public MockRemoteAPI {
 public:
  void set_handles_reply(debug_ipc::LoadInfoHandleTableReply reply) {
    handles_reply_ = std::move(reply);
  }

  void set_handles_err(const Err& err) { handles_err_ = err; }

  void set_defer_reply(bool defer) { defer_reply_ = defer; }

  void CompleteDeferredReply() {
    if (deferred_cb_) {
      auto cb = std::move(deferred_cb_);
      cb(handles_err_, handles_reply_);
    }
  }

  const debug_ipc::LoadInfoHandleTableRequest& last_request() const { return last_request_; }

  void LoadInfoHandleTable(
      const debug_ipc::LoadInfoHandleTableRequest& request,
      fit::callback<void(const Err&, debug_ipc::LoadInfoHandleTableReply)> cb) override {
    last_request_ = request;
    if (defer_reply_) {
      deferred_cb_ = std::move(cb);
      return;
    }
    debug::MessageLoop::Current()->PostTask(
        FROM_HERE, [cb = std::move(cb), err = handles_err_, reply = handles_reply_] mutable {
          cb(err, std::move(reply));
        });
  }

 private:
  debug_ipc::LoadInfoHandleTableRequest last_request_;
  debug_ipc::LoadInfoHandleTableReply handles_reply_;
  Err handles_err_;
  bool defer_reply_ = false;
  fit::callback<void(const Err&, debug_ipc::LoadInfoHandleTableReply)> deferred_cb_;
};

class RequestHandlesTest : public DebugAdapterContextTest {
 public:
  HandlesMockRemoteAPI* handles_remote_api() const { return handles_remote_api_; }

 protected:
  std::unique_ptr<RemoteAPI> GetRemoteAPIImpl() override {
    auto remote_api = std::make_unique<HandlesMockRemoteAPI>();
    handles_remote_api_ = remote_api.get();
    return remote_api;
  }

 private:
  HandlesMockRemoteAPI* handles_remote_api_ = nullptr;
};

debug_ipc::LoadInfoHandleTableReply MakeSampleHandleTableReply() {
  debug_ipc::LoadInfoHandleTableReply reply;

  debug_ipc::InfoHandle thread_handle;
  thread_handle.type = ZX_OBJ_TYPE_THREAD;
  thread_handle.handle_value = 1234;
  thread_handle.rights = 3;  // ZX_RIGHT_DUPLICATE | ZX_RIGHT_TRANSFER
  thread_handle.koid = 7890;
  thread_handle.related_koid = 1111;
  thread_handle.peer_owner_koid = 2222;
  reply.handles.push_back(thread_handle);

  debug_ipc::InfoHandle vmo_handle;
  vmo_handle.type = ZX_OBJ_TYPE_VMO;
  vmo_handle.handle_value = 0;  // Mapped VMO without an open handle.
  vmo_handle.rights = 0;
  vmo_handle.koid = 9999;
  constexpr char kVmoName[] = "test_vmo";
  memcpy(vmo_handle.ext.vmo.name, kVmoName, sizeof(kVmoName));
  vmo_handle.ext.vmo.size_bytes = 262144;
  vmo_handle.ext.vmo.parent_koid = 8888;
  vmo_handle.ext.vmo.num_children = 1;
  vmo_handle.ext.vmo.num_mappings = 2;
  vmo_handle.ext.vmo.share_count = 3;
  vmo_handle.ext.vmo.flags = 3;  // ZX_INFO_VMO_TYPE_PAGED | ZX_INFO_VMO_RESIZABLE
  vmo_handle.ext.vmo.committed_bytes = 8192;
  vmo_handle.ext.vmo.cache_policy = 0;  // ZX_CACHE_POLICY_CACHED
  vmo_handle.ext.vmo.metadata_bytes = 176;
  vmo_handle.ext.vmo.committed_change_events = 4;
  reply.handles.push_back(vmo_handle);

  debug_ipc::InfoHandle proc_handle;
  proc_handle.type = ZX_OBJ_TYPE_PROCESS;
  proc_handle.handle_value = 1123;
  proc_handle.rights = 1;  // ZX_RIGHT_DUPLICATE
  proc_handle.koid = 7891;
  reply.handles.push_back(proc_handle);

  return reply;
}

TEST_F(RequestHandlesTest, AllHandlesSorted) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunClient();

  handles_remote_api()->set_handles_reply(MakeSampleHandleTableReply());

  dap::ZxdbHandlesRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  EXPECT_EQ(handles_remote_api()->last_request().process_koid, kProcessKoid);
  ASSERT_EQ(got.response.handles.size(), 3u);

  // Sorted by (handle_value, koid): 0 (9999), 1123 (7891), 1234 (7890).
  EXPECT_EQ(got.response.handles[0].handleValue, 0);
  EXPECT_EQ(got.response.handles[0].type, "ZX_OBJ_TYPE_VMO");
  EXPECT_EQ(got.response.handles[0].koid, 9999);
  ASSERT_TRUE(got.response.handles[0].vmo.has_value());
  EXPECT_EQ(got.response.handles[0].vmo->name, "test_vmo");
  EXPECT_EQ(got.response.handles[0].vmo->sizeBytes, 262144);
  EXPECT_EQ(got.response.handles[0].vmo->parentKoid, 8888);
  EXPECT_EQ(got.response.handles[0].vmo->numChildren, 1);
  EXPECT_EQ(got.response.handles[0].vmo->numMappings, 2);
  EXPECT_EQ(got.response.handles[0].vmo->shareCount, 3);
  ASSERT_EQ(got.response.handles[0].vmo->flags.size(), 2u);
  EXPECT_EQ(got.response.handles[0].vmo->flags[0], "ZX_INFO_VMO_TYPE_PAGED");
  EXPECT_EQ(got.response.handles[0].vmo->flags[1], "ZX_INFO_VMO_RESIZABLE");
  EXPECT_EQ(got.response.handles[0].vmo->committedBytes, 8192);
  EXPECT_EQ(got.response.handles[0].vmo->cachePolicy, "ZX_CACHE_POLICY_CACHED");
  EXPECT_EQ(got.response.handles[0].vmo->metadataBytes, 176);
  EXPECT_EQ(got.response.handles[0].vmo->committedChangeEvents, 4);

  EXPECT_EQ(got.response.handles[1].handleValue, 1123);
  EXPECT_EQ(got.response.handles[1].type, "ZX_OBJ_TYPE_PROCESS");
  EXPECT_EQ(got.response.handles[1].koid, 7891);
  ASSERT_EQ(got.response.handles[1].rights.size(), 1u);
  EXPECT_EQ(got.response.handles[1].rights[0], "ZX_RIGHT_DUPLICATE");
  EXPECT_FALSE(got.response.handles[1].vmo.has_value());

  EXPECT_EQ(got.response.handles[2].handleValue, 1234);
  EXPECT_EQ(got.response.handles[2].type, "ZX_OBJ_TYPE_THREAD");
  EXPECT_EQ(got.response.handles[2].koid, 7890);
  EXPECT_EQ(got.response.handles[2].relatedKoid, 1111);
  EXPECT_EQ(got.response.handles[2].peerOwnerKoid, 2222);
  ASSERT_EQ(got.response.handles[2].rights.size(), 2u);
  EXPECT_EQ(got.response.handles[2].rights[0], "ZX_RIGHT_DUPLICATE");
  EXPECT_EQ(got.response.handles[2].rights[1], "ZX_RIGHT_TRANSFER");
  EXPECT_FALSE(got.response.handles[2].vmo.has_value());
}

TEST_F(RequestHandlesTest, FilterByHandleValue) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunClient();

  handles_remote_api()->set_handles_reply(MakeSampleHandleTableReply());

  dap::ZxdbHandlesRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  req.handleValue = 1234;
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  ASSERT_EQ(got.response.handles.size(), 1u);
  EXPECT_EQ(got.response.handles[0].handleValue, 1234);
  EXPECT_EQ(got.response.handles[0].koid, 7890);
}

TEST_F(RequestHandlesTest, FilterByKoid) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunClient();

  handles_remote_api()->set_handles_reply(MakeSampleHandleTableReply());

  dap::ZxdbHandlesRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  req.koid = 9999;
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  ASSERT_EQ(got.response.handles.size(), 1u);
  EXPECT_EQ(got.response.handles[0].handleValue, 0);
  EXPECT_EQ(got.response.handles[0].koid, 9999);
  EXPECT_EQ(got.response.handles[0].type, "ZX_OBJ_TYPE_VMO");
  ASSERT_TRUE(got.response.handles[0].vmo.has_value());
  EXPECT_EQ(got.response.handles[0].vmo->name, "test_vmo");
}

TEST_F(RequestHandlesTest, FilterNoMatchReturnsEmpty) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunClient();

  handles_remote_api()->set_handles_reply(MakeSampleHandleTableReply());

  dap::ZxdbHandlesRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  req.koid = 555555;
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  EXPECT_TRUE(got.response.handles.empty());
}

TEST_F(RequestHandlesTest, EmptyHandleTable) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunClient();

  handles_remote_api()->set_handles_reply(debug_ipc::LoadInfoHandleTableReply{});

  dap::ZxdbHandlesRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  EXPECT_TRUE(got.response.handles.empty());
}

TEST_F(RequestHandlesTest, SortTieBreaksByKoidAndVmoNameEdgeCases) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunClient();

  debug_ipc::LoadInfoHandleTableReply reply;

  // Mapped VMO with higher KOID and full 32-byte non-null-terminated name.
  debug_ipc::InfoHandle vmo_full_name;
  vmo_full_name.type = ZX_OBJ_TYPE_VMO;
  vmo_full_name.handle_value = 0;
  vmo_full_name.koid = 900;
  memset(vmo_full_name.ext.vmo.name, 'a', sizeof(vmo_full_name.ext.vmo.name));
  reply.handles.push_back(vmo_full_name);

  // Mapped VMO with lower KOID and empty name.
  debug_ipc::InfoHandle vmo_empty_name;
  vmo_empty_name.type = ZX_OBJ_TYPE_VMO;
  vmo_empty_name.handle_value = 0;
  vmo_empty_name.koid = 800;
  reply.handles.push_back(vmo_empty_name);

  handles_remote_api()->set_handles_reply(std::move(reply));

  dap::ZxdbHandlesRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  ASSERT_EQ(got.response.handles.size(), 2u);

  EXPECT_EQ(got.response.handles[0].handleValue, 0);
  EXPECT_EQ(got.response.handles[0].koid, 800);
  ASSERT_TRUE(got.response.handles[0].vmo.has_value());
  EXPECT_EQ(got.response.handles[0].vmo->name, "");

  EXPECT_EQ(got.response.handles[1].handleValue, 0);
  EXPECT_EQ(got.response.handles[1].koid, 900);
  ASSERT_TRUE(got.response.handles[1].vmo.has_value());
  EXPECT_EQ(got.response.handles[1].vmo->name,
            std::string(sizeof(vmo_full_name.ext.vmo.name), 'a'));
}

TEST_F(RequestHandlesTest, FilterMultipleMatchesAndOutOfRangeHandleValue) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunClient();

  debug_ipc::LoadInfoHandleTableReply reply;

  debug_ipc::InfoHandle dup_high;
  dup_high.type = ZX_OBJ_TYPE_VMO;
  dup_high.handle_value = 300;
  dup_high.koid = 5000;
  reply.handles.push_back(dup_high);

  debug_ipc::InfoHandle mapped;
  mapped.type = ZX_OBJ_TYPE_VMO;
  mapped.handle_value = 0;
  mapped.koid = 5000;
  reply.handles.push_back(mapped);

  debug_ipc::InfoHandle dup_low;
  dup_low.type = ZX_OBJ_TYPE_VMO;
  dup_low.handle_value = 100;
  dup_low.koid = 5000;
  reply.handles.push_back(dup_low);

  debug_ipc::InfoHandle other;
  other.type = ZX_OBJ_TYPE_CHANNEL;
  other.handle_value = 200;
  other.koid = 6000;
  reply.handles.push_back(other);

  handles_remote_api()->set_handles_reply(std::move(reply));

  // Multiple handles sharing the same KOID are all returned, sorted by (handle_value, koid).
  {
    dap::ZxdbHandlesRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.koid = 5000;
    auto response = client().send(req);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    EXPECT_FALSE(got.error);
    ASSERT_EQ(got.response.handles.size(), 3u);
    EXPECT_EQ(got.response.handles[0].handleValue, 0);
    EXPECT_EQ(got.response.handles[1].handleValue, 100);
    EXPECT_EQ(got.response.handles[2].handleValue, 300);
  }

  // Handle values above UINT32_MAX must not truncate to match 32-bit handle_value fields.
  for (int64_t out_of_range : {int64_t{0x1'0000'0000}, int64_t{0x1'0000'0064}}) {
    dap::ZxdbHandlesRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.handleValue = out_of_range;
    auto response = client().send(req);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    EXPECT_FALSE(got.error);
    EXPECT_TRUE(got.response.handles.empty());
  }
}

TEST_F(RequestHandlesTest, InvalidArguments) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunClient();

  // Zero processId.
  {
    dap::ZxdbHandlesRequest req;
    req.processId = 0;
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "PID must be positive");
  }

  // Negative processId.
  {
    dap::ZxdbHandlesRequest req;
    req.processId = -1;
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "PID must be positive");
  }

  // Both handleValue and koid specified.
  {
    dap::ZxdbHandlesRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.handleValue = 1234;
    req.koid = 7890;
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Cannot specify both handleValue and koid");
  }

  // Zero handleValue.
  {
    dap::ZxdbHandlesRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.handleValue = 0;
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Handle value must be positive");
  }

  // Negative handleValue.
  {
    dap::ZxdbHandlesRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.handleValue = -5;
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Handle value must be positive");
  }

  // Zero koid.
  {
    dap::ZxdbHandlesRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.koid = 0;
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "KOID must be positive");
  }

  // Negative koid.
  {
    dap::ZxdbHandlesRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.koid = -7;
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "KOID must be positive");
  }
}

TEST_F(RequestHandlesTest, ProcessNotFoundAndBackendError) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunClient();

  {
    dap::ZxdbHandlesRequest req;
    req.processId = 9999999;
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Process not found");
  }

  {
    handles_remote_api()->set_handles_err(Err("Backend disconnected"));
    dap::ZxdbHandlesRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Backend disconnected");
  }
}

TEST_F(RequestHandlesTest, ProcessExitsWhileRequestInFlight) {
  InitializeDebugging();
  InjectProcess(kProcessKoid);
  RunClient();

  handles_remote_api()->set_handles_reply(MakeSampleHandleTableReply());
  handles_remote_api()->set_defer_reply(true);

  dap::ZxdbHandlesRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();

  // Process exits before LoadInfoHandleTable completes.
  debug_ipc::NotifyProcessExiting exit_notify;
  exit_notify.process_koid = kProcessKoid;
  exit_notify.return_code = 0;
  session().DispatchNotifyProcessExiting(exit_notify);

  handles_remote_api()->CompleteDeferredReply();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_TRUE(got.error);
  EXPECT_EQ(got.error.message, "Process not found");
}

}  // namespace

}  // namespace zxdb
