// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/trusted_flatland_factory.h"

#include <lib/async-loop/testing/cpp/real_loop.h>
#include <lib/fidl/cpp/client.h>
#include <lib/syslog/cpp/macros.h>

#include <array>
#include <optional>

#include <gtest/gtest.h>

#include "src/ui/scenic/lib/flatland/flatland_manager.h"
#include "src/ui/scenic/lib/flatland/tests/logging_event_loop.h"
#include "src/ui/scenic/lib/flatland/tests/mock_flatland_presenter.h"
#include "src/ui/scenic/lib/flatland/tests/mock_image_importer.h"
#include "src/ui/scenic/lib/utils/check_is_on_thread.h"

using flatland::FlatlandManager;
using flatland::LinkSystem;
using flatland::MockFlatlandPresenter;
using flatland::TrustedFlatlandFactoryImpl;
using flatland::UberStructSystem;
using ::testing::_;

namespace {

class TrustedFlatlandFactoryTest : public LoggingEventLoop, public ::testing::Test {
 public:
  TrustedFlatlandFactoryTest() : dispatcher_setter_(this->dispatcher(), this->dispatcher()) {}

  void SetUp() override {
    ::testing::Test::SetUp();

    mock_flatland_presenter_ = std::make_shared<::testing::StrictMock<MockFlatlandPresenter>>();
    EXPECT_CALL(*mock_flatland_presenter_, RemoveSession(_, _, _)).Times(::testing::AtLeast(0));
    ON_CALL(*mock_flatland_presenter_, ScheduleUpdateForSession(_, _, _, _, _, _, _))
        .WillByDefault(::testing::Invoke(
            [&](zx::time requested_presentation_time, scheduling::SchedulingIdPair id_pair,
                bool unsquashable, std::vector<zx::event> release_fences,
                std::vector<zx::counter> release_counters, std::vector<zx::counter> present_fences,
                bool schedule_asap) {}));

    const display::WireDisplayId kDisplayId = {.value = 1};
    static constexpr uint32_t kMaxDisplayLayersCount = 2;
    auto image_importer =
        std::make_shared<::testing::NiceMock<flatland::MockImageImporter>>(this->dispatcher());
    flatland_manager_ = std::make_shared<FlatlandManager>(
        this->dispatcher(), mock_flatland_presenter_, uber_struct_system_, link_system_,
        std::make_shared<display::Display>(kDisplayId, 640, 480, kMaxDisplayLayersCount),
        std::move(image_importer),
        /*register_view_focuser*/ [](auto...) {},
        /*register_view_ref_focused*/ [](auto...) {},
        /*register_touch_source*/ [](auto...) {},
        /*register_mouse_source*/ [](auto...) {},
        /*register_touch_source_v2*/ [](auto...) {},
        /*register_mouse_source_v2*/ [](auto...) {});

    factory_ = std::make_unique<TrustedFlatlandFactoryImpl>(flatland_manager_);
  }

  void TearDown() override {
    factory_.reset();
    flatland_manager_.reset();
    mock_flatland_presenter_.reset();
    flatland_clients_.clear();
    RunLoopUntilIdle();
    ::testing::Test::TearDown();
  }

 protected:
  utils::ScopedThreadDispatcherSetter dispatcher_setter_;
  std::unique_ptr<TrustedFlatlandFactoryImpl> factory_;
  std::shared_ptr<FlatlandManager> flatland_manager_;
  std::vector<fidl::Client<fuchsia_ui_composition::Flatland>> flatland_clients_;

 private:
  std::shared_ptr<MockFlatlandPresenter> mock_flatland_presenter_;
  const std::shared_ptr<UberStructSystem> uber_struct_system_ =
      std::make_shared<UberStructSystem>();
  const std::shared_ptr<LinkSystem> link_system_ =
      std::make_shared<LinkSystem>(uber_struct_system_->GetNextInstanceId());
};

}  // namespace

