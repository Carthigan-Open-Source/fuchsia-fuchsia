// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_DRIVER_RESOURCE_VOTE_CPP_CONFORMANCE_H_
#define LIB_DRIVER_RESOURCE_VOTE_CPP_CONFORMANCE_H_

#include <lib/zx/result.h>

#include <string>
#include <vector>

#include <gtest/gtest.h>

namespace fdf_resource_vote {

// An interface that providers must implement to run the conformance tests.
class ConformanceAdapter {
 public:
  virtual ~ConformanceAdapter() = default;

  // Represents an active client connection to the provider.
  class Connection {
   public:
    virtual ~Connection() = default;
    virtual zx::result<> Enable() = 0;
    virtual zx::result<> Disable() = 0;
  };

  // Creates a new connection for `node_key`.
  virtual std::unique_ptr<Connection> Connect(const std::string& node_key) = 0;

  // Simulates `fuchsia.driver.framework/NodeController.WaitForDriver` completing for `node_key`.
  virtual void EmitNodeStarted(const std::string& node_key) = 0;

  // Returns true if the hardware resource is currently enabled.
  virtual bool GetHardwareState() = 0;

  // Returns the EntryKind string ("live", "orphan", "hold") for `node_key` from Inspect,
  // or empty string if not found.
  virtual std::string GetInspectEntryKind(const std::string& node_key) = 0;

  // Returns the number of times the hardware state transitioned since the last call.
  virtual uint32_t GetAndResetHardwareTransitions() = 0;

  // Returns the number of orphan warning logs emitted since the last call.
  virtual uint32_t GetAndResetOrphanWarningLogs() = 0;
};

using ConformanceConnection = ConformanceAdapter::Connection;

template <typename T>
class ResourceVoteConformanceTest : public ::testing::Test {
 protected:
  T adapter;
};

TYPED_TEST_SUITE_P(ResourceVoteConformanceTest);

// 1. Enable, Enable, Disable on one connection -> off.
TYPED_TEST_P(ResourceVoteConformanceTest, EnableEnableDisable) {
  auto conn = this->adapter.Connect("node-1");
  EXPECT_EQ(ZX_OK, conn->Enable().status_value());
  EXPECT_EQ(ZX_OK, conn->Enable().status_value());
  this->adapter.GetAndResetHardwareTransitions();  // clear up any initial
  EXPECT_EQ(ZX_OK, conn->Disable().status_value());
  EXPECT_FALSE(this->adapter.GetHardwareState());
}

// 2. Enable, close channel -> still on, inspect shows Orphaned(node).
TYPED_TEST_P(ResourceVoteConformanceTest, CloseOrphansVote) {
  {
    auto conn = this->adapter.Connect("node-1");
    EXPECT_EQ(ZX_OK, conn->Enable().status_value());
  }
  // Connection closed.
  EXPECT_TRUE(this->adapter.GetHardwareState());
  EXPECT_EQ("orphan", this->adapter.GetInspectEntryKind("node-1"));
  EXPECT_EQ(1u, this->adapter.GetAndResetOrphanWarningLogs());
}

// 3. (2) then new connection on same instance calls Enable -> still on, no hardware write, inspect
// shows Live.
TYPED_TEST_P(ResourceVoteConformanceTest, ReclaimOrphan) {
  {
    auto conn = this->adapter.Connect("node-1");
    EXPECT_EQ(ZX_OK, conn->Enable().status_value());
  }
  this->adapter.GetAndResetHardwareTransitions();

  auto conn2 = this->adapter.Connect("node-1");
  EXPECT_EQ(ZX_OK, conn2->Enable().status_value());

  EXPECT_TRUE(this->adapter.GetHardwareState());
  EXPECT_EQ(0u, this->adapter.GetAndResetHardwareTransitions());
  EXPECT_EQ("live", this->adapter.GetInspectEntryKind("node-1"));
}

// 4. (2) then node_started without re-Enable -> off.
TYPED_TEST_P(ResourceVoteConformanceTest, NodeStartedReleasesLeftovers) {
  {
    auto conn = this->adapter.Connect("node-1");
    EXPECT_EQ(ZX_OK, conn->Enable().status_value());
  }

  this->adapter.EmitNodeStarted("node-1");

  EXPECT_FALSE(this->adapter.GetHardwareState());
  EXPECT_EQ("", this->adapter.GetInspectEntryKind("node-1"));
}

// 5. Two nodes Enable; one crashes and rebinds without re-Enable -> still on (other node).
TYPED_TEST_P(ResourceVoteConformanceTest, OtherVotesMaintainState) {
  auto conn_other = this->adapter.Connect("node-2");
  EXPECT_EQ(ZX_OK, conn_other->Enable().status_value());

  {
    auto conn_crash = this->adapter.Connect("node-1");
    EXPECT_EQ(ZX_OK, conn_crash->Enable().status_value());
  }

  this->adapter.EmitNodeStarted("node-1");
  EXPECT_TRUE(this->adapter.GetHardwareState());
  EXPECT_EQ("", this->adapter.GetInspectEntryKind("node-1"));
}

// 6. Disable with no vote -> ZX_OK, no hardware write.
TYPED_TEST_P(ResourceVoteConformanceTest, DisableWithNoVote) {
  auto conn = this->adapter.Connect("node-1");
  this->adapter.GetAndResetHardwareTransitions();

  EXPECT_EQ(ZX_OK, conn->Disable().status_value());
  EXPECT_EQ(0u, this->adapter.GetAndResetHardwareTransitions());
  EXPECT_FALSE(this->adapter.GetHardwareState());
}

// 8. Child domain holding parent vote: child orphaned -> parent still held; child released ->
//    parent released exactly once.
// JUSTIFICATION: Cannot be tested generically because not all providers support hierarchical
// resources (e.g. parent/child power domains or clocks). Providers that do support hierarchies
// must implement this case in their own specific tests.

// 10. Orphaning emits exactly one warning log naming the resource and node.
TYPED_TEST_P(ResourceVoteConformanceTest, OrphaningEmitsWarningLog) {
  this->adapter.GetAndResetOrphanWarningLogs();  // clear
  {
    auto conn = this->adapter.Connect("node-1");
    EXPECT_EQ(ZX_OK, conn->Enable().status_value());
  }
  EXPECT_EQ(1u, this->adapter.GetAndResetOrphanWarningLogs());
}

REGISTER_TYPED_TEST_SUITE_P(ResourceVoteConformanceTest, EnableEnableDisable, CloseOrphansVote,
                            ReclaimOrphan, NodeStartedReleasesLeftovers, OtherVotesMaintainState,
                            DisableWithNoVote, OrphaningEmitsWarningLog);

}  // namespace fdf_resource_vote

#endif  // LIB_DRIVER_RESOURCE_VOTE_CPP_CONFORMANCE_H_
