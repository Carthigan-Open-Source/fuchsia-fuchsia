// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/bin/driver_manager/tests/bind_manager_test_base.h"

class MultibindTest : public BindManagerTestBase {};

TEST_F(MultibindTest, MultibindSpec_CompositeMultibindDisabled) {
  AddAndOrphanNode("node-a", /* enable_multibind */ false);
  AddAndOrphanNode("node-c", /* enable_multibind */ true);
  VerifyNoOngoingBind();

  // Add composite-a. Both nodes match locally without calling DriverIndex.
  AddCompositeNodeSpec("composite-a", {"node-a", "node-c"});
  EXPECT_EQ(0u, CurrentBindManagerData().driver_index_request_count);
  VerifyCompositeNodeExists(true, "composite-a");
  VerifyMultibindNodes({"node-c"});
  VerifyOrphanedNodes({});
  VerifyNoOngoingBind();

  // Adding composite-b binds node-c (multibind enabled), but not node-a (multibind disabled).
  AddCompositeNodeSpec("composite-b", {"node-a", "node-c"});
  EXPECT_EQ(0u, CurrentBindManagerData().driver_index_request_count);
  VerifyCompositeNodeExists(false, "composite-b");
  VerifyMultibindNodes({"node-c"});
  VerifyNoOngoingBind();
}

TEST_F(MultibindTest, MultibindSpecs_NoOverlapBind) {
  AddAndOrphanNode("node-a", /* enable_multibind */ true);
  AddAndOrphanNode("node-b", /* enable_multibind */ true);
  AddAndOrphanNode("node-c", /* enable_multibind */ true);
  AddAndOrphanNode("node-d", /* enable_multibind */ true);
  VerifyNoOngoingBind();

  // Add composite-a. Matching parents bind locally, while unmatched node-c queries DriverIndex.
  AddCompositeNodeSpec("composite-a", {"node-a", "node-b", "node-d"});
  VerifyBindOngoingWithRequests({{"node-c", 1}});
  VerifyCompositeNodeExists(true, "composite-a");

  DriverIndexReplyWithNoMatch("node-c");
  VerifyNoOngoingBind();
  VerifyMultibindNodes({"node-a", "node-b", "node-d"});
  VerifyOrphanedNodes({"node-c"});

  // Add a spec that shares a node with composite-a. node-b and node-c bind locally, and node-a
  // and node-d already match composite-a so they do not query DriverIndex either.
  AddCompositeNodeSpec("composite-b", {"node-b", "node-c"});
  EXPECT_EQ(0u, CurrentBindManagerData().driver_index_request_count);
  VerifyCompositeNodeExists(true, "composite-a");
  VerifyCompositeNodeExists(true, "composite-b");
  VerifyMultibindNodes({"node-a", "node-b", "node-c", "node-d"});
  VerifyOrphanedNodes({});
  VerifyNoOngoingBind();
}

TEST_F(MultibindTest, MultibindSpecs_OverlapBind) {
  AddAndOrphanNode("node-a", /* enable_multibind */ true);
  AddAndOrphanNode("node-b", /* enable_multibind */ true);
  AddAndOrphanNode("node-c", /* enable_multibind */ true);
  AddAndOrphanNode("node-d", /* enable_multibind */ true);
  VerifyNoOngoingBind();

  // Add composite-a. Matching parents bind locally while unmatched node-c queries DriverIndex.
  AddCompositeNodeSpec("composite-a", {"node-a", "node-b", "node-d"});
  VerifyBindOngoingWithRequests({{"node-c", 1}});
  VerifyCompositeNodeExists(true, "composite-a");

  // Queue composite-b while node-c's DriverIndex request is ongoing.
  AddCompositeNodeSpec_EXPECT_QUEUED("composite-b", {"node-b", "node-c"});
  DriverIndexReplyWithNoMatch("node-c");

  // Queued TryBindAllAvailable completes synchronously using local composite parent matching.
  EXPECT_EQ(0u, CurrentBindManagerData().driver_index_request_count);
  VerifyMultibindNodes({"node-a", "node-b", "node-c", "node-d"});
  VerifyCompositeNodeExists(true, "composite-b");
  VerifyOrphanedNodes({});
  VerifyNoOngoingBind();
}

TEST_F(MultibindTest, AddSpecsThenNodes) {
  // Add composite-a and composite-b
  AddCompositeNodeSpec("composite-a", {"node-a", "node-b", "node-c"});
  AddCompositeNodeSpec("composite-b", {"node-b", "node-d"});
  VerifyNoOngoingBind();

  AddAndBindNode("node-a", /* enable_multibind */ true);
  EXPECT_EQ(0u, CurrentBindManagerData().driver_index_request_count);
  VerifyMultibindNodes({"node-a"});
  VerifyNoOngoingBind();

  AddAndBindNode("node-b", /* enable_multibind */ true);
  EXPECT_EQ(0u, CurrentBindManagerData().driver_index_request_count);
  VerifyMultibindNodes({"node-a", "node-b"});
  VerifyNoOngoingBind();

  AddAndBindNode("node-c", /* enable_multibind */ false);
  EXPECT_EQ(0u, CurrentBindManagerData().driver_index_request_count);
  VerifyMultibindNodes({"node-a", "node-b"});
  VerifyCompositeNodeExists(true, "composite-a");
  VerifyNoOngoingBind();

  AddAndBindNode("node-d", /* enable_multibind */ true);
  EXPECT_EQ(0u, CurrentBindManagerData().driver_index_request_count);
  VerifyMultibindNodes({"node-a", "node-b", "node-d"});
  VerifyCompositeNodeExists(true, "composite-b");
  VerifyNoOngoingBind();
}
