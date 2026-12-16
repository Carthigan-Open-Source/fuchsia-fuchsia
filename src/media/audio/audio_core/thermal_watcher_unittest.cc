// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/media/audio/audio_core/thermal_watcher.h"

#include <lib/sys/cpp/testing/component_context_provider.h>

#include <cstdint>
#include <memory>
#include <string>
#include <utility>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/media/audio/audio_core/audio_device_manager.h"
#include "src/media/audio/audio_core/context.h"
#include "src/media/audio/audio_core/device_id.h"
#include "src/media/audio/audio_core/testing/fake_audio_device.h"
#include "src/media/audio/audio_core/testing/fake_plug_detector.h"
#include "src/media/audio/audio_core/testing/threading_model_fixture.h"
#include "src/media/audio/audio_core/thermal_config.h"

namespace media::audio {

namespace {

const auto kDeviceIdString = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const auto kDeviceIdUnique = DeviceUniqueIdFromString(kDeviceIdString).take_value();
const auto kDefaultVolumeCurve = VolumeCurve::DefaultForMinGain(-160.0f);

class RecordingAudioOutput : public testing::FakeAudioOutput {
 public:
  explicit RecordingAudioOutput(Context& context)
      : testing::FakeAudioOutput(context.process_config().device_config(),
                                 &context.threading_model(), &context.device_manager(),
                                 &context.link_matrix(), context.clock_factory()) {}

  void set_next_result(fpromise::result<void, fuchsia::media::audio::UpdateEffectError> result) {
    next_result_ = result;
  }

  const std::vector<std::pair<std::string, std::string>>& updates() const { return updates_; }
  void clear_updates() { updates_.clear(); }

  fuchsia::media::AudioDeviceInfo GetDeviceInfo() const override { return {}; }
  fpromise::promise<void, zx_status_t> Startup() override {
    return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
  }
  fpromise::promise<void> Shutdown() override { return fpromise::make_ok_promise(); }
  fpromise::promise<void, fuchsia::media::audio::UpdateEffectError> UpdateEffect(
      const std::string& instance_name, const std::string& config) override {
    updates_.emplace_back(instance_name, config);
    return fpromise::make_result_promise(next_result_);
  }

 private:
  std::vector<std::pair<std::string, std::string>> updates_;
  fpromise::result<void, fuchsia::media::audio::UpdateEffectError> next_result_ = fpromise::ok();
};

ProcessConfig BuildTwoThermalStatesConfig() {
  ThermalConfig::EffectConfig effect0_config0{"my_eq", "initial_config0"};
  ThermalConfig::EffectConfig effect0_config1{"my_eq", "second_config0"};
  ThermalConfig::EffectConfig effect1_config0{"my_reverb", "initial_config1"};
  ThermalConfig::EffectConfig effect1_config1{"my_reverb", "second_config1"};

  auto thermal_state0 = ThermalConfig::State(0, {effect0_config0, effect1_config0});
  auto thermal_state1 = ThermalConfig::State(1, {effect0_config1, effect1_config1});

  return ProcessConfigBuilder()
      .SetDefaultVolumeCurve(kDefaultVolumeCurve)
      .AddDeviceProfile(
          {std::vector<audio_stream_unique_id_t>{kDeviceIdUnique},
           DeviceConfig::OutputDeviceProfile(
               /*eligible_for_loopback=*/true, /*supported_usages=*/{}, kDefaultVolumeCurve,
               /*independent_volume_control=*/false,
               PipelineConfig(PipelineConfig::MixGroup{
                   .name = "linearize",
                   .input_streams = {RenderUsage::BACKGROUND, RenderUsage::MEDIA},
                   .effects_v1 =
                       {
                           PipelineConfig::EffectV1{
                               .lib_name = "my_effects.so",
                               .effect_name = "equalizer",
                               .instance_name = "my_eq",
                               .effect_config = "initial_config0",
                               .output_channels = 1,
                           },
                           PipelineConfig::EffectV1{
                               .lib_name = "my_effects.so",
                               .effect_name = "reverb",
                               .instance_name = "my_reverb",
                               .effect_config = "initial_config1",
                               .output_channels = 1,
                           },
                       },
                   .inputs = {},
                   .loopback = true,
                   .output_rate = 48000,
                   .output_channels = 1}),
               /*driver_gain_db=*/0.0, /*software_gain_db=*/0.0)})
      .AddThermalConfigState(std::move(thermal_state0))
      .AddThermalConfigState(std::move(thermal_state1))
      .Build();
}

}  // namespace

class ThermalWatcherTest : public gtest::TestLoopFixture {
 protected:
  void SetUp() override { TestLoopFixture::SetUp(); }

  std::unique_ptr<Context> CreateContext(ProcessConfig process_config) {
    auto threading_model = std::make_unique<testing::TestThreadingModel>(&test_loop());
    auto& provider = component_context_providers_.emplace_back(
        std::make_unique<sys::testing::ComponentContextProvider>());
    auto plug_detector = std::make_unique<testing::FakePlugDetector>();
    return Context::Create(std::move(threading_model), provider->TakeContext(),
                           std::move(plug_detector), std::move(process_config),
                           std::make_shared<AudioCoreClockFactory>());
  }

  std::shared_ptr<RecordingAudioOutput> AddActiveDevice(Context& context) {
    auto device = std::make_shared<RecordingAudioOutput>(context);
    context.device_manager().AddDevice(device);
    RunLoopUntilIdle();
    context.device_manager().ActivateDevice(device);
    RunLoopUntilIdle();
    return device;
  }

