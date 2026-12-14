// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/a11y/lib/view/view_coordinate_converter.h"

#include <fuchsia/ui/observation/geometry/cpp/fidl.h>
#include <fuchsia/ui/observation/scope/cpp/fidl.h>
#include <lib/fidl/cpp/binding_set.h>
#include <lib/sys/cpp/testing/component_context_provider.h>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"

namespace accessibility_test {
namespace {

using a11y::ViewCoordinateConverter;

ViewCoordinateConverter MakeConverter(sys::ComponentContext* component_context,
                                      zx_koid_t context_view_ref_koid) {
  return ViewCoordinateConverter{
      component_context->svc()->Connect<fuchsia::ui::observation::scope::Registry>(),
      context_view_ref_koid};
}

fuchsia::ui::observation::geometry::ViewDescriptor BuildViewDescriptor(zx_koid_t koid,
                                                                       float origin_x,
                                                                       float origin_y,
                                                                       float size = 5.0f) {
  fuchsia::ui::observation::geometry::ViewDescriptor view;
  view.set_view_ref_koid(koid);
  view.mutable_extent_in_context()->origin.x = origin_x;
  view.mutable_extent_in_context()->origin.y = origin_y;
  view.mutable_layout()->extent.min.x = 0;
  view.mutable_layout()->extent.min.y = 0;
  view.mutable_layout()->extent.max.x = size;
  view.mutable_layout()->extent.max.y = size;
  view.mutable_extent_in_context()->angle_degrees = 0;
  view.mutable_extent_in_context()->width = size;
  view.mutable_extent_in_context()->height = size;
  return view;
}

// Helper method to return a valid response.
fuchsia::ui::observation::geometry::WatchResponse BuildDefaultResponse() {
  fuchsia::ui::observation::geometry::WatchResponse response;
  auto* updates = response.mutable_updates();
  fuchsia::ui::observation::geometry::ViewTreeSnapshot snapshot;
  snapshot.mutable_views()->push_back(BuildViewDescriptor(1u, 0.0f, 0.0f, 10.0f));
  snapshot.mutable_views()->push_back(BuildViewDescriptor(2u, 2.0f, 2.0f, 5.0f));

  updates->push_back(std::move(snapshot));
  return response;
}

// A mock for the geometry retistry service. This object also answers calls to the watcher service.
class MockRegistry : public fuchsia::ui::observation::scope::Registry,
                     public fuchsia::ui::observation::geometry::ViewTreeWatcher {
 public:
  MockRegistry() : binding_(this) {}
  ~MockRegistry() = default;

  fidl::InterfaceRequestHandler<fuchsia::ui::observation::scope::Registry> GetHandler(
      async_dispatcher_t* dispatcher = nullptr) {
    return [this,
            dispatcher](fidl::InterfaceRequest<fuchsia::ui::observation::scope::Registry> request) {
      bindings_.AddBinding(this, std::move(request), dispatcher);
    };
  }

  void SetWatchResponse(fuchsia::ui::observation::geometry::WatchResponse response) {
    response_ = std::move(response);
  }

  void ReturnWatchResponse() { callback_(std::move(response_)); }

 private:
  // |fuchsia::ui::observation::scope::Registry|
  void RegisterScopedViewTreeWatcher(
      uint64_t context_view,
      ::fidl::InterfaceRequest<::fuchsia::ui::observation::geometry::ViewTreeWatcher> geometry,
      RegisterScopedViewTreeWatcherCallback callback) override {
    binding_.Bind(std::move(geometry));
    callback();
  }

  // |fuchsia::ui::observation::geometry::ViewTreeWatcher|
  void Watch(WatchCallback callback) override { callback_ = std::move(callback); }

  fuchsia::ui::observation::geometry::WatchResponse response_;
  WatchCallback callback_;
  fidl::BindingSet<fuchsia::ui::observation::scope::Registry> bindings_;
  fidl::Binding<fuchsia::ui::observation::geometry::ViewTreeWatcher> binding_;
};

class ViewCoordinateConverterTest : public gtest::TestLoopFixture {
 public:
  ViewCoordinateConverterTest() = default;
  ~ViewCoordinateConverterTest() = default;

