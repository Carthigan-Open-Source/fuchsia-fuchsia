// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/annotations/ui_state_provider.h"

#include <fidl/fuchsia.ui.activity/cpp/fidl.h>
#include <lib/async-testing/test_loop.h>
#include <lib/zx/time.h>

#include <memory>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback/annotations/constants.h"
#include "src/developer/forensics/feedback/annotations/types.h"
#include "src/developer/forensics/testing/backoff.h"
#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/developer/forensics/testing/stubs/ui_state_provider.h"
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/lib/timekeeper/async_test_clock.h"

namespace forensics::feedback {
namespace {

using ::testing::Pair;
using ::testing::UnorderedElementsAreArray;

class UIStateProviderTest : public UnitTestFixture {
 public:
  UIStateProviderTest()
      : server_(dispatcher(), fuchsia_ui_activity::State::kUnknown, zx::time_monotonic(0)) {
    InjectServiceProvider(&server_);
    ui_state_provider_ = std::make_unique<UIStateProvider>(
        dispatcher(), services(), std::make_unique<timekeeper::AsyncTestClock>(dispatcher()),
        std::make_unique<MonotonicBackoff>());
  }

 protected:
  stubs::UIStateProvider server_;
  std::unique_ptr<UIStateProvider> ui_state_provider_;
};

TEST_F(UIStateProviderTest, GetKeys) {
  EXPECT_THAT(ui_state_provider_->GetKeys(),
              UnorderedElementsAreArray(
                  {kSystemUserActivityCurrentStateKey, kSystemUserActivityCurrentDurationKey}));
}

TEST_F(UIStateProviderTest, Get_NoStateChanges) {
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString(Error::kMissingValue)),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString(Error::kMissingValue)),
              }));
}

TEST_F(UIStateProviderTest, Get) {
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString(Error::kMissingValue)),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString(Error::kMissingValue)),
              }));

  server_.SetState(fuchsia_ui_activity::State::kIdle, zx::time_monotonic(zx::sec(1).get()));
  RunLoopFor((zx::sec(3)));

  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("idle")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m02s")),
              }));
}

TEST_F(UIStateProviderTest, GetStateChanges) {
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString(Error::kMissingValue)),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString(Error::kMissingValue)),
              }));

  RunLoopUntilIdle();
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("unknown")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m00s")),
              }));

  server_.SetState(fuchsia_ui_activity::State::kActive, zx::time_monotonic(0));

  // The change hasn't propagated yet.
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("unknown")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m00s")),
              }));

  RunLoopUntilIdle();
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("active")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m00s")),
              }));

  server_.SetState(fuchsia_ui_activity::State::kIdle, zx::time_monotonic(0));

  // The change hasn't propagated yet.
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("active")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m00s")),
              }));

  RunLoopUntilIdle();
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("idle")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m00s")),
              }));
}

TEST_F(UIStateProviderTest, DoesNotReconnectIfNotFound) {
  RunLoopUntilIdle();
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("unknown")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m00s")),
              }));

  server_.CloseConnection(ZX_ERR_NOT_FOUND);
  ASSERT_FALSE(server_.IsBound());

  server_.SetState(fuchsia_ui_activity::State::kActive, zx::time_monotonic(0));

  // Run past backoff.
  RunLoopFor(zx::sec(2));
  EXPECT_FALSE(server_.IsBound());

  EXPECT_THAT(
      ui_state_provider_->Get(),
      UnorderedElementsAreArray({
          Pair(kSystemUserActivityCurrentStateKey, ErrorOrString(Error::kNotAvailableInProduct)),
          Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString(Error::kNotAvailableInProduct)),
      }));
}

TEST_F(UIStateProviderTest, DoesNotReconnectIfNotFoundAfterListenerDisconnect) {
  RunLoopUntilIdle();
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("unknown")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m00s")),
              }));

  // Simulates fuchsia.ui.activity.Provider being unavailable, where the listener client end is
  // dropped at the same time the provider channel is closed with ZX_ERR_NOT_FOUND.
  server_.UnbindListener();
  server_.CloseConnection(ZX_ERR_NOT_FOUND);
  ASSERT_FALSE(server_.IsBound());

  // Run past monotonic backoff.
  RunLoopFor(zx::sec(2));
  EXPECT_FALSE(server_.IsBound());

  EXPECT_THAT(
      ui_state_provider_->Get(),
      UnorderedElementsAreArray({
          Pair(kSystemUserActivityCurrentStateKey, ErrorOrString(Error::kNotAvailableInProduct)),
          Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString(Error::kNotAvailableInProduct)),
      }));
}

