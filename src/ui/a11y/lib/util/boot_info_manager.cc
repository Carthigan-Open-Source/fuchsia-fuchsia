// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/a11y/lib/util/boot_info_manager.h"

#include <lib/syslog/cpp/macros.h>

namespace a11y {

BootInfoManager::BootInfoManager(sys::ComponentContext* context) {
  FX_CHECK(context);
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_feedback::LastRebootInfoProvider>::Create();
  FX_CHECK(context->svc()->Connect(
               fidl::DiscoverableProtocolName<fuchsia_feedback::LastRebootInfoProvider>,
               server_end.TakeChannel()) == ZX_OK);
  last_reboot_info_provider_.Bind(std::move(client_end));
}

bool BootInfoManager::LastRebootWasUserInitiated() {
  auto result = last_reboot_info_provider_->Get();
  if (result.is_error()) {
    FX_LOGS(ERROR) << "Failed to get last reboot info: " << result.error_value();
    return false;
  }
  const auto& last_reboot = result->last_reboot();
  return last_reboot.reason().has_value() &&
         *last_reboot.reason() == fuchsia_feedback::RebootReason::kUserRequest;
}

}  // namespace a11y