  void SetUp() override {
    gtest::TestLoopFixture::SetUp();

    context_provider_.service_directory_provider()->AddService(mock_registry_.GetHandler());
  }

  void DeliverWatchResponse(fuchsia::ui::observation::geometry::WatchResponse response) {
    RunLoopUntilIdle();
    mock_registry_.SetWatchResponse(std::move(response));
    mock_registry_.ReturnWatchResponse();
    RunLoopUntilIdle();
  }

 protected:
  sys::testing::ComponentContextProvider context_provider_;
  MockRegistry mock_registry_;
};

TEST_F(ViewCoordinateConverterTest, ClearsCacheAndRecoversOnViewsOverflow) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  int callback_count = 0;
  converter.RegisterCallback([&callback_count]() { ++callback_count; });

  DeliverWatchResponse(BuildDefaultResponse());
  ASSERT_TRUE(converter.Convert(1u, {1, 1}));
  ASSERT_TRUE(converter.Convert(2u, {1, 2}));
  EXPECT_EQ(converter.cached_view_count_for_testing(), 2u);
  EXPECT_EQ(callback_count, 1);

  // Scenic omits `views` on a snapshot that exceeds `MAX_VIEW_COUNT`.
  fuchsia::ui::observation::geometry::WatchResponse overflow_response;
  overflow_response.set_error(fuchsia::ui::observation::geometry::Error::VIEWS_OVERFLOW);
  overflow_response.mutable_updates()->emplace_back();
  DeliverWatchResponse(std::move(overflow_response));

  EXPECT_FALSE(converter.Convert(1u, {1, 1}));
  EXPECT_FALSE(converter.Convert(2u, {1, 2}));
  EXPECT_EQ(converter.cached_view_count_for_testing(), 0u);
  EXPECT_EQ(callback_count, 2);

  // Consecutive overflow snapshots while already empty must not spam callbacks.
  fuchsia::ui::observation::geometry::WatchResponse repeated_overflow;
  repeated_overflow.set_error(fuchsia::ui::observation::geometry::Error::VIEWS_OVERFLOW);
  repeated_overflow.mutable_updates()->emplace_back();
  DeliverWatchResponse(std::move(repeated_overflow));

  EXPECT_FALSE(converter.Convert(1u, {1, 1}));
  EXPECT_EQ(converter.cached_view_count_for_testing(), 0u);
  EXPECT_EQ(callback_count, 2);

  // A subsequent valid snapshot restores coordinate conversions.
  fuchsia::ui::observation::geometry::WatchResponse recovery_response;
  fuchsia::ui::observation::geometry::ViewTreeSnapshot recovery_snapshot;
  recovery_snapshot.mutable_views()->push_back(BuildViewDescriptor(1u, 0.0f, 0.0f, 10.0f));
  recovery_snapshot.mutable_views()->push_back(BuildViewDescriptor(2u, 4.0f, 5.0f, 5.0f));
  recovery_response.mutable_updates()->push_back(std::move(recovery_snapshot));
  DeliverWatchResponse(std::move(recovery_response));

  auto coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(coordinate);
  EXPECT_FLOAT_EQ(coordinate->x, 5.0f);
  EXPECT_FLOAT_EQ(coordinate->y, 7.0f);
  EXPECT_EQ(converter.cached_view_count_for_testing(), 2u);
  EXPECT_EQ(callback_count, 3);
}

TEST_F(ViewCoordinateConverterTest, ClearsCacheOnErrorWithEmptyUpdates) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  int callback_count = 0;
  converter.RegisterCallback([&callback_count]() { ++callback_count; });

  DeliverWatchResponse(BuildDefaultResponse());
  ASSERT_TRUE(converter.Convert(2u, {1, 2}));
  EXPECT_EQ(callback_count, 1);

