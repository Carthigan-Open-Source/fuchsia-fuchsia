// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_A11Y_LIB_TTS_TESTS_MOCKS_MOCK_TTS_MANAGER_H_
#define SRC_UI_A11Y_LIB_TTS_TESTS_MOCKS_MOCK_TTS_MANAGER_H_

#include <fidl/fuchsia.accessibility.tts/cpp/fidl.h>
#include <lib/fit/result.h>

#include <map>
#include <optional>

#include "src/ui/a11y/lib/tts/tts_manager.h"

namespace accessibility_test {

class MockTtsManager : public a11y::TtsManager {
 public:
  explicit MockTtsManager(sys::ComponentContext* context) : TtsManager(context) {}
  ~MockTtsManager() override = default;

  // |a11y::TtsManager|
  fit::result<fuchsia_accessibility_tts::Error> OpenEngine(
      fidl::ServerEnd<fuchsia_accessibility_tts::Engine> engine_request) override;

  // Sets value of engine_in_use_.
  void SetEngineInUse(bool engine_in_use);

  fit::result<fuchsia_accessibility_tts::Error> RegisterEngine(
      fidl::ClientEnd<fuchsia_accessibility_tts::Engine> engine);

  // Sets value of engine_registered_.
  void SetEngineRegisered(bool engine_registered);

  // |a11y::TtsManager|
  void RegisterTTSEngineReadyCallback(a11y::TtsManager::TTSEngineReadyCallback callback) override;

  // |a11y::TtsManager|
  void UnregisterTTSEngineReadyCallback() override;

 private:
  using fidl::Server<fuchsia_accessibility_tts::EngineRegistry>::RegisterEngine;

  // Runs callback if engine and speaker are ready.
  void CheckAndRunCallback();

  // Callback invoked during |RegisterEngine()|.
  TTSEngineReadyCallback tts_engine_ready_callback_;

  // Indicates whether an engine has been registered.
  bool engine_registered_ = false;

  // Indicates whether a speaker is using the registered engine.
  bool engine_in_use_ = false;
};

}  // namespace accessibility_test

#endif  // SRC_UI_A11Y_LIB_TTS_TESTS_MOCKS_MOCK_TTS_MANAGER_H_
