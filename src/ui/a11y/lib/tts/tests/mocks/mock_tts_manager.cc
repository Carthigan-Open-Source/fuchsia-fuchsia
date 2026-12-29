// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/a11y/lib/tts/tests/mocks/mock_tts_manager.h"

namespace accessibility_test {

fit::result<fuchsia_accessibility_tts::Error> MockTtsManager::OpenEngine(
    fidl::ServerEnd<fuchsia_accessibility_tts::Engine> engine_request) {
  fit::result<fuchsia_accessibility_tts::Error> result = fit::ok();
  if (engine_in_use_) {
    result = fit::error(fuchsia_accessibility_tts::Error::kBusy);
  }
  engine_in_use_ = true;
  CheckAndRunCallback();
  return result;
}

void MockTtsManager::SetEngineInUse(bool engine_in_use) { engine_in_use_ = engine_in_use; }

fit::result<fuchsia_accessibility_tts::Error> MockTtsManager::RegisterEngine(
    fidl::ClientEnd<fuchsia_accessibility_tts::Engine> engine) {
  fit::result<fuchsia_accessibility_tts::Error> result = fit::ok();
  if (engine_registered_) {
    result = fit::error(fuchsia_accessibility_tts::Error::kBusy);
  }
  engine_registered_ = true;
  CheckAndRunCallback();
  return result;
}

void MockTtsManager::SetEngineRegisered(bool engine_registered) {
  engine_registered_ = engine_registered;
}

void MockTtsManager::CheckAndRunCallback() {
  if (tts_engine_ready_callback_ && engine_in_use_ && engine_registered_) {
    tts_engine_ready_callback_();
    tts_engine_ready_callback_ = TTSEngineReadyCallback();
  }
}

void MockTtsManager::RegisterTTSEngineReadyCallback(
    a11y::TtsManager::TTSEngineReadyCallback callback) {
  tts_engine_ready_callback_ = std::move(callback);
  CheckAndRunCallback();
}

void MockTtsManager::UnregisterTTSEngineReadyCallback() {
  tts_engine_ready_callback_ = TTSEngineReadyCallback();
}

}  // namespace accessibility_test