 private:
  std::vector<std::unique_ptr<sys::testing::ComponentContextProvider>> component_context_providers_;
};

// These tests cover thermal config loading and in-process SetThermalState effect updates via
// AudioDeviceManager::UpdateEffect. End-to-end fuchsia::thermal::ClientStateWatcher FIDL delivery
// is covered by audio_core_thermal_tests using HermeticAudioRealm.
//
// For a config that specifies no thermal states, we don't even create a thermal watcher.
TEST_F(ThermalWatcherTest, NoWatcherIfNoConfig) {
  auto empty_context =
      CreateContext(ProcessConfig::Builder().SetDefaultVolumeCurve(kDefaultVolumeCurve).Build());
  auto watcher = ThermalWatcher::CreateAndWatch(*empty_context);

  EXPECT_EQ(empty_context->process_config().thermal_config().states().size(), 0u);
  EXPECT_EQ(watcher, nullptr);
}

TEST_F(ThermalWatcherTest, MultipleStatesAndEffects) {
  auto context = CreateContext(BuildTwoThermalStatesConfig());

  const auto& thermal_config = context->process_config().thermal_config();
  EXPECT_EQ(thermal_config.states().size(), 2u);

  EXPECT_EQ(thermal_config.states()[0].thermal_state_number(), 0u);
  EXPECT_EQ(thermal_config.states()[0].effect_configs().size(), 2u);
  EXPECT_EQ(thermal_config.states()[0].effect_configs()[0].name(), "my_eq");
  EXPECT_EQ(thermal_config.states()[0].effect_configs()[0].config_string(), "initial_config0");
  EXPECT_EQ(thermal_config.states()[0].effect_configs()[1].name(), "my_reverb");
  EXPECT_EQ(thermal_config.states()[0].effect_configs()[1].config_string(), "initial_config1");

  EXPECT_EQ(thermal_config.states()[1].thermal_state_number(), 1u);
  EXPECT_EQ(thermal_config.states()[1].effect_configs().size(), 2u);
  EXPECT_EQ(thermal_config.states()[1].effect_configs()[0].name(), "my_eq");
  EXPECT_EQ(thermal_config.states()[1].effect_configs()[0].config_string(), "second_config0");
  EXPECT_EQ(thermal_config.states()[1].effect_configs()[1].name(), "my_reverb");
  EXPECT_EQ(thermal_config.states()[1].effect_configs()[1].config_string(), "second_config1");

  auto watcher = ThermalWatcher::CreateAndWatch(*context);
  EXPECT_NE(watcher, nullptr);
}

TEST_F(ThermalWatcherTest, SetThermalStateUpdatesEffects) {
  auto context = CreateContext(BuildTwoThermalStatesConfig());
  auto device = AddActiveDevice(*context);
  auto watcher = ThermalWatcher::CreateAndWatch(*context);
  ASSERT_NE(watcher, nullptr);

  watcher->SetThermalState(1);
  RunLoopUntilIdle();

  ASSERT_EQ(device->updates().size(), 2u);
  EXPECT_EQ(device->updates()[0],
            std::make_pair(std::string("my_eq"), std::string("second_config0")));
  EXPECT_EQ(device->updates()[1],
            std::make_pair(std::string("my_reverb"), std::string("second_config1")));

  // Repeating the same state should be a no-op.
  device->clear_updates();
  watcher->SetThermalState(1);
  RunLoopUntilIdle();
  EXPECT_TRUE(device->updates().empty());

  // Transitioning back to state 0 restores the initial configs.
  watcher->SetThermalState(0);
  RunLoopUntilIdle();

  ASSERT_EQ(device->updates().size(), 2u);
  EXPECT_EQ(device->updates()[0],
            std::make_pair(std::string("my_eq"), std::string("initial_config0")));
  EXPECT_EQ(device->updates()[1],
            std::make_pair(std::string("my_reverb"), std::string("initial_config1")));
}

TEST_F(ThermalWatcherTest, SetThermalStateHandlesUpdateErrors) {
  auto context = CreateContext(BuildTwoThermalStatesConfig());
  auto device = AddActiveDevice(*context);
  auto watcher = ThermalWatcher::CreateAndWatch(*context);
  ASSERT_NE(watcher, nullptr);

  device->set_next_result(fpromise::error(fuchsia::media::audio::UpdateEffectError::NOT_FOUND));
  watcher->SetThermalState(1);
  RunLoopUntilIdle();
  EXPECT_EQ(device->updates().size(), 2u);

  device->clear_updates();
  device->set_next_result(
      fpromise::error(fuchsia::media::audio::UpdateEffectError::INVALID_CONFIG));
  watcher->SetThermalState(0);
  RunLoopUntilIdle();
  EXPECT_EQ(device->updates().size(), 2u);

  // Subsequent state transitions should still be processed after errors.
  device->clear_updates();
  device->set_next_result(fpromise::ok());
  watcher->SetThermalState(1);
  RunLoopUntilIdle();

  ASSERT_EQ(device->updates().size(), 2u);
  EXPECT_EQ(device->updates()[0],
            std::make_pair(std::string("my_eq"), std::string("second_config0")));
  EXPECT_EQ(device->updates()[1],
            std::make_pair(std::string("my_reverb"), std::string("second_config1")));
}

TEST_F(ThermalWatcherTest, DeviceActivatedAfterStateChangeGetsThermalConfigs) {
  auto context = CreateContext(BuildTwoThermalStatesConfig());
  auto watcher = ThermalWatcher::CreateAndWatch(*context);
  ASSERT_NE(watcher, nullptr);

  watcher->SetThermalState(1);
  RunLoopUntilIdle();

  auto device = AddActiveDevice(*context);
  EXPECT_THAT(device->updates(),
              ::testing::UnorderedElementsAre(
                  std::make_pair(std::string("my_eq"), std::string("second_config0")),
                  std::make_pair(std::string("my_reverb"), std::string("second_config1"))));
}

}  // namespace media::audio
