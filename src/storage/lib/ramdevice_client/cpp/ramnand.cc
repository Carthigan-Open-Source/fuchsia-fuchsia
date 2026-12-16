// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.nand/cpp/wire.h>
#include <lib/component/incoming/cpp/service.h>
#include <lib/component/incoming/cpp/service_member_watcher.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <cstdio>
#include <print>
#include <string>
#include <utility>

#include <ramdevice-client/ramnand.h>

namespace ramdevice_client {

__EXPORT
zx::result<RamNand> RamNand::Create(fuchsia_hardware_nand::wire::RamNandInfo config) {
  zx::result svc_root = component::OpenServiceRoot();
  if (svc_root.is_error()) {
    std::println(stderr, "could not open service root: {}", svc_root.status_string());
    return svc_root.take_error();
  }
  return Create(svc_root.value().borrow(), std::move(config));
}

__EXPORT
zx::result<RamNand> RamNand::Create(fidl::UnownedClientEnd<fuchsia_io::Directory> svc_root,
                                    fuchsia_hardware_nand::wire::RamNandInfo config) {
  component::SyncServiceMemberWatcher<fuchsia_hardware_nand::RamNandCtlService::Ctl> watcher(
      svc_root);
  zx::result ctl = watcher.GetNextInstance(/*stop_at_idle=*/false);
  if (ctl.is_error()) {
    std::println(stderr, "could not connect to RamNandCtlService: {}", ctl.status_string());
    return ctl.take_error();
  }

  const fidl::WireResult result = fidl::WireCall(ctl.value())->Create(std::move(config));
  if (!result.ok()) {
    std::println(stderr, "could not create ram_nand device: {}", result.status_string());
    return zx::error(result.status());
  }
  if (result->is_error()) {
    std::println(stderr, "could not create ram_nand device: {}",
                 zx_status_get_string(result->error_value()));
    return zx::error(result->error_value());
  }
  auto* response = result->value();
  return zx::ok(RamNand(std::move(response->device), std::string(response->name.get())));
}

RamNand::RamNand(fidl::ClientEnd<fuchsia_hardware_nand::RamNand> ram_nand, std::string name)
    : ram_nand_(std::move(ram_nand)), name_(std::move(name)) {}

__EXPORT
RamNand& RamNand::operator=(RamNand&& other) noexcept {
  if (this != &other) {
    Reset();
    ram_nand_ = std::move(other.ram_nand_);
    name_ = std::move(other.name_);
  }
  return *this;
}

__EXPORT
RamNand::~RamNand() { Reset(); }

__EXPORT
void RamNand::Reset() {
  if (ram_nand_.is_valid()) {
    const fidl::WireResult result = fidl::WireCall(ram_nand_)->Unlink();
    if (!result.ok()) {
      std::println(stderr, "Could not call unlink ram_nand: {}", result.FormatDescription());
    } else {
      if (zx_status_t status = result.value().status; status != ZX_OK) {
        std::println(stderr, "Could not unlink ram_nand: {}", zx_status_get_string(status));
      }
      zx_signals_t pending;
      zx_status_t status =
          ram_nand_.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), &pending);
      if (status != ZX_OK) {
        std::println(stderr, "Failed to wait for ram_nand to unlink: {}",
                     zx_status_get_string(status));
      }
    }
    ram_nand_.reset();
  }
  name_.clear();
}

}  // namespace ramdevice_client
