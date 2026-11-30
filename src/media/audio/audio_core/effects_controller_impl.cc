// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/media/audio/audio_core/effects_controller_impl.h"

#include <lib/syslog/cpp/macros.h>

#include "src/media/audio/audio_core/audio_device_manager.h"

namespace media::audio {

EffectsControllerImpl::EffectsControllerImpl(Context& context) : context_(context) {}

fidl::InterfaceRequestHandler<fuchsia::media::audio::EffectsController>
EffectsControllerImpl::GetFidlRequestHandler() {
  return bindings_.GetHandler(this);
}

void EffectsControllerImpl::UpdateEffect(std::string effect_name, std::string message,
                                         UpdateEffectCallback callback) {
  // Effects named in the thermal config are owned by ThermalWatcher, so external clients can't
  // change them. UpdateEffectError is a strict enum with no access-denied value, so these
  // effects are reported as NOT_FOUND.
  for (const auto& state : context_.process_config().thermal_config().states()) {
    for (const auto& effect_config : state.effect_configs()) {
      if (effect_config.name() == effect_name) {
        FX_LOGS_FIRST_N(WARNING, 100)
            << "Rejecting external UpdateEffect for thermal-controlled effect '" << effect_name
            << "'";
        callback(fuchsia::media::audio::EffectsController_UpdateEffect_Result::WithErr(
            fuchsia::media::audio::UpdateEffectError::NOT_FOUND));
        return;
      }
    }
  }

  auto promise = context_.device_manager().UpdateEffect(effect_name, message);

  context_.threading_model().FidlDomain().executor()->schedule_task(
      promise.then([callback = std::move(callback)](
                       fpromise::result<void, fuchsia::media::audio::UpdateEffectError>& result) {
        if (result.is_ok()) {
          callback(fuchsia::media::audio::EffectsController_UpdateEffect_Result::WithResponse(
              fuchsia::media::audio::EffectsController_UpdateEffect_Response()));
        } else {
          callback(fuchsia::media::audio::EffectsController_UpdateEffect_Result::WithErr(
              result.take_error()));
        }
      }));
}

}  // namespace media::audio
