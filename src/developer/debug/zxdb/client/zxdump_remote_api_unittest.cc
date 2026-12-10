// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/client/zxdump_remote_api.h"

#include <optional>
#include <utility>

#include <gtest/gtest.h>

#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/common/test_with_loop.h"

namespace zxdb {

namespace {

class ZxdumpRemoteAPITest : public TestWithLoop {
 public:
  Session& session() { return session_; }

  // Calls one RemoteAPI method and runs the loop until the reply arrives.
  template <typename RequestType, typename ReplyType>
  Err Call(RemoteAPI* api, RequestType request, ReplyType& reply,
           void (RemoteAPI::*handler)(const RequestType&,
                                      fit::callback<void(const Err&, ReplyType)>)) {
    Err err;
    bool called = false;
    (api->*handler)(request, [&](const Err& e, ReplyType r) {
      err = e;
      reply = std::move(r);
      called = true;
    });
    loop().RunUntilNoTasks();
    EXPECT_TRUE(called);
    return err;
  }

 private:
  Session session_;
};

TEST_F(ZxdumpRemoteAPITest, NoDump) {
  ZxdumpRemoteAPI api(&session());
  debug_ipc::HelloReply hello;
  EXPECT_TRUE(Call(&api, debug_ipc::HelloRequest{}, hello, &RemoteAPI::Hello).has_error());
  debug_ipc::ThreadsReply threads;
  EXPECT_TRUE(Call(&api, debug_ipc::ThreadsRequest{}, threads, &RemoteAPI::Threads).has_error());
  EXPECT_EQ(std::nullopt, api.DefaultAttachKoid());
}

TEST_F(ZxdumpRemoteAPITest, OpenMissingFile) {
  ZxdumpRemoteAPI api(&session());
  EXPECT_TRUE(api.Open("/nonexistent/zxdump/file.core").has_error());
}

}  // namespace
}  // namespace zxdb
