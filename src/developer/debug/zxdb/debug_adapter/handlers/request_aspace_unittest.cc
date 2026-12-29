// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/handlers/request_aspace.h"

#include <cstdint>

#include <gtest/gtest.h>

#include "src/developer/debug/ipc/protocol.h"
#include "src/developer/debug/ipc/records.h"
#include "src/developer/debug/zxdb/client/mock_remote_api.h"
#include "src/developer/debug/zxdb/debug_adapter/context_test.h"

namespace zxdb {

namespace {

class RequestAspaceTest : public DebugAdapterContextTest {};

TEST_F(RequestAspaceTest, GetAllRegions) {
  InitializeDebugging();

  InjectProcess(kProcessKoid);
  RunClient();

  debug_ipc::AddressSpaceReply reply;
  debug_ipc::AddressRegion root;
  root.name = "root";
  root.base = 0x1000000;
  root.size = 0x100000;
  root.depth = 0;
  reply.map.push_back(root);

  debug_ipc::AddressRegion child;
  child.name = "blob-123";
  child.base = 0x1001000;
  child.size = 0x4000;
  child.depth = 1;
  child.read = true;
  child.write = false;
  child.execute = true;
  child.vmo_koid = 4242;
  child.vmo_offset = 0x2000;
  child.committed_bytes = 8192;
  reply.map.push_back(child);

  mock_remote_api()->set_address_space_reply(reply);

  dap::ZxdbAspaceRequest request;
  request.processId = static_cast<int64_t>(kProcessKoid);
  auto response = client().send(request);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  ASSERT_EQ(got.response.regions.size(), 2u);

  EXPECT_EQ(got.response.regions[0].name, "root");
  EXPECT_EQ(got.response.regions[0].base, 0x1000000);
  EXPECT_EQ(got.response.regions[0].size, 0x100000);
  EXPECT_EQ(got.response.regions[0].depth, 0);
  EXPECT_EQ(got.response.regions[0].mmuFlags, "---");
  EXPECT_EQ(got.response.regions[0].vmoKoid, 0);
  EXPECT_EQ(got.response.regions[0].vmoOffset, 0);
  EXPECT_EQ(got.response.regions[0].committedPages, 0);
  EXPECT_EQ(got.response.regions[0].committedBytes, 0);

  EXPECT_EQ(got.response.regions[1].name, "blob-123");
  EXPECT_EQ(got.response.regions[1].base, 0x1001000);
  EXPECT_EQ(got.response.regions[1].size, 0x4000);
  EXPECT_EQ(got.response.regions[1].depth, 1);
  EXPECT_EQ(got.response.regions[1].mmuFlags, "r-x");
  EXPECT_EQ(got.response.regions[1].vmoKoid, 4242);
  EXPECT_EQ(got.response.regions[1].vmoOffset, 0x2000);
  EXPECT_EQ(got.response.regions[1].committedPages, 2);
  EXPECT_EQ(got.response.regions[1].committedBytes, 8192);
}

TEST_F(RequestAspaceTest, FilterByAddress) {
  InitializeDebugging();

  InjectProcess(kProcessKoid);
  RunClient();

  debug_ipc::AddressSpaceReply reply;
  debug_ipc::AddressRegion region1;
  region1.name = "region-1";
  region1.base = 0x1000;
  region1.size = 0x1000;
  region1.depth = 1;
  region1.read = true;
  reply.map.push_back(region1);

  debug_ipc::AddressRegion region2;
  region2.name = "region-2";
  region2.base = 0x2000;
  region2.size = 0x2000;
  region2.depth = 1;
  region2.read = true;
  region2.write = true;
  reply.map.push_back(region2);

  mock_remote_api()->set_address_space_reply(reply);

  auto query = [&](int64_t addr) {
    dap::ZxdbAspaceRequest request;
    request.processId = static_cast<int64_t>(kProcessKoid);
    request.address = addr;
    auto response = client().send(request);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    return response.get();
  };

  {
    auto got = query(0x2500);
    EXPECT_FALSE(got.error);
    ASSERT_EQ(got.response.regions.size(), 1u);
    EXPECT_EQ(got.response.regions[0].name, "region-2");
    EXPECT_EQ(got.response.regions[0].base, 0x2000);
    EXPECT_EQ(got.response.regions[0].mmuFlags, "rw-");
  }

  // Inclusive start and last byte of region-1 ([0x1000, 0x2000)).
  {
    auto got = query(0x1000);
    EXPECT_FALSE(got.error);
    ASSERT_EQ(got.response.regions.size(), 1u);
    EXPECT_EQ(got.response.regions[0].name, "region-1");
  }
  {
    auto got = query(0x1fff);
    EXPECT_FALSE(got.error);
    ASSERT_EQ(got.response.regions.size(), 1u);
    EXPECT_EQ(got.response.regions[0].name, "region-1");
  }

  // Half-open exclusive end of region-1 (0x2000) matches region-2 only.
  {
    auto got = query(0x2000);
    EXPECT_FALSE(got.error);
    ASSERT_EQ(got.response.regions.size(), 1u);
    EXPECT_EQ(got.response.regions[0].name, "region-2");
  }

  // Half-open exclusive end of region-2 (0x4000) matches no regions.
  {
    auto got = query(0x4000);
    EXPECT_FALSE(got.error);
    EXPECT_TRUE(got.response.regions.empty());
  }
}

TEST_F(RequestAspaceTest, FilterByZeroAddress) {
  InitializeDebugging();

  InjectProcess(kProcessKoid);
  RunClient();

  debug_ipc::AddressSpaceReply reply;
  debug_ipc::AddressRegion zero_region;
  zero_region.name = "zero-region";
  zero_region.base = 0x0;
  zero_region.size = 0x1000;
  zero_region.depth = 1;
  zero_region.read = true;
  reply.map.push_back(zero_region);

  debug_ipc::AddressRegion high_region;
  high_region.name = "high-region";
  high_region.base = 0x1000;
  high_region.size = 0x1000;
  high_region.depth = 1;
  high_region.read = true;
  reply.map.push_back(high_region);

  mock_remote_api()->set_address_space_reply(reply);

  dap::ZxdbAspaceRequest request;
  request.processId = static_cast<int64_t>(kProcessKoid);
  request.address = 0;
  auto response = client().send(request);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  ASSERT_EQ(got.response.regions.size(), 1u);
  EXPECT_EQ(got.response.regions[0].name, "zero-region");
  EXPECT_EQ(got.response.regions[0].base, 0);
}

TEST_F(RequestAspaceTest, FilterByAddressHandlesTopOfAddressSpace) {
  InitializeDebugging();

  InjectProcess(kProcessKoid);
  RunClient();

  debug_ipc::AddressSpaceReply reply;
  debug_ipc::AddressRegion low_region;
  low_region.name = "low-region";
  low_region.base = 0x1000;
  low_region.size = 0x1000;
  low_region.depth = 1;
  reply.map.push_back(low_region);

  // When base + size reaches 2^64, unchecked addition wraps to 0 and drops matching addresses.
  debug_ipc::AddressRegion top_region;
  top_region.name = "top-region";
  top_region.base = 0x7ffffffffffff000ULL;
  top_region.size = 0x8000000000001000ULL;
  top_region.depth = 1;
  top_region.read = true;
  reply.map.push_back(top_region);

  mock_remote_api()->set_address_space_reply(reply);

  dap::ZxdbAspaceRequest request;
  request.processId = static_cast<int64_t>(kProcessKoid);
  request.address = 0x7ffffffffffff500;
  auto response = client().send(request);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  ASSERT_EQ(got.response.regions.size(), 1u);
  EXPECT_EQ(got.response.regions[0].name, "top-region");
  EXPECT_EQ(got.response.regions[0].base, 0x7ffffffffffff000);
}

TEST_F(RequestAspaceTest, ProcessNotFound) {
  InitializeDebugging();

  InjectProcess(kProcessKoid);
  RunClient();

  dap::ZxdbAspaceRequest request;
  request.processId = 9999999;
  auto response = client().send(request);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  EXPECT_TRUE(got.error);
  EXPECT_EQ(got.error.message, "Process not found");
}

TEST_F(RequestAspaceTest, InvalidPidAndAddress) {
  InitializeDebugging();

  {
    dap::ZxdbAspaceRequest request;
    request.processId = 0;
    auto response = client().send(request);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "PID must be positive");
  }

  {
    dap::ZxdbAspaceRequest request;
    request.processId = -1;
    auto response = client().send(request);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "PID must be positive");
  }

  {
    dap::ZxdbAspaceRequest request;
    request.processId = static_cast<int64_t>(kProcessKoid);
    request.address = -100;
    auto response = client().send(request);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Address must be non-negative");
  }
}

}  // namespace

}  // namespace zxdb