  fuchsia::ui::observation::geometry::WatchResponse empty_updates_error;
  empty_updates_error.set_error(fuchsia::ui::observation::geometry::Error::CHANNEL_OVERFLOW);
  empty_updates_error.mutable_updates();
  DeliverWatchResponse(std::move(empty_updates_error));

  EXPECT_FALSE(converter.Convert(1u, {1, 1}));
  EXPECT_FALSE(converter.Convert(2u, {1, 2}));
  EXPECT_EQ(converter.cached_view_count_for_testing(), 0u);
  EXPECT_EQ(callback_count, 2);

  // A repeated error with unset `updates` must not fire callbacks again when already empty.
  fuchsia::ui::observation::geometry::WatchResponse unset_updates_error;
  unset_updates_error.set_error(fuchsia::ui::observation::geometry::Error::CHANNEL_OVERFLOW);
  DeliverWatchResponse(std::move(unset_updates_error));

  EXPECT_EQ(converter.cached_view_count_for_testing(), 0u);
  EXPECT_EQ(callback_count, 2);
}

TEST_F(ViewCoordinateConverterTest, ClearsCacheOnUnrecognizedErrorBit) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  int callback_count = 0;
  converter.RegisterCallback([&callback_count]() { ++callback_count; });

  DeliverWatchResponse(BuildDefaultResponse());
  ASSERT_TRUE(converter.Convert(2u, {1, 2}));
  EXPECT_EQ(callback_count, 1);

  constexpr fuchsia::ui::observation::geometry::Error kUnknownErrorBit(0x80u);
  auto unknown_error_response = BuildDefaultResponse();
  unknown_error_response.set_error(kUnknownErrorBit);
  DeliverWatchResponse(std::move(unknown_error_response));

  EXPECT_FALSE(converter.Convert(1u, {1, 1}));
  EXPECT_FALSE(converter.Convert(2u, {1, 2}));
  EXPECT_EQ(converter.cached_view_count_for_testing(), 0u);
  EXPECT_EQ(callback_count, 2);

  // An unknown bit combined with a recoverable flag must still fail closed without repeat
  // callbacks when the cache is already empty.
  auto mixed_unknown_response = BuildDefaultResponse();
  mixed_unknown_response.set_error(fuchsia::ui::observation::geometry::Error::CHANNEL_OVERFLOW |
                                   kUnknownErrorBit);
  DeliverWatchResponse(std::move(mixed_unknown_response));

  EXPECT_FALSE(converter.Convert(2u, {1, 2}));
  EXPECT_EQ(converter.cached_view_count_for_testing(), 0u);
  EXPECT_EQ(callback_count, 2);

  // Recovery succeeds on a subsequent valid snapshot without unrecognized error bits.
  DeliverWatchResponse(BuildDefaultResponse());
  auto coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(coordinate);
  EXPECT_FLOAT_EQ(coordinate->x, 3.0f);
  EXPECT_FLOAT_EQ(coordinate->y, 4.0f);
  EXPECT_EQ(converter.cached_view_count_for_testing(), 2u);
  EXPECT_EQ(callback_count, 3);
}

TEST_F(ViewCoordinateConverterTest, AppliesLatestSnapshotOnChannelOverflow) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  int callback_count = 0;
  converter.RegisterCallback([&callback_count]() { ++callback_count; });

  DeliverWatchResponse(BuildDefaultResponse());
  auto initial_coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(initial_coordinate);
  EXPECT_FLOAT_EQ(initial_coordinate->x, 3.0f);
  EXPECT_FLOAT_EQ(initial_coordinate->y, 4.0f);
  EXPECT_EQ(callback_count, 1);

  fuchsia::ui::observation::geometry::WatchResponse response;
  response.set_error(fuchsia::ui::observation::geometry::Error::CHANNEL_OVERFLOW);
  fuchsia::ui::observation::geometry::ViewTreeSnapshot moved_snapshot;
  moved_snapshot.mutable_views()->push_back(BuildViewDescriptor(1u, 0.0f, 0.0f, 10.0f));
  moved_snapshot.mutable_views()->push_back(BuildViewDescriptor(2u, 6.0f, 7.0f, 5.0f));
  response.mutable_updates()->push_back(std::move(moved_snapshot));
  DeliverWatchResponse(std::move(response));

  auto coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(coordinate);
  EXPECT_FLOAT_EQ(coordinate->x, 7.0f);
  EXPECT_FLOAT_EQ(coordinate->y, 9.0f);
  EXPECT_EQ(callback_count, 2);
}

