// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/media/audio/audio_core/effects_controller_impl.h"

#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/media/audio/audio_core/audio_device_manager.h"
#include "src/media/audio/audio_core/testing/fake_audio_device.h"
#include "src/media/audio/audio_core/testing/threading_model_fixture.h"

namespace media::audio {
namespace {

const auto kDefaultVolumeCurve = VolumeCurve::DefaultForMinGain(-160.0f);

class RecordingTestDevice : public testing::FakeAudioOutput {
 public:
  explicit RecordingTestDevice(Context& context)
      : testing::FakeAudioOutput(context.process_config().device_config(),
                                 &context.threading_model(), &context.device_manager(),
                                 &context.link_matrix(), context.clock_factory()) {}

  const std::vector<std::pair<std::string, std::string>>& updates() const { return updates_; }

  fuchsia::media::AudioDeviceInfo GetDeviceInfo() const override { return {}; }
  fpromise::promise<void, zx_status_t> Startup() override {
    return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
  }
  fpromise::promise<void> Shutdown() override { return fpromise::make_ok_promise(); }
  fpromise::promise<void, fuchsia::media::audio::UpdateEffectError> UpdateEffect(
      const std::string& instance_name, const std::string& config) override {
    updates_.emplace_back(instance_name, config);
    return fpromise::make_result_promise<void, fuchsia::media::audio::UpdateEffectError>(
        fpromise::ok());
  }

 private:
  std::vector<std::pair<std::string, std::string>> updates_;
};

ProcessConfig BuildProcessConfigWithThermalStates() {
  ThermalConfig::EffectConfig thermal_eq_0{"thermal_eq", R"({"gain_db": 0})"};
  ThermalConfig::EffectConfig thermal_eq_1{"thermal_eq", R"({"gain_db": -6})"};
  ThermalConfig::EffectConfig thermal_comp_0{"thermal_comp", R"({"ratio": 1})"};
  ThermalConfig::EffectConfig thermal_comp_1{"thermal_comp", R"({"ratio": 2})"};

  return ProcessConfigBuilder()
      .SetDefaultVolumeCurve(kDefaultVolumeCurve)
      .AddThermalConfigState(ThermalConfig::State(0, {thermal_eq_0, thermal_comp_0}))
      .AddThermalConfigState(ThermalConfig::State(1, {thermal_eq_1, thermal_comp_1}))
      .Build();
}

class EffectsControllerImplTest : public testing::ThreadingModelFixture {
 protected:
  EffectsControllerImplTest()
      : testing::ThreadingModelFixture(BuildProcessConfigWithThermalStates()) {}

  std::shared_ptr<RecordingTestDevice> AddActiveDevice() {
    auto device = std::make_shared<RecordingTestDevice>(context());
    context().device_manager().AddDevice(device);
    RunLoopUntilIdle();
    context().device_manager().ActivateDevice(device);
    RunLoopUntilIdle();
    return device;
  }
};

TEST_F(EffectsControllerImplTest, RejectsThermalControlledEffects) {
  auto device = AddActiveDevice();

  EffectsControllerImpl controller(context());
  fuchsia::media::audio::EffectsControllerPtr client;
  controller.GetFidlRequestHandler()(client.NewRequest(dispatcher()));

  std::optional<fuchsia::media::audio::EffectsController_UpdateEffect_Result> result1;
  client->UpdateEffect("thermal_eq", R"({"gain_db": 0})",
                       [&result1](auto res) { result1 = std::move(res); });

  std::optional<fuchsia::media::audio::EffectsController_UpdateEffect_Result> result2;
  client->UpdateEffect("thermal_comp", R"({"ratio": 1})",
                       [&result2](auto res) { result2 = std::move(res); });

  RunLoopUntilIdle();

  ASSERT_TRUE(result1.has_value());
  ASSERT_TRUE(result1->is_err());
  EXPECT_EQ(result1->err(), fuchsia::media::audio::UpdateEffectError::NOT_FOUND);

  ASSERT_TRUE(result2.has_value());
  ASSERT_TRUE(result2->is_err());
  EXPECT_EQ(result2->err(), fuchsia::media::audio::UpdateEffectError::NOT_FOUND);

  EXPECT_TRUE(device->updates().empty());
}

TEST_F(EffectsControllerImplTest, AllowsNonThermalEffects) {
  auto device = AddActiveDevice();

  EffectsControllerImpl controller(context());
  fuchsia::media::audio::EffectsControllerPtr client;
  controller.GetFidlRequestHandler()(client.NewRequest(dispatcher()));

  std::optional<fuchsia::media::audio::EffectsController_UpdateEffect_Result> result;
  client->UpdateEffect("user_eq", R"({"gain_db": -3})",
                       [&result](auto res) { result = std::move(res); });
  RunLoopUntilIdle();

  ASSERT_TRUE(result.has_value());
  EXPECT_TRUE(result->is_response());

  ASSERT_EQ(device->updates().size(), 1u);
  EXPECT_EQ(device->updates()[0].first, "user_eq");
  EXPECT_EQ(device->updates()[0].second, R"({"gain_db": -3})");
}

}  // namespace
}  // namespace media::audio
