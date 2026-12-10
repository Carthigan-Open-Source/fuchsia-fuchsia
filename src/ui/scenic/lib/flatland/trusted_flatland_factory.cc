// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/trusted_flatland_factory.h"

#include <lib/syslog/cpp/macros.h>

namespace flatland {

TrustedFlatlandFactoryImpl::TrustedFlatlandFactoryImpl(
    std::shared_ptr<FlatlandManager> flatland_manager)
    : flatland_manager_(std::move(flatland_manager)) {}

// static
bool TrustedFlatlandFactoryImpl::IsValidConfig(
    const fuchsia_ui_composition::TrustedFlatlandConfig& config) {
  // Skipping `OnNextFrameBegin` without skipping present credits would starve the client of
  // present credits, because `OnNextFrameBegin` is the only mechanism that replenishes them.
  if (config.skips_on_next_frame_begin().value_or(false) &&
      !config.skips_present_credits().value_or(false)) {
    return false;
  }
  return true;
}

// static
FlatlandConfig TrustedFlatlandFactoryImpl::ToInternalConfig(
    const fuchsia_ui_composition::TrustedFlatlandConfig& config) {
  const bool skips_present_credits = config.skips_present_credits().value_or(false);
  // TODO(https://fxbug.dev/549201450): Default absent `skips_on_next_frame_begin` to `false` once
  // all clients that opt out of `OnNextFrameBegin` set `skips_on_next_frame_begin` explicitly.
  const bool skips_on_next_frame_begin =
      config.skips_on_next_frame_begin().value_or(skips_present_credits);
  return FlatlandConfig{
      .schedule_asap = config.schedule_asap().value_or(false),
      .pass_acquire_fences = config.pass_acquire_fences().value_or(false),
      .skips_present_credits = skips_present_credits,
      .skips_on_frame_presented = config.skips_on_frame_presented().value_or(false),
      .skips_on_next_frame_begin = skips_on_next_frame_begin,
      .use_flatland2 = config.use_flatland2_api().value_or(false),
      .use_trusted_flatland_api = true,
  };
}

void TrustedFlatlandFactoryImpl::CreateFlatland(CreateFlatlandRequest& request,
                                                CreateFlatlandCompleter::Sync& completer) {
  if (!IsValidConfig(request.config())) {
    FX_LOGS(WARNING) << "CreateFlatland called with invalid config.";
    completer.Reply(fit::error(fuchsia_ui_composition::TrustedFlatlandFactoryError::kBadOperation));
    return;
  }

  std::optional<scheduling::SessionId> session_id = flatland_manager_->CreateFlatland(
      std::move(request.server_end()), ToInternalConfig(request.config()));
  if (!session_id.has_value()) {
    completer.Reply(fit::error(fuchsia_ui_composition::TrustedFlatlandFactoryError::kBadOperation));
    return;
  }
  completer.Reply(fit::ok());
}

}  // namespace flatland