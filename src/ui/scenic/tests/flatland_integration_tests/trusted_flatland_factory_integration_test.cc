// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <lib/async/default.h>
#include <lib/syslog/cpp/macros.h>

#include <optional>

#include <zxtest/zxtest.h>

#include "src/ui/scenic/tests/utils/blocking_present.h"
#include "src/ui/scenic/tests/utils/scenic_ctf_test_base.h"

namespace integration_tests {

namespace {

struct TestParameters {
  std::string test_name;
  fuchsia_ui_composition::TrustedFlatlandConfig config;

  // Constructor for gtest value-parameterized tests.
  TestParameters(std::string name, fuchsia_ui_composition::TrustedFlatlandConfig cfg)
      : test_name(std::move(name)), config(std::move(cfg)) {}

  // Copy constructor for gtest value-parameterized tests.
  // A user-defined copy constructor is needed because TrustedFlatlandConfig is not copyable.
  TestParameters(const TestParameters& other)
      : test_name(other.test_name), config(CopyConfig(other.config)) {}

 private:
  // `TrustedFlatlandConfig` is a FIDL `resource table`, so it can't be copied even though it
  // currently doesn't contain any handle types (there is no equivalent to `fidl::Clone` for natural
  // resource types).
  static fuchsia_ui_composition::TrustedFlatlandConfig CopyConfig(
      const fuchsia_ui_composition::TrustedFlatlandConfig& other) {
    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.schedule_asap() = other.schedule_asap();
    config.pass_acquire_fences() = other.pass_acquire_fences();
    config.skips_present_credits() = other.skips_present_credits();
    config.skips_on_frame_presented() = other.skips_on_frame_presented();
    config.use_flatland2_api() = other.use_flatland2_api();
    config.skips_on_next_frame_begin() = other.skips_on_next_frame_begin();
    return config;

    // This will break if another field is added to `TrustedFlatlandConfig`, to notify us that this
    // function needs updating.
    static_assert(sizeof(fuchsia_ui_composition::TrustedFlatlandConfig) ==
                  6 * sizeof(std::optional<bool>));
  }
};

fuchsia_ui_composition::TrustedFlatlandConfig ScheduleAsapConfig() {
  fuchsia_ui_composition::TrustedFlatlandConfig config;
  config.schedule_asap() = true;
  return config;
}

fuchsia_ui_composition::TrustedFlatlandConfig DirectAcquireFencesConfig() {
  fuchsia_ui_composition::TrustedFlatlandConfig config;
  config.pass_acquire_fences() = true;
  return config;
}

fuchsia_ui_composition::TrustedFlatlandConfig UseFlatland2Config() {
  fuchsia_ui_composition::TrustedFlatlandConfig config;
  config.use_flatland2_api() = true;
  return config;
}

fuchsia_ui_composition::TrustedFlatlandConfig AllOptionsConfig() {
  fuchsia_ui_composition::TrustedFlatlandConfig config;
  config.schedule_asap() = true;
  config.pass_acquire_fences() = true;
  config.use_flatland2_api() = true;
  return config;
}

}  // namespace

// Test fixture that sets up an environment with a Scenic we can connect to.
class TrustedFlatlandFactoryIntegrationTest : public ScenicCtfTest {
 protected:
  void SetUp() override {
    ScenicCtfTest::SetUp();
    factory_ = ConnectSyncIntoRealm<fuchsia_ui_composition::TrustedFlatlandFactory>();
  }