TEST_F(UIStateProviderTest, ReconnectsOnProviderDisconnect) {
  RunLoopUntilIdle();
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("unknown")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m00s")),
              }));

  server_.CloseConnection(ZX_ERR_PEER_CLOSED);
  ASSERT_FALSE(server_.IsBound());

  server_.SetState(fuchsia_ui_activity::State::kActive, zx::time_monotonic(0));

  // Connection should stay closed until Backoff allows it to reconnect
  RunLoopUntilIdle();
  EXPECT_THAT(
      ui_state_provider_->Get(),
      UnorderedElementsAreArray({
          Pair(kSystemUserActivityCurrentStateKey, ErrorOrString(Error::kConnectionError)),
          Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString(Error::kConnectionError)),
      }));

  RunLoopFor(zx::sec(1));
  ASSERT_TRUE(server_.IsBound());
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("active")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m01s")),
              }));
}

TEST_F(UIStateProviderTest, ReconnectsOnListenerDisconnect) {
  RunLoopUntilIdle();
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("unknown")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m00s")),
              }));

  server_.UnbindListener();
  server_.SetState(fuchsia_ui_activity::State::kActive, zx::time_monotonic(0));

  // Listener should stay closed until Backoff allows it to reconnect. The provider connection is
  // left open so that a concurrent ZX_ERR_NOT_FOUND epitaph on it isn't missed.
  RunLoopUntilIdle();
  ASSERT_TRUE(server_.IsBound());
  EXPECT_THAT(
      ui_state_provider_->Get(),
      UnorderedElementsAreArray({
          Pair(kSystemUserActivityCurrentStateKey, ErrorOrString(Error::kConnectionError)),
          Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString(Error::kConnectionError)),
      }));

  RunLoopFor(zx::sec(1));
  ASSERT_TRUE(server_.IsBound());
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("active")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m01s")),
              }));
}

TEST_F(UIStateProviderTest, ResetsBackoffOnSuccess) {
  RunLoopUntilIdle();
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("unknown")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m00s")),
              }));

  server_.CloseConnection(ZX_ERR_PEER_CLOSED);
  ASSERT_FALSE(server_.IsBound());

  server_.SetState(fuchsia_ui_activity::State::kActive, zx::time_monotonic(0));

  RunLoopUntilIdle();
  EXPECT_THAT(
      ui_state_provider_->Get(),
      UnorderedElementsAreArray({
          Pair(kSystemUserActivityCurrentStateKey, ErrorOrString(Error::kConnectionError)),
          Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString(Error::kConnectionError)),
      }));

  RunLoopFor(zx::sec(1));
  ASSERT_TRUE(server_.IsBound());
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("active")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m01s")),
              }));

  server_.CloseConnection(ZX_ERR_PEER_CLOSED);
  ASSERT_FALSE(server_.IsBound());

  server_.SetState(fuchsia_ui_activity::State::kIdle, zx::time_monotonic(zx::sec(1).get()));

  // Backoff should have been reset after the previous successful connection, so it should reconnect
  // after 1s instead of 2s.
  RunLoopUntilIdle();
  EXPECT_THAT(
      ui_state_provider_->Get(),
      UnorderedElementsAreArray({
          Pair(kSystemUserActivityCurrentStateKey, ErrorOrString(Error::kConnectionError)),
          Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString(Error::kConnectionError)),
      }));

  RunLoopFor(zx::sec(1));
  ASSERT_TRUE(server_.IsBound());
  EXPECT_THAT(ui_state_provider_->Get(),
              UnorderedElementsAreArray({
                  Pair(kSystemUserActivityCurrentStateKey, ErrorOrString("idle")),
                  Pair(kSystemUserActivityCurrentDurationKey, ErrorOrString("000d00h00m01s")),
              }));
}

}  // namespace
}  // namespace forensics::feedback