namespace flatland {

TEST_F(TrustedFlatlandFactoryTest, CreateFlatland) {
  // Check that no Flatland instances exist initially.
  EXPECT_EQ(flatland_manager_->GetSessionCount(), 0ul);

  // Create a client endpoint for the factory.
  auto endpoints = fidl::CreateEndpoints<fuchsia_ui_composition::TrustedFlatlandFactory>();
  ASSERT_TRUE(endpoints.is_ok());
  factory_->GetHandler()(std::move(endpoints->server));
  fidl::Client factory_client(std::move(endpoints->client), this->dispatcher());

  // Create a client endpoint for the Flatland instance.
  fuchsia_ui_composition::TrustedFlatlandConfig config;
  auto flatland_endpoints = fidl::CreateEndpoints<fuchsia_ui_composition::Flatland>();
  ASSERT_TRUE(flatland_endpoints.is_ok());

  // Call CreateFlatland on the factory.
  fuchsia_ui_composition::TrustedFlatlandFactoryCreateFlatlandRequest request;
  request.server_end() = std::move(flatland_endpoints->server);
  request.config() = std::move(config);
  factory_client->CreateFlatland(std::move(request)).Then([](auto& result) {
    ASSERT_TRUE(result.is_ok());
  });

  // Create the client immediately to keep the channel open.
  flatland_clients_.emplace_back(std::move(flatland_endpoints->client), this->dispatcher());
  EXPECT_TRUE(flatland_clients_.back().is_valid());

  RunLoopUntilIdle();

  // Check that a new Flatland instance was created and is still alive.
  EXPECT_EQ(flatland_manager_->GetSessionCount(), 1ul);

  auto session_ids = flatland_manager_->GetSessionIdsForTest();
  ASSERT_EQ(session_ids.size(), 1ul);

  // Assert that the Flatland instance is running on scenic's main thread.
  EXPECT_EQ(flatland_manager_->GetSessionDispatcherForTest(session_ids[0]), this->dispatcher());
}

TEST_F(TrustedFlatlandFactoryTest, ToInternalConfig) {
  auto expect_config = [](const FlatlandConfig& actual, const FlatlandConfig& expected) {
    EXPECT_EQ(actual.schedule_asap, expected.schedule_asap);
    EXPECT_EQ(actual.pass_acquire_fences, expected.pass_acquire_fences);
    EXPECT_EQ(actual.skips_present_credits, expected.skips_present_credits);
    EXPECT_EQ(actual.skips_on_frame_presented, expected.skips_on_frame_presented);
    EXPECT_EQ(actual.skips_on_next_frame_begin, expected.skips_on_next_frame_begin);
    EXPECT_EQ(actual.use_flatland2, expected.use_flatland2);
    EXPECT_EQ(actual.use_trusted_flatland_api, expected.use_trusted_flatland_api);
  };

  // All fields absent.
  {
    SCOPED_TRACE("all absent");
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    expect_config(TrustedFlatlandFactoryImpl::ToInternalConfig(config),
                  FlatlandConfig{.use_trusted_flatland_api = true});
  }

  // All fields explicitly false.
  {
    SCOPED_TRACE("all explicit false");
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.schedule_asap() = false;
    config.pass_acquire_fences() = false;
    config.skips_present_credits() = false;
    config.skips_on_frame_presented() = false;
    config.skips_on_next_frame_begin() = false;
    config.use_flatland2_api() = false;
    expect_config(TrustedFlatlandFactoryImpl::ToInternalConfig(config),
                  FlatlandConfig{.use_trusted_flatland_api = true});
  }

  // All fields true.
  {
    SCOPED_TRACE("all true");
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.schedule_asap() = true;
    config.pass_acquire_fences() = true;
    config.skips_present_credits() = true;
    config.skips_on_frame_presented() = true;
    config.skips_on_next_frame_begin() = true;
    config.use_flatland2_api() = true;
    expect_config(TrustedFlatlandFactoryImpl::ToInternalConfig(config),
                  FlatlandConfig{
                      .schedule_asap = true,
                      .pass_acquire_fences = true,
                      .skips_present_credits = true,
                      .skips_on_frame_presented = true,
                      .skips_on_next_frame_begin = true,
                      .use_flatland2 = true,
                      .use_trusted_flatland_api = true,
                  });
  }

  // Isolated single-field cases.
  {
    SCOPED_TRACE("schedule_asap only");
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.schedule_asap() = true;
    expect_config(TrustedFlatlandFactoryImpl::ToInternalConfig(config),
                  FlatlandConfig{.schedule_asap = true, .use_trusted_flatland_api = true});
  }
  {
    SCOPED_TRACE("pass_acquire_fences only");
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.pass_acquire_fences() = true;
    expect_config(TrustedFlatlandFactoryImpl::ToInternalConfig(config),
                  FlatlandConfig{.pass_acquire_fences = true, .use_trusted_flatland_api = true});
  }
  {
    SCOPED_TRACE("skips_present_credits only");
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.skips_present_credits() = true;
    // During soft transition, absent `skips_on_next_frame_begin` defaults to
    // `skips_present_credits`.
    expect_config(TrustedFlatlandFactoryImpl::ToInternalConfig(config),
                  FlatlandConfig{
                      .skips_present_credits = true,
                      .skips_on_next_frame_begin = true,
                      .use_trusted_flatland_api = true,
                  });
  }
  {
    SCOPED_TRACE("skips_on_frame_presented only");
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.skips_on_frame_presented() = true;
    expect_config(
        TrustedFlatlandFactoryImpl::ToInternalConfig(config),
        FlatlandConfig{.skips_on_frame_presented = true, .use_trusted_flatland_api = true});
  }
  {
    SCOPED_TRACE("skips_on_next_frame_begin only");
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.skips_on_next_frame_begin() = true;
    expect_config(
        TrustedFlatlandFactoryImpl::ToInternalConfig(config),
        FlatlandConfig{.skips_on_next_frame_begin = true, .use_trusted_flatland_api = true});
  }
  {
    SCOPED_TRACE("use_flatland2_api only");
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.use_flatland2_api() = true;
    expect_config(TrustedFlatlandFactoryImpl::ToInternalConfig(config),
                  FlatlandConfig{.use_flatland2 = true, .use_trusted_flatland_api = true});
  }

  // Explicit `skips_on_next_frame_begin = false` overrides the soft-transition default when
  // `skips_present_credits = true`.
  {
    SCOPED_TRACE("skips_present_credits true with explicit skips_on_next_frame_begin false");
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.skips_present_credits() = true;
    config.skips_on_next_frame_begin() = false;
    expect_config(TrustedFlatlandFactoryImpl::ToInternalConfig(config),
                  FlatlandConfig{
                      .skips_present_credits = true,
                      .skips_on_next_frame_begin = false,
                      .use_trusted_flatland_api = true,
                  });
  }
}

TEST_F(TrustedFlatlandFactoryTest, IsValidConfigSkipsOnNextFrameBeginValidation) {
  constexpr std::array<std::optional<bool>, 3> kValues = {std::nullopt, false, true};
  auto format_opt = [](std::optional<bool> v) {
    return v.has_value() ? (*v ? "true" : "false") : "absent";
  };

  for (std::optional<bool> skips_present_credits : kValues) {
    for (std::optional<bool> skips_on_next_frame_begin : kValues) {
      SCOPED_TRACE(::testing::Message()
                   << "skips_present_credits=" << format_opt(skips_present_credits)
                   << ", skips_on_next_frame_begin=" << format_opt(skips_on_next_frame_begin));
      fuchsia_ui_composition::TrustedFlatlandConfig config;
      if (skips_present_credits.has_value()) {
        config.skips_present_credits() = *skips_present_credits;
      }
      if (skips_on_next_frame_begin.has_value()) {
        config.skips_on_next_frame_begin() = *skips_on_next_frame_begin;
      }
      const bool expected_valid =
          !(skips_on_next_frame_begin.value_or(false) && !skips_present_credits.value_or(false));
      EXPECT_EQ(TrustedFlatlandFactoryImpl::IsValidConfig(config), expected_valid);
    }
  }
}

TEST_F(TrustedFlatlandFactoryTest,
       CreateFlatlandRejectsSkipsOnNextFrameBeginWithoutSkipsPresentCredits) {
  auto endpoints = fidl::CreateEndpoints<fuchsia_ui_composition::TrustedFlatlandFactory>();
  ASSERT_TRUE(endpoints.is_ok());
  factory_->GetHandler()(std::move(endpoints->server));
  fidl::Client factory_client(std::move(endpoints->client), this->dispatcher());

  // Case 1: `skips_present_credits` absent.
  {
    auto flatland_endpoints = fidl::CreateEndpoints<fuchsia_ui_composition::Flatland>();
    ASSERT_TRUE(flatland_endpoints.is_ok());
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.skips_on_next_frame_begin() = true;

    bool callback_ran = false;
    fuchsia_ui_composition::TrustedFlatlandFactoryCreateFlatlandRequest request;
    request.server_end() = std::move(flatland_endpoints->server);
    request.config() = std::move(config);
    factory_client->CreateFlatland(std::move(request)).Then([&callback_ran](auto& result) {
      callback_ran = true;
      ASSERT_TRUE(result.is_error());
      ASSERT_TRUE(result.error_value().is_domain_error());
      EXPECT_EQ(result.error_value().domain_error(),
                fuchsia_ui_composition::TrustedFlatlandFactoryError::kBadOperation);
    });

    RunLoopUntilIdle();
    EXPECT_TRUE(callback_ran);
    EXPECT_EQ(flatland_manager_->GetSessionCount(), 0ul);
  }

  // Case 2: `skips_present_credits` explicitly false.
  {
    auto flatland_endpoints = fidl::CreateEndpoints<fuchsia_ui_composition::Flatland>();
    ASSERT_TRUE(flatland_endpoints.is_ok());
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.skips_present_credits() = false;
    config.skips_on_next_frame_begin() = true;

    bool callback_ran = false;
    fuchsia_ui_composition::TrustedFlatlandFactoryCreateFlatlandRequest request;
    request.server_end() = std::move(flatland_endpoints->server);
    request.config() = std::move(config);
    factory_client->CreateFlatland(std::move(request)).Then([&callback_ran](auto& result) {
      callback_ran = true;
      ASSERT_TRUE(result.is_error());
      ASSERT_TRUE(result.error_value().is_domain_error());
      EXPECT_EQ(result.error_value().domain_error(),
                fuchsia_ui_composition::TrustedFlatlandFactoryError::kBadOperation);
    });

    RunLoopUntilIdle();
    EXPECT_TRUE(callback_ran);
    EXPECT_EQ(flatland_manager_->GetSessionCount(), 0ul);
  }
}

TEST_F(TrustedFlatlandFactoryTest,
       CreateFlatlandAcceptsValidSkipsOnNextFrameBeginWithSkipsPresentCredits) {
  auto endpoints = fidl::CreateEndpoints<fuchsia_ui_composition::TrustedFlatlandFactory>();
  ASSERT_TRUE(endpoints.is_ok());
  factory_->GetHandler()(std::move(endpoints->server));
  fidl::Client factory_client(std::move(endpoints->client), this->dispatcher());

  // Case 1: `skips_present_credits = true`, `skips_on_next_frame_begin = true`.
  {
    auto flatland_endpoints = fidl::CreateEndpoints<fuchsia_ui_composition::Flatland>();
    ASSERT_TRUE(flatland_endpoints.is_ok());
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.skips_present_credits() = true;
    config.skips_on_next_frame_begin() = true;

    bool callback_ran = false;
    fuchsia_ui_composition::TrustedFlatlandFactoryCreateFlatlandRequest request;
    request.server_end() = std::move(flatland_endpoints->server);
    request.config() = std::move(config);
    factory_client->CreateFlatland(std::move(request)).Then([&callback_ran](auto& result) {
      callback_ran = true;
      EXPECT_TRUE(result.is_ok());
    });

    flatland_clients_.emplace_back(std::move(flatland_endpoints->client), this->dispatcher());
    RunLoopUntilIdle();
    EXPECT_TRUE(callback_ran);
    EXPECT_EQ(flatland_manager_->GetSessionCount(), 1ul);
  }

  // Case 2: `skips_present_credits = true`, `skips_on_next_frame_begin = false`.
  {
    auto flatland_endpoints = fidl::CreateEndpoints<fuchsia_ui_composition::Flatland>();
    ASSERT_TRUE(flatland_endpoints.is_ok());
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.skips_present_credits() = true;
    config.skips_on_next_frame_begin() = false;

    bool callback_ran = false;
    fuchsia_ui_composition::TrustedFlatlandFactoryCreateFlatlandRequest request;
    request.server_end() = std::move(flatland_endpoints->server);
    request.config() = std::move(config);
    factory_client->CreateFlatland(std::move(request)).Then([&callback_ran](auto& result) {
      callback_ran = true;
      EXPECT_TRUE(result.is_ok());
    });

    flatland_clients_.emplace_back(std::move(flatland_endpoints->client), this->dispatcher());
    RunLoopUntilIdle();
    EXPECT_TRUE(callback_ran);
    EXPECT_EQ(flatland_manager_->GetSessionCount(), 2ul);
  }
}

}  // namespace flatland