TEST_F(ViewCoordinateConverterTest, AppliesLatestSnapshotOnBufferOverflow) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  int callback_count = 0;
  converter.RegisterCallback([&callback_count]() { ++callback_count; });

  DeliverWatchResponse(BuildDefaultResponse());
  auto initial_coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(initial_coordinate);
  EXPECT_FLOAT_EQ(initial_coordinate->x, 3.0f);
  EXPECT_FLOAT_EQ(initial_coordinate->y, 4.0f);
  EXPECT_EQ(callback_count, 1);

  fuchsia::ui::observation::geometry::WatchResponse response;
  response.set_error(fuchsia::ui::observation::geometry::Error::BUFFER_OVERFLOW);
  fuchsia::ui::observation::geometry::ViewTreeSnapshot moved_snapshot;
  moved_snapshot.mutable_views()->push_back(BuildViewDescriptor(1u, 0.0f, 0.0f, 10.0f));
  moved_snapshot.mutable_views()->push_back(BuildViewDescriptor(2u, 8.0f, 9.0f, 5.0f));
  response.mutable_updates()->push_back(std::move(moved_snapshot));
  DeliverWatchResponse(std::move(response));

  auto coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(coordinate);
  EXPECT_FLOAT_EQ(coordinate->x, 9.0f);
  EXPECT_FLOAT_EQ(coordinate->y, 11.0f);
  EXPECT_EQ(callback_count, 2);
}

TEST_F(ViewCoordinateConverterTest, AppliesLatestValidSnapshotAfterEarlierOverflowInBatch) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  int callback_count = 0;
  converter.RegisterCallback([&callback_count]() { ++callback_count; });

  fuchsia::ui::observation::geometry::WatchResponse response;
  response.set_error(fuchsia::ui::observation::geometry::Error::VIEWS_OVERFLOW);
  // Earlier snapshot overflowed and has `views` unset.
  response.mutable_updates()->emplace_back();
  // Latest snapshot in the same batch has valid `views`.
  fuchsia::ui::observation::geometry::ViewTreeSnapshot latest_snapshot;
  latest_snapshot.mutable_views()->push_back(BuildViewDescriptor(1u, 0.0f, 0.0f, 10.0f));
  latest_snapshot.mutable_views()->push_back(BuildViewDescriptor(2u, 6.0f, 7.0f, 5.0f));
  response.mutable_updates()->push_back(std::move(latest_snapshot));

  DeliverWatchResponse(std::move(response));

  auto coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(coordinate);
  EXPECT_FLOAT_EQ(coordinate->x, 7.0f);
  EXPECT_FLOAT_EQ(coordinate->y, 9.0f);
  EXPECT_EQ(callback_count, 1);
}

TEST_F(ViewCoordinateConverterTest, FailsClosedWhenLatestSnapshotInBatchOverflows) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  int callback_count = 0;
  converter.RegisterCallback([&callback_count]() { ++callback_count; });

  DeliverWatchResponse(BuildDefaultResponse());
  ASSERT_TRUE(converter.Convert(2u, {1, 2}));
  EXPECT_EQ(callback_count, 1);

  // Earlier snapshot has valid `views`, but the latest snapshot overflowed and omits `views`.
  fuchsia::ui::observation::geometry::WatchResponse response;
  response.set_error(fuchsia::ui::observation::geometry::Error::VIEWS_OVERFLOW);
  fuchsia::ui::observation::geometry::ViewTreeSnapshot earlier_snapshot;
  earlier_snapshot.mutable_views()->push_back(BuildViewDescriptor(1u, 0.0f, 0.0f, 10.0f));
  earlier_snapshot.mutable_views()->push_back(BuildViewDescriptor(2u, 9.0f, 9.0f, 5.0f));
  response.mutable_updates()->push_back(std::move(earlier_snapshot));
  response.mutable_updates()->emplace_back();

  DeliverWatchResponse(std::move(response));

  EXPECT_FALSE(converter.Convert(1u, {1, 1}));
  EXPECT_FALSE(converter.Convert(2u, {1, 2}));
  EXPECT_EQ(converter.cached_view_count_for_testing(), 0u);
  EXPECT_EQ(callback_count, 2);
}

