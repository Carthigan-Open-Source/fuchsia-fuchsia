// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_A11Y_LIB_TTS_TTS_MANAGER_H_
#define SRC_UI_A11Y_LIB_TTS_TTS_MANAGER_H_

#include <fidl/fuchsia.accessibility.tts/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/fit/function.h>
#include <lib/fit/result.h>
#include <lib/sys/cpp/component_context.h>

#include <optional>

namespace a11y {

// A class to intermediate interaction between speakers and Tts Engines.
//
// The Tts manager implements |fuchsia.accessibility.tts.TtsManager| and
// |fuchsia.accessibility.tts.EngineRegistry| interfaces. It registers a
// speaker (assistive technology wanting to produce speech output), as well as a
// Tts engine which is capable of producing the speech output.
// The speaker, after registration, calls methods defined by |fuchsia.accessibility.tts.Engine|,
// which are then forwarded to the registered Tts Engine.
//
// This class must be constructed and used on a single thread with an active default async
// dispatcher. `TtsManager::TtsManager()` enforces an active default dispatcher with `FX_CHECK`,
// and the FIDL bindings check single-dispatcher access at runtime in debug builds.
class TtsManager : public fidl::Server<fuchsia_accessibility_tts::TtsManager>,
                   public fidl::Server<fuchsia_accessibility_tts::EngineRegistry>,
                   public fidl::Server<fuchsia_accessibility_tts::Engine>,
                   public fidl::AsyncEventHandler<fuchsia_accessibility_tts::Engine> {
 public:
  using TTSEngineReadyCallback = fit::function<void()>;

  // On initialization, this class exposes the services defined in
  // |fuchsia.accessibility.tts.(TtsManager|EngineRegistry)|
  explicit TtsManager(sys::ComponentContext* startup_context);
  ~TtsManager() override;

  // Opens the TTS engine for a speaker. `engine_request` must satisfy `is_valid()` (`FX_CHECK`ed).
  // Returns `Error::kBusy` if already in use.
  virtual fit::result<fuchsia_accessibility_tts::Error> OpenEngine(
      fidl::ServerEnd<fuchsia_accessibility_tts::Engine> engine_request);

  // Unbinds `engine_binding_` if it's bound. Once this call returns, it's safe to call
  // `OpenEngine()` to open a new engine.
  void CloseEngine();

  // Registers a TTS engine for testing. `engine` must satisfy `is_valid()` (`FX_CHECK`ed).
  // Returns `Error::kBusy` if another engine is already registered.
  fit::result<fuchsia_accessibility_tts::Error> RegisterEngineForTesting(
      fidl::ClientEnd<fuchsia_accessibility_tts::Engine> engine);

  // Registers a callback that will be invoked once the TTS engine is ready to receive speak
  // requests.
  virtual void RegisterTTSEngineReadyCallback(TTSEngineReadyCallback callback);

  // Unregisters the currently registered callback (if any).
  virtual void UnregisterTTSEngineReadyCallback();

 private:
  // |fuchsia_accessibility_tts::TtsManager|
  void OpenEngine(OpenEngineRequest& request, OpenEngineCompleter::Sync& completer) override;

  // |fuchsia_accessibility_tts::EngineRegistry|
  void RegisterEngine(RegisterEngineRequest& request,
                      RegisterEngineCompleter::Sync& completer) override;

  // |fuchsia_accessibility_tts::Engine|
  void Enqueue(EnqueueRequest& request, EnqueueCompleter::Sync& completer) override;

  // |fuchsia_accessibility_tts::Engine|
  void Speak(SpeakCompleter::Sync& completer) override;

  // |fuchsia_accessibility_tts::Engine|
  void Cancel(CancelCompleter::Sync& completer) override;

  // |fidl::AsyncEventHandler<fuchsia_accessibility_tts::Engine>|
  void on_fidl_error(fidl::UnbindInfo error) override;

  // Executes TTS engine ready callback(s) if both engine and speaker are
  // connected.
  void CheckIfTtsEngineIsReadyAndRunCallback();

  // Unowned default async dispatcher captured at construction; must outlive `TtsManager`.
  async_dispatcher_t* dispatcher_ = nullptr;

  // Registered engine with this Tts manager. For now, only one engine is
  // allowed to be registered at a time.
  fidl::Client<fuchsia_accessibility_tts::Engine> engine_;

  // Callback that will be invoked once the TTS engine is ready to receive speak requests.
  TTSEngineReadyCallback tts_engine_ready_callback_;

  // Bindings to services implemented by this class. Declare last so bindings unbind before
  // sibling members are destroyed.
  fidl::ServerBindingGroup<fuchsia_accessibility_tts::TtsManager> manager_bindings_;
  fidl::ServerBindingGroup<fuchsia_accessibility_tts::EngineRegistry> registry_bindings_;
  std::optional<fidl::ServerBinding<fuchsia_accessibility_tts::Engine>> engine_binding_;
};

}  // namespace a11y

#endif  // SRC_UI_A11Y_LIB_TTS_TTS_MANAGER_H_
