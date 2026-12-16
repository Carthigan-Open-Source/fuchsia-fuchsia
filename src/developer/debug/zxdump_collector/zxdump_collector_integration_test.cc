// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.debugger.internal/cpp/fidl.h>
#include <fidl/fuchsia.logger/cpp/fidl.h>
#include <lib/fidl/cpp/client.h>
#include <lib/fit/defer.h>
#include <lib/fit/result.h>
#include <lib/sys/component/cpp/testing/realm_builder.h>
#include <lib/sys/component/cpp/testing/realm_builder_types.h>
#include <lib/zx/result.h>

#include <optional>
#include <utility>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/real_loop_fixture.h"

namespace {

using component_testing::ChildRef;
using component_testing::ParentRef;
using component_testing::Protocol;
using component_testing::RealmBuilder;
using component_testing::Route;
using fuchsia_debugger_internal::CollectError;
using fuchsia_debugger_internal::DumpTarget;
using fuchsia_debugger_internal::ZxdumpCollector;
using fuchsia_debugger_internal::ZxdumpCollectorCollectRequest;

class ZxdumpCollectorIntegrationTest : public gtest::RealLoopFixture {};

TEST_F(ZxdumpCollectorIntegrationTest, StubCollectReturnsInternalError) {
  auto builder = RealmBuilder::Create();
  builder.AddChild("zxdump_collector", "#meta/zxdump_collector.cm");
  builder.AddRoute(Route{
      .capabilities = {Protocol{.name = fidl::DiscoverableProtocolName<fuchsia_logger::LogSink>}},
      .source = ParentRef(),
      .targets = {ChildRef{"zxdump_collector"}},
  });
  builder.AddRoute(Route{
      .capabilities = {Protocol{.name = fidl::DiscoverableProtocolName<ZxdumpCollector>}},
      .source = ChildRef{"zxdump_collector"},
      .targets = {ParentRef()},
  });
  auto realm = builder.Build(dispatcher());
  auto teardown = fit::defer([this, &realm] {
    bool torn_down = false;
    realm.Teardown([&torn_down](fit::result<fuchsia_component::Error> teardown_result) {
      EXPECT_TRUE(teardown_result.is_ok());
      torn_down = true;
    });
    RunLoopUntil([&torn_down] { return torn_down; });
  });

  zx::result client_end = realm.component().Connect<ZxdumpCollector>();
  ASSERT_TRUE(client_end.is_ok()) << client_end.status_string();

  fidl::Client<ZxdumpCollector> client(std::move(*client_end), dispatcher());
  ZxdumpCollectorCollectRequest request;
  request.target(DumpTarget::WithStarnix({}));

  std::optional<fidl::Result<ZxdumpCollector::Collect>> result;
  client->Collect(request).Then([&result](fidl::Result<ZxdumpCollector::Collect>& response) {
    result = std::move(response);
  });
  RunLoopUntil([&result] { return result.has_value(); });

  if (!result.has_value()) {
    ADD_FAILURE() << "Collect response was not received";
    return;
  }
  ASSERT_TRUE(result->is_error());
  ASSERT_TRUE(result->error_value().is_domain_error()) << result->error_value();
  EXPECT_EQ(result->error_value().domain_error(), CollectError::kInternalError);
}

}  // namespace