  fidl::SyncClient<fuchsia_ui_composition::TrustedFlatlandFactory> factory_;
};

class TrustedFlatlandFactoryParameterizedIntegrationTest
    : public TrustedFlatlandFactoryIntegrationTest,
      public zxtest::WithParamInterface<TestParameters> {};

TEST_P(TrustedFlatlandFactoryParameterizedIntegrationTest, CreateFlatland) {
  auto param = GetParam();

  auto [flatland_client_end, flatland_server_end] =
      fidl::CreateEndpoints<fuchsia_ui_composition::Flatland>().value();

  FlatlandClientWithEventHandler flatland(std::move(flatland_client_end), this->dispatcher());

  auto result = factory_->CreateFlatland(
      {{.server_end = std::move(flatland_server_end), .config = std::move(param.config)}});
  ASSERT_TRUE(result.is_ok());

  // Do a trivial operation to ensure the Flatland channel is usable.
  auto clear_result = flatland->Clear();
  ASSERT_TRUE(clear_result.is_ok());
  BlockingPresent(this, flatland);
}

INSTANTIATE_TEST_SUITE_P(
    TrustedFlatlandFactoryIntegrationTestWithParams,
    TrustedFlatlandFactoryParameterizedIntegrationTest,
    zxtest::Values(TestParameters("DefaultConfig", {}),
                   TestParameters("ScheduleAsap", ScheduleAsapConfig()),
                   TestParameters("DirectAcquireFences", DirectAcquireFencesConfig()),
                   TestParameters("UseFlatland2", UseFlatland2Config()),
                   TestParameters("AllOptions", AllOptionsConfig())),
    [](const zxtest::TestParamInfo<TestParameters>& info) { return info.param.test_name; });

TEST_F(TrustedFlatlandFactoryIntegrationTest,
       CreateFlatlandRejectsSkipsOnNextFrameBeginWithoutSkipsPresentCredits) {
  // Absent `skips_present_credits`.
  {
    auto [flatland_client_end, flatland_server_end] =
        fidl::CreateEndpoints<fuchsia_ui_composition::Flatland>().value();
    std::optional<fidl::UnbindInfo> unbind_info;
    FlatlandClientWithEventHandler flatland(std::move(flatland_client_end), this->dispatcher());
    flatland.set_on_close([&unbind_info](fidl::UnbindInfo info) { unbind_info = info; });

    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.skips_on_next_frame_begin() = true;

    auto result = factory_->CreateFlatland(
        {{.server_end = std::move(flatland_server_end), .config = std::move(config)}});
    ASSERT_TRUE(result.is_error());
    ASSERT_TRUE(result.error_value().is_domain_error());
    EXPECT_EQ(result.error_value().domain_error(),
              fuchsia_ui_composition::TrustedFlatlandFactoryError::kBadOperation);

    RunLoopUntil([&unbind_info] { return unbind_info.has_value(); });
    EXPECT_TRUE(unbind_info->is_peer_closed());
  }

  // Explicitly false `skips_present_credits`.
  {
    auto [flatland_client_end, flatland_server_end] =
        fidl::CreateEndpoints<fuchsia_ui_composition::Flatland>().value();
    std::optional<fidl::UnbindInfo> unbind_info;
    FlatlandClientWithEventHandler flatland(std::move(flatland_client_end), this->dispatcher());
    flatland.set_on_close([&unbind_info](fidl::UnbindInfo info) { unbind_info = info; });

    fuchsia_ui_composition::TrustedFlatlandConfig config;
    config.skips_present_credits() = false;
    config.skips_on_next_frame_begin() = true;

    auto result = factory_->CreateFlatland(
        {{.server_end = std::move(flatland_server_end), .config = std::move(config)}});
    ASSERT_TRUE(result.is_error());
    ASSERT_TRUE(result.error_value().is_domain_error());
    EXPECT_EQ(result.error_value().domain_error(),
              fuchsia_ui_composition::TrustedFlatlandFactoryError::kBadOperation);

    RunLoopUntil([&unbind_info] { return unbind_info.has_value(); });
    EXPECT_TRUE(unbind_info->is_peer_closed());
  }
}

TEST_F(TrustedFlatlandFactoryIntegrationTest, SkipsPresentCreditsStillReceivesOnNextFrameBegin) {
  auto [flatland_client_end, flatland_server_end] =
      fidl::CreateEndpoints<fuchsia_ui_composition::Flatland>().value();
  size_t received_on_next_frame_begin_count = 0;
  size_t presents_presented = 0;
  FlatlandClientWithEventHandler flatland(std::move(flatland_client_end), this->dispatcher());
  flatland.set_on_next_frame_begin(
      [&received_on_next_frame_begin_count](
          FlatlandClientWithEventHandler::OnNextFrameBeginEvent& event) {
        ++received_on_next_frame_begin_count;
        EXPECT_FALSE(event.values().additional_present_credits().has_value());
        ASSERT_TRUE(event.values().future_presentation_infos().has_value());
        EXPECT_FALSE(event.values().future_presentation_infos()->empty());
      });
  flatland.set_on_frame_presented(
      [&presents_presented](FlatlandClientWithEventHandler::OnFramePresentedEvent& event) {
        presents_presented += event.frame_presented_info().presentation_infos().size();
      });

  fuchsia_ui_composition::TrustedFlatlandConfig config;
  config.skips_present_credits() = true;

  auto result = factory_->CreateFlatland(
      {{.server_end = std::move(flatland_server_end), .config = std::move(config)}});
  ASSERT_TRUE(result.is_ok());

  // Two back-to-back unsquashable `Present()` calls succeed without waiting for present credits
  // (exceeding the initial 1-credit budget of a normal session), and Scenic still delivers
  // `OnNextFrameBegin` with `future_presentation_infos` populated and `additional_present_credits`
  // omitted.
  for (int i = 0; i < 2; ++i) {
    fuchsia_ui_composition::PresentArgs present_args;
    present_args.unsquashable(true);
    ASSERT_TRUE(flatland->Clear().is_ok());
    ASSERT_TRUE(flatland->Present(std::move(present_args)).is_ok());
  }

  RunLoopUntil([&presents_presented, &received_on_next_frame_begin_count] {
    return presents_presented >= 2 && received_on_next_frame_begin_count >= 1;
  });

  EXPECT_TRUE(flatland.is_bound());
}

TEST_F(TrustedFlatlandFactoryIntegrationTest, SkipsOnNextFrameBeginSuppressesEvent) {
  auto [flatland_client_end, flatland_server_end] =
      fidl::CreateEndpoints<fuchsia_ui_composition::Flatland>().value();
  uint32_t frames_presented = 0;
  FlatlandClientWithEventHandler flatland(std::move(flatland_client_end), this->dispatcher());
  flatland.set_on_next_frame_begin([](auto&) { FAIL("Unexpected OnNextFrameBegin event"); });
  flatland.set_on_frame_presented([&frames_presented](auto&) { ++frames_presented; });

  fuchsia_ui_composition::TrustedFlatlandConfig config;
  config.skips_present_credits() = true;
  config.skips_on_next_frame_begin() = true;

  auto result = factory_->CreateFlatland(
      {{.server_end = std::move(flatland_server_end), .config = std::move(config)}});
  ASSERT_TRUE(result.is_ok());

  for (uint32_t expected_frames = 1; expected_frames <= 2; ++expected_frames) {
    ASSERT_TRUE(flatland->Clear().is_ok());
    fuchsia_ui_composition::PresentArgs present_args;
    present_args.unsquashable(true);
    ASSERT_TRUE(flatland->Present(std::move(present_args)).is_ok());
    RunLoopUntil(
        [&frames_presented, expected_frames] { return frames_presented == expected_frames; });
  }

  RunLoopUntilIdle();
  EXPECT_TRUE(flatland.is_bound());
}

}  // namespace integration_tests
