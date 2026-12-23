// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/a11y/lib/tts/tts_manager.h"

#include <lib/async/default.h>
#include <lib/syslog/cpp/macros.h>

namespace a11y {
namespace {

// Forwards the result of an engine call (`Enqueue()` or `Speak()`) to the speaker's async
// completer. Callers use `ThenExactlyOnce()` capturing only the moved async completer (without
// `this`) so `on_fidl_error()` resetting `engine_` before a queued error task runs does not abandon
// live completers. Local unbind or dispatcher shutdown closes `engine_binding_` with
// `ZX_ERR_CANCELED`, whereas backend framework errors return `Error::kBadState` so
// `engine_binding_` stays open for a replacement engine.
template <typename Completer, typename Result>
void ForwardEngineResult(Completer completer, const Result& result) {
  if (result.is_ok()) {
    completer.Reply(fit::ok());
  } else if (result.error_value().is_domain_error()) {
    completer.Reply(fit::error(result.error_value().domain_error()));
  } else if (result.error_value().framework_error().reason() == fidl::Reason::kUnbind ||
             result.error_value().framework_error().is_dispatcher_shutdown()) {
    completer.Close(ZX_ERR_CANCELED);
  } else {
    completer.Reply(fit::error(fuchsia_accessibility_tts::Error::kBadState));
  }
}

}  // namespace

TtsManager::TtsManager(sys::ComponentContext* startup_context)
    : dispatcher_(async_get_default_dispatcher()) {
  FX_CHECK(startup_context);
  FX_CHECK(dispatcher_);

  startup_context->outgoing()->AddProtocol<fuchsia_accessibility_tts::TtsManager>(
      manager_bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure));
  startup_context->outgoing()->AddProtocol<fuchsia_accessibility_tts::EngineRegistry>(
      registry_bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure));
}

TtsManager::~TtsManager() = default;

fit::result<fuchsia_accessibility_tts::Error> TtsManager::OpenEngine(
    fidl::ServerEnd<fuchsia_accessibility_tts::Engine> engine_request) {
  FX_CHECK(engine_request.is_valid());
  if (engine_binding_.has_value()) {
    // The engine is in use by another speaker.
    return fit::error(fuchsia_accessibility_tts::Error::kBusy);
  }
  engine_binding_.emplace(dispatcher_, std::move(engine_request), this,
                          [this](fidl::UnbindInfo) { engine_binding_.reset(); });
  CheckIfTtsEngineIsReadyAndRunCallback();
  return fit::ok();
}

void TtsManager::OpenEngine(OpenEngineRequest& request, OpenEngineCompleter::Sync& completer) {
  completer.Reply(OpenEngine(std::move(request.engine_request())));
}

void TtsManager::CloseEngine() { engine_binding_.reset(); }

fit::result<fuchsia_accessibility_tts::Error> TtsManager::RegisterEngineForTesting(
    fidl::ClientEnd<fuchsia_accessibility_tts::Engine> engine) {
  FX_CHECK(engine.is_valid());
  if (engine_.is_valid()) {
    // There is already an engine registered.
    return fit::error(fuchsia_accessibility_tts::Error::kBusy);
  }
  engine_.Bind(std::move(engine), dispatcher_, this);
  CheckIfTtsEngineIsReadyAndRunCallback();
  return fit::ok();
}

void TtsManager::RegisterEngine(RegisterEngineRequest& request,
                                RegisterEngineCompleter::Sync& completer) {
  completer.Reply(RegisterEngineForTesting(std::move(request.engine())));
}

void TtsManager::Enqueue(EnqueueRequest& request, EnqueueCompleter::Sync& completer) {
  if (!engine_.is_valid()) {
    completer.Reply(fit::error(fuchsia_accessibility_tts::Error::kBadState));
    return;
  }
  engine_->Enqueue(request).ThenExactlyOnce(
      [completer = completer.ToAsync()](
          fidl::Result<fuchsia_accessibility_tts::Engine::Enqueue>& result) mutable {
        ForwardEngineResult(std::move(completer), result);
      });
}

void TtsManager::CheckIfTtsEngineIsReadyAndRunCallback() {
  if (!engine_binding_.has_value() || !engine_.is_valid()) {
    return;
  }

  if (tts_engine_ready_callback_) {
    tts_engine_ready_callback_();
  }

  UnregisterTTSEngineReadyCallback();
}

void TtsManager::Speak(SpeakCompleter::Sync& completer) {
  if (!engine_.is_valid()) {
    completer.Reply(fit::error(fuchsia_accessibility_tts::Error::kBadState));
    return;
  }
  engine_->Speak().ThenExactlyOnce(
      [completer = completer.ToAsync()](
          fidl::Result<fuchsia_accessibility_tts::Engine::Speak>& result) mutable {
        ForwardEngineResult(std::move(completer), result);
      });
}

void TtsManager::Cancel(CancelCompleter::Sync& completer) {
  if (!engine_.is_valid()) {
    completer.Reply();
    return;
  }
  // See `ForwardEngineResult()` for why `ThenExactlyOnce()` captures only `completer` and why
  // framework errors close `engine_binding_` on local unbind/shutdown and reply otherwise.
  engine_->Cancel().ThenExactlyOnce(
      [completer = completer.ToAsync()](
          fidl::Result<fuchsia_accessibility_tts::Engine::Cancel>& result) mutable {
        if (result.is_error() && (result.error_value().reason() == fidl::Reason::kUnbind ||
                                  result.error_value().is_dispatcher_shutdown())) {
          completer.Close(ZX_ERR_CANCELED);
        } else {
          completer.Reply();
        }
      });
}

void TtsManager::on_fidl_error(fidl::UnbindInfo error) { engine_ = {}; }

void TtsManager::RegisterTTSEngineReadyCallback(TTSEngineReadyCallback callback) {
  tts_engine_ready_callback_ = std::move(callback);

  // The TTS engine and speaker may already be connected when the callback is
  // registered, in which case, we should execute and unregister immediately.
  CheckIfTtsEngineIsReadyAndRunCallback();
}

void TtsManager::UnregisterTTSEngineReadyCallback() {
  tts_engine_ready_callback_ = TTSEngineReadyCallback();
}
}  // namespace a11y