TEST_F(ViewCoordinateConverterTest, EvictsDetachedViewsAndHandlesEmptySnapshot) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  int callback_count = 0;
  converter.RegisterCallback([&callback_count]() { ++callback_count; });

  fuchsia::ui::observation::geometry::WatchResponse initial_response;
  fuchsia::ui::observation::geometry::ViewTreeSnapshot initial_snapshot;
  initial_snapshot.mutable_views()->push_back(BuildViewDescriptor(1u, 0.0f, 0.0f, 10.0f));
  initial_snapshot.mutable_views()->push_back(BuildViewDescriptor(2u, 2.0f, 2.0f, 5.0f));
  initial_snapshot.mutable_views()->push_back(BuildViewDescriptor(3u, 4.0f, 4.0f, 5.0f));
  initial_response.mutable_updates()->push_back(std::move(initial_snapshot));
  DeliverWatchResponse(std::move(initial_response));

  ASSERT_TRUE(converter.Convert(2u, {1, 1}));
  ASSERT_TRUE(converter.Convert(3u, {1, 1}));
  EXPECT_EQ(converter.cached_view_count_for_testing(), 3u);
  EXPECT_EQ(callback_count, 1);

  // View 2 detaches; only views 1 and 3 remain.
  fuchsia::ui::observation::geometry::WatchResponse after_detach_response;
  fuchsia::ui::observation::geometry::ViewTreeSnapshot after_detach_snapshot;
  after_detach_snapshot.mutable_views()->push_back(BuildViewDescriptor(1u, 0.0f, 0.0f, 10.0f));
  after_detach_snapshot.mutable_views()->push_back(BuildViewDescriptor(3u, 4.0f, 4.0f, 5.0f));
  after_detach_response.mutable_updates()->push_back(std::move(after_detach_snapshot));
  DeliverWatchResponse(std::move(after_detach_response));

  EXPECT_FALSE(converter.Convert(2u, {1, 1}));
  auto view3_coord = converter.Convert(3u, {1, 1});
  ASSERT_TRUE(view3_coord);
  EXPECT_FLOAT_EQ(view3_coord->x, 5.0f);
  EXPECT_FLOAT_EQ(view3_coord->y, 5.0f);
  EXPECT_EQ(converter.cached_view_count_for_testing(), 2u);
  EXPECT_EQ(callback_count, 2);

  // Context view disconnects, yielding a valid snapshot with an empty `views` vector.
  fuchsia::ui::observation::geometry::WatchResponse disconnected_response;
  fuchsia::ui::observation::geometry::ViewTreeSnapshot empty_views_snapshot;
  empty_views_snapshot.mutable_views();
  disconnected_response.mutable_updates()->push_back(std::move(empty_views_snapshot));
  DeliverWatchResponse(std::move(disconnected_response));

  EXPECT_FALSE(converter.Convert(1u, {1, 1}));
  EXPECT_FALSE(converter.Convert(3u, {1, 1}));
  EXPECT_EQ(converter.cached_view_count_for_testing(), 0u);
  EXPECT_EQ(callback_count, 3);

  // Consecutive empty-`views` snapshots while already empty must not spam callbacks.
  fuchsia::ui::observation::geometry::WatchResponse repeated_disconnected_response;
  fuchsia::ui::observation::geometry::ViewTreeSnapshot repeated_empty_views_snapshot;
  repeated_empty_views_snapshot.mutable_views();
  repeated_disconnected_response.mutable_updates()->push_back(
      std::move(repeated_empty_views_snapshot));
  DeliverWatchResponse(std::move(repeated_disconnected_response));

  EXPECT_EQ(converter.cached_view_count_for_testing(), 0u);
  EXPECT_EQ(callback_count, 3);
}

