// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#include <fidl/fuchsia.hardware.pci/cpp/wire.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/mmio/cpp/mmio-buffer.h>
#include <lib/fidl/cpp/wire/string_view.h>
#include <lib/fidl/cpp/wire/traits.h>
#include <lib/pci/constants.h>
#include <lib/pci/hw.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <algorithm>
#include <memory>

#include "src/devices/pci/drivers/pci/bus.h"

namespace pci {

// We need size both for the final serialized Device, as well as the out of line space used before
// everything is serialized.
constexpr size_t kAllocatorSize =
    (fidl::TypeTraits<PciFidl::wire::PciDevice>::kPrimarySize +
     (fidl::TypeTraits<PciFidl::wire::PciDevice>::kMaxOutOfLine * 2)) *
    PciFidl::wire::kMaxDevices;

static_assert(PciFidl::wire::kBaseConfigSize == pci::kBaseConfigSize);

void Bus::GetDevices(GetDevicesCompleter::Sync& completer) {
  fbl::AutoLock devices_lock(&devices_lock_);
  size_t dev_cnt = devices_.size();
  fidl::Arena<kAllocatorSize> allocator;

  size_t dev_idx = 0;
  fidl::VectorView<PciFidl::wire::PciDevice> devices(allocator, dev_cnt);
  for (const auto& [bdf, device] : devices_) {
    fbl::AutoLock device_lock(device->dev_lock());
    auto& cfg = device->config();
    if (dev_idx >= PciFidl::wire::kMaxDevices) {
      fdf::debug("device {} exceeds fuchsia.hardware.pci Device limit of {} Devices.", cfg->addr(),
                 PciFidl::wire::kMaxDevices);
      break;
    }
    devices[dev_idx].bus_id = cfg->bdf().bus_id;
    devices[dev_idx].device_id = cfg->bdf().device_id;
    devices[dev_idx].function_id = cfg->bdf().function_id;

    fidl::VectorView<uint8_t> config(allocator, pci::kBaseConfigSize);
    for (uint16_t cfg_idx = 0; cfg_idx < pci::kBaseConfigSize; cfg_idx++) {
      config[cfg_idx] = cfg->Read<uint8_t>(cfg_idx);
    }

    size_t bar_cnt = device->bar_count();
    fidl::VectorView<PciFidl::wire::BaseAddress> bars(allocator, bar_cnt);
    for (size_t i = 0; i < bar_cnt; i++) {
      auto& bar = device->bars()[i];
      if (bar) {
        bars[i].is_memory = bar->is_mmio;
        bars[i].is_prefetchable = bar->is_prefetchable;
        bars[i].is_64bit = bar->is_64bit;
        bars[i].size = bar->size;
        // Read the currently configured address in the bar.
        auto reg = config::BaseAddress(static_cast<uint32_t>(i)).ReadFrom(cfg.get());
        bars[i].address = bar->is_mmio ? reg.mmio().base_address() : reg.io().base_address();
        if (bar->is_64bit) {
          bars[i].address |=
              static_cast<uint64_t>(
                  config::BaseAddress(static_cast<uint32_t>(i + 1)).ReadFrom(cfg.get()).reg_value())
              << 32u;
        }
        bars[i].id = bar->bar_id;
      }
    }

    size_t cap_cnt = device->capabilities().list.size();
    fidl::VectorView<PciFidl::wire::Capability> capabilities(allocator, cap_cnt);
    size_t cap_idx = 0;
    for (const auto& cap : device->capabilities().list) {
      if (cap_idx >= PciFidl::wire::kMaxCapabilities) {
        fdf::debug("device {} exceeds fuchsia.hardware.pci Capability limit of {} Capabilities.",
                   cfg->addr(), PciFidl::wire::kMaxCapabilities);
        break;
      }
      capabilities[cap_idx].id = cap->id();
      capabilities[cap_idx].offset = cap->base();
      cap_idx++;
    }

    size_t ext_cap_cnt = device->capabilities().ext_list.size();
    fidl::VectorView<PciFidl::wire::ExtendedCapability> ext_capabilities(allocator, ext_cap_cnt);
    size_t ext_cap_idx = 0;
    for (const auto& cap : device->capabilities().ext_list) {
      if (ext_cap_idx >= PciFidl::wire::kMaxExtCapabilities) {
        fdf::debug(
            "device {} exceeds fuchsia.hardware.pci Extended Capability limit of {} Extended "
            "Capabilities.",
            cfg->addr(), PciFidl::wire::kMaxExtCapabilities);
        break;
      }
      ext_capabilities[ext_cap_idx].id = cap->id();
      ext_capabilities[ext_cap_idx].offset = cap->base();
      ext_cap_idx++;
    }

    devices[dev_idx].base_addresses = std::move(bars);
    devices[dev_idx].capabilities = std::move(capabilities);
    devices[dev_idx].ext_capabilities = std::move(ext_capabilities);
    devices[dev_idx].config = std::move(config);
    dev_idx++;
  }
  completer.Reply(std::move(devices));
}

void Bus::GetHostBridgeInfo(GetHostBridgeInfoCompleter::Sync& completer) {
  PciFidl::wire::HostBridgeInfo info = {
      .name = fidl::StringView::FromExternal(info_.name()),
      .start_bus_number = info_.start_bus_num(),
      .end_bus_number = info_.end_bus_num(),
      .segment_group = info_.segment_group(),
  };
  completer.Reply(info);
}

void Bus::ReadBar(ReadBarRequestView request, ReadBarCompleter::Sync& completer) {
  fuchsia_hardware_pci::wire::Bdf bdf = {
      .bus_id = request->device.bus,
      .device_id = request->device.device,
      .function_id = request->device.function,
  };
  uint8_t bar_id = request->bar_id;

  // Hold a reference so devices_lock_ isn't held across the BAR mapping and read.
  fbl::RefPtr<pci::Device> device;
  {
    fbl::AutoLock devices_lock(&devices_lock_);
    auto it = devices_.find(bdf);
    if (it == devices_.end()) {
      fdf::debug("could not find device {:02x}:{:02x}.{:1x}", bdf.bus_id, bdf.device_id,
                 bdf.function_id);
      completer.ReplyError(ZX_ERR_NOT_FOUND);
      return;
    }
    device = it->second;
  }

  if (device->bar_count() <= bar_id) {
    fdf::debug("invalid BAR id {}", bar_id);
    completer.ReplyError(ZX_ERR_INVALID_ARGS);
    return;
  }

  fbl::AutoLock dev_lock(device->dev_lock());
  auto& bar = device->bars()[bar_id];
  if (!bar.has_value()) {
    fdf::debug("no BAR {} found for device", bar_id);
    completer.ReplyError(ZX_ERR_NOT_FOUND);
    return;
  }

  // The subtraction can't wrap because offset <= bar->size.
  if (request->size == 0 || request->offset > bar->size ||
      request->size > bar->size - request->offset) {
    completer.ReplyError(ZX_ERR_INVALID_ARGS);
    return;
  }

  // Only MMIO is supported.
  if (!bar->is_mmio) {
    completer.ReplyError(ZX_ERR_NOT_SUPPORTED);
    return;
  }

  // Unallocated BARs have no backing address space.
  if (!bar->allocation) {
    fdf::error("BAR {} is not allocated", bar_id);
    completer.ReplyError(ZX_ERR_BAD_STATE);
    return;
  }

  // Reads to a BAR with memory decode disabled can raise an SError on some platforms.
  if (!config::Command.ReadFrom(device->config().get()).memory_space()) {
    fdf::error("memory decode is disabled for BAR {}", bar_id);
    completer.ReplyError(ZX_ERR_BAD_STATE);
    return;
  }

  auto result = bar->allocation->CreateVmo();
  if (result.is_error()) {
    fdf::error("failed to create VMO: {}", result);
    completer.ReplyError(result.error_value());
    return;
  }

  const size_t size = std::min<uint64_t>(request->size, PciFidl::wire::kReadbarMaxSize);

  zx::result<fdf::MmioBuffer> mmio = fdf::MmioBuffer::Create(
      request->offset, size, std::move(result.value()), ZX_CACHE_POLICY_UNCACHED_DEVICE);
  if (mmio.is_error()) {
    fdf::debug("failed to create MmioBuffer: {}", mmio);
    completer.ReplyError(mmio.status_value());
    return;
  }

  std::vector<uint8_t> buffer(size);
  mmio->ReadBuffer(0, buffer.data(), size);
  completer.ReplySuccess(::fidl::VectorView<uint8_t>::FromExternal(buffer));
}

}  // namespace pci
