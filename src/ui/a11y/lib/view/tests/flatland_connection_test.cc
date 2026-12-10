// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/a11y/lib/view/flatland_connection.h"

#include <fuchsia/ui/composition/cpp/fidl.h>
#include <lib/fidl/cpp/transaction_header.h>
#include <lib/zx/channel.h>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"

namespace accessibility_test {
namespace {

// Not the ordinal of any `fuchsia.ui.composition/Flatland` method or event.
constexpr uint64_t kUnknownFlatlandOrdinal = 0x0123456789abcdef;

using FlatlandConnectionTest = gtest::TestLoopFixture;

// Without a `handle_unknown_event`, the HLCPP proxy aborts the test binary on an unknown flexible
// event, which is what `a11y_manager` would do once Scenic sends a flexible event it does not know.
TEST_F(FlatlandConnectionTest, SurvivesUnknownFlexibleEvent) {
  zx::channel client_end, server_end;
  ASSERT_EQ(zx::channel::create(0, &client_end, &server_end), ZX_OK);
  fuchsia::ui::composition::FlatlandPtr flatland;
  ASSERT_EQ(flatland.Bind(std::move(client_end), dispatcher()), ZX_OK);
  a11y::FlatlandConnection connection(std::move(flatland), "FlatlandConnectionTest");

  // A header-only message lets the test send an ordinal that the generated bindings cannot send.
  fidl_message_header_t header;
  fidl::InitTxnHeader(&header, /*txid=*/0, kUnknownFlatlandOrdinal,
                      fidl::MessageDynamicFlags::kFlexibleMethod);
  ASSERT_EQ(server_end.write(0, &header, sizeof(header), nullptr, 0), ZX_OK);
  RunLoopUntilIdle();

  // The proxy closes its channel if it rejects the event, so an open channel means it is bound.
  zx_signals_t pending = 0;
  server_end.wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), &pending);
  EXPECT_FALSE(pending & ZX_CHANNEL_PEER_CLOSED);
}

}  // namespace
}  // namespace accessibility_test