TEST_F(ViewCoordinateConverterTest, BoundsCacheSizeUnderViewChurn) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);

  constexpr zx_koid_t kFirstChildKoid = 100u;
  constexpr size_t kChurnIterations = 500u;
  for (size_t i = 0; i < kChurnIterations; ++i) {
    const zx_koid_t child_koid = kFirstChildKoid + i;
    fuchsia::ui::observation::geometry::WatchResponse response;
    fuchsia::ui::observation::geometry::ViewTreeSnapshot snapshot;
    snapshot.mutable_views()->push_back(BuildViewDescriptor(1u, 0.0f, 0.0f, 10.0f));
    snapshot.mutable_views()->push_back(
        BuildViewDescriptor(child_koid, static_cast<float>(i), 1.0f, 5.0f));
    response.mutable_updates()->push_back(std::move(snapshot));
    DeliverWatchResponse(std::move(response));

    EXPECT_EQ(converter.cached_view_count_for_testing(), 2u);
  }

  for (size_t i = 0; i + 1 < kChurnIterations; ++i) {
    EXPECT_FALSE(converter.Convert(kFirstChildKoid + i, {1, 1}));
  }

  auto last_coord = converter.Convert(kFirstChildKoid + kChurnIterations - 1, {1, 2});
  ASSERT_TRUE(last_coord);
  EXPECT_FLOAT_EQ(last_coord->x, static_cast<float>(kChurnIterations - 1) + 1.0f);
  EXPECT_FLOAT_EQ(last_coord->y, 3.0f);
  EXPECT_EQ(converter.cached_view_count_for_testing(), 2u);
}

TEST_F(ViewCoordinateConverterTest, DiscardResponsesWithNoUpdates) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  auto response = BuildDefaultResponse();
  response.clear_updates();
  mock_registry_.SetWatchResponse(std::move(response));

  RunLoopUntilIdle();

  mock_registry_.ReturnWatchResponse();

  RunLoopUntilIdle();

  EXPECT_FALSE(converter.Convert(1u, {1, 1}));
}

TEST_F(ViewCoordinateConverterTest, PreservesCacheOnEmptyUpdatesWithoutError) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  int callback_count = 0;
  converter.RegisterCallback([&callback_count]() { ++callback_count; });

  DeliverWatchResponse(BuildDefaultResponse());
  ASSERT_TRUE(converter.Convert(2u, {1, 2}));
  EXPECT_EQ(callback_count, 1);

  fuchsia::ui::observation::geometry::WatchResponse unset_updates_response;
  DeliverWatchResponse(std::move(unset_updates_response));

  auto coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(coordinate);
  EXPECT_FLOAT_EQ(coordinate->x, 3.0f);
  EXPECT_FLOAT_EQ(coordinate->y, 4.0f);
  EXPECT_EQ(converter.cached_view_count_for_testing(), 2u);
  EXPECT_EQ(callback_count, 1);

  fuchsia::ui::observation::geometry::WatchResponse empty_updates_response;
  empty_updates_response.mutable_updates();
  DeliverWatchResponse(std::move(empty_updates_response));

  coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(coordinate);
  EXPECT_FLOAT_EQ(coordinate->x, 3.0f);
  EXPECT_FLOAT_EQ(coordinate->y, 4.0f);
  EXPECT_EQ(converter.cached_view_count_for_testing(), 2u);
  EXPECT_EQ(callback_count, 1);
}

TEST_F(ViewCoordinateConverterTest, ConvertsAngleZeroClientViewCoordinate) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  auto response = BuildDefaultResponse();
  mock_registry_.SetWatchResponse(std::move(response));

  RunLoopUntilIdle();

  mock_registry_.ReturnWatchResponse();

  RunLoopUntilIdle();

  auto coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(coordinate);
  EXPECT_FLOAT_EQ(coordinate->x, 3.0);
  EXPECT_FLOAT_EQ(coordinate->y, 4.0);
}

TEST_F(ViewCoordinateConverterTest, ConvertsAngleNinetyClientViewCoordinate) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  auto response = BuildDefaultResponse();
  response.mutable_updates()
      ->back()
      .mutable_views()
      ->back()
      .mutable_extent_in_context()
      ->angle_degrees = 90;
  mock_registry_.SetWatchResponse(std::move(response));

  RunLoopUntilIdle();

  mock_registry_.ReturnWatchResponse();

  RunLoopUntilIdle();

  auto coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(coordinate);
  EXPECT_FLOAT_EQ(coordinate->x, 4.0);
  EXPECT_FLOAT_EQ(coordinate->y, 1.0);
}

TEST_F(ViewCoordinateConverterTest, ConvertsAngleOneHundredAndEightyClientViewCoordinate) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  auto response = BuildDefaultResponse();
  response.mutable_updates()
      ->back()
      .mutable_views()
      ->back()
      .mutable_extent_in_context()
      ->angle_degrees = 180;
  mock_registry_.SetWatchResponse(std::move(response));

  RunLoopUntilIdle();

  mock_registry_.ReturnWatchResponse();

  RunLoopUntilIdle();

  auto coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(coordinate);
  EXPECT_FLOAT_EQ(coordinate->x, 1.0);
  EXPECT_FLOAT_EQ(coordinate->y, 0.0);
}

TEST_F(ViewCoordinateConverterTest, ConvertsAngleTwoHundredAndSeventyClientViewCoordinate) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  auto response = BuildDefaultResponse();
  response.mutable_updates()
      ->back()
      .mutable_views()
      ->back()
      .mutable_extent_in_context()
      ->angle_degrees = 270;
  mock_registry_.SetWatchResponse(std::move(response));

  RunLoopUntilIdle();

  mock_registry_.ReturnWatchResponse();

  RunLoopUntilIdle();

  auto coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(coordinate);
  EXPECT_FLOAT_EQ(coordinate->x, 0.0);
  EXPECT_FLOAT_EQ(coordinate->y, 3.0);
}

TEST_F(ViewCoordinateConverterTest, ConvertsClientViewWithScale) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  auto response = BuildDefaultResponse();

  // Set a different client view width and height (default = 5)  in  the context view. This results
  // in an implicit scaling factor that is applied. Thus, 10/ 5 = 2 -> new scaling factor.
  auto* extent =
      response.mutable_updates()->back().mutable_views()->back().mutable_extent_in_context();
  extent->width = 10.0;
  extent->height = 10.0;

  mock_registry_.SetWatchResponse(std::move(response));

  RunLoopUntilIdle();

  mock_registry_.ReturnWatchResponse();

  RunLoopUntilIdle();

  auto coordinate = converter.Convert(2u, {1, 2});
  ASSERT_TRUE(coordinate);
  EXPECT_FLOAT_EQ(coordinate->x, 4.0);
  EXPECT_FLOAT_EQ(coordinate->y, 6.0);
}

TEST_F(ViewCoordinateConverterTest, NotifiesRegisteredClientsAboutChangesInGeometry) {
  ViewCoordinateConverter converter = MakeConverter(context_provider_.context(), 1u);
  bool callback_called = false;
  converter.RegisterCallback([&callback_called]() { callback_called = true; });
  auto response = BuildDefaultResponse();
  mock_registry_.SetWatchResponse(std::move(response));

  RunLoopUntilIdle();

  EXPECT_FALSE(callback_called);
  mock_registry_.ReturnWatchResponse();

  RunLoopUntilIdle();

  EXPECT_TRUE(callback_called);
}

}  // namespace
}  // namespace accessibility_test
