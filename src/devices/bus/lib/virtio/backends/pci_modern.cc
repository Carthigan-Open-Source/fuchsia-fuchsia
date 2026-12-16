// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/driver/mmio/cpp/mmio-buffer.h>
#include <lib/memory_barriers/memory_barriers.h>
#include <lib/mmio-ptr/mmio-ptr.h>
#include <lib/pci/constants.h>
#include <lib/virtio/backends/pci.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <cinttypes>
#include <cstddef>
#include <cstdint>
#include <mutex>

#include "src/graphics/display/lib/driver-framework-migration-utils/logging/zxlogf.h"

namespace {

// MMIO reads and writes are abstracted out into template methods that
// ensure fields are only accessed with the right size.
template <typename T>
void MmioWrite(MMIO_PTR volatile T* addr, T value) {
  T::bad_instantiation();
}

template <typename T>
void MmioRead(MMIO_PTR const volatile T* addr, T* value) {
  T::bad_instantiation();
}

template <>
void MmioWrite<uint32_t>(MMIO_PTR volatile uint32_t* addr, uint32_t value) {
  MmioWrite32(value, addr);
}

template <>
void MmioRead<uint32_t>(MMIO_PTR const volatile uint32_t* addr, uint32_t* value) {
  *value = MmioRead32(addr);
}

template <>
void MmioWrite<uint16_t>(MMIO_PTR volatile uint16_t* addr, uint16_t value) {
  MmioWrite16(value, addr);
}

template <>
void MmioRead<uint16_t>(MMIO_PTR const volatile uint16_t* addr, uint16_t* value) {
  *value = MmioRead16(addr);
}

template <>
void MmioWrite<uint8_t>(MMIO_PTR volatile uint8_t* addr, uint8_t value) {
  MmioWrite8(value, addr);
}

template <>
void MmioRead<uint8_t>(MMIO_PTR const volatile uint8_t* addr, uint8_t* value) {
  *value = MmioRead8(addr);
}

// Virtio 1.0 Section 4.1.3:
// 64-bit fields are to be treated as two 32-bit fields, with low 32 bit
// part followed by the high 32 bit part.
template <>
void MmioWrite<uint64_t>(MMIO_PTR volatile uint64_t* addr, uint64_t value) {
  auto words = reinterpret_cast<MMIO_PTR volatile uint32_t*>(addr);
  MmioWrite(&words[0], static_cast<uint32_t>(value));
  MmioWrite(&words[1], static_cast<uint32_t>(value >> 32));
}

uint64_t GetOffset64(virtio_pci_cap64 cap64) {
  return (static_cast<uint64_t>(cap64.offset_hi) << 32) | cap64.cap.offset;
}

uint64_t GetLength64(virtio_pci_cap64 cap64) {
  return (static_cast<uint64_t>(cap64.length_hi) << 32) | cap64.cap.length;
}

// VIRTIO 1.4 Section 4.1.4: Minimum PCI vendor-specific capability header covering
// cap_vndr, cap_next, cap_len, and cfg_type.
constexpr size_t kVirtioCapHeaderSize = offsetof(virtio_pci_cap_t, cfg_type) + sizeof(uint8_t);
static_assert(kVirtioCapHeaderSize == 4);

// VIRTIO 1.4 Section 2.5.1: Bound config_generation retries when reading 64-bit
// device configuration fields so a misbehaving device cannot livelock the driver.
constexpr size_t kMaxConfigGenerationRetries = 16;

constexpr uint16_t CapFieldOffset(uint8_t base, size_t field) {
  return static_cast<uint16_t>(static_cast<uint16_t>(base) + field);
}

bool IsHandledVirtioCapType(uint8_t cfg_type) {
  switch (cfg_type) {
    case VIRTIO_PCI_CAP_COMMON_CFG:
    case VIRTIO_PCI_CAP_NOTIFY_CFG:
    case VIRTIO_PCI_CAP_ISR_CFG:
    case VIRTIO_PCI_CAP_DEVICE_CFG:
    case VIRTIO_PCI_CAP_SHARED_MEMORY_CFG:
      return true;
    default:
      return false;
  }
}

}  // anonymous namespace

namespace virtio {

#define CHECK_RESULT(result)                                  \
  if ((result).is_error()) {                                  \
    if ((result).error_value().is_domain_error()) {           \
      return (result).error_value().domain_error();           \
    }                                                         \
    return (result).error_value().framework_error().status(); \
  }

// For reading the virtio specific vendor capabilities that can be PIO or MMIO space
zx_status_t PciModernBackend::ReadVirtioCap(uint8_t offset, virtio_pci_cap* cap) {
  *cap = {};

  // VIRTIO 1.4 Section 4.1.4: Standard PCI capabilities reside in the 256-byte
  // base configuration space starting after the 64-byte header.
  if (offset < pci::kConfigHeaderSize ||
      static_cast<uint32_t>(offset) + kVirtioCapHeaderSize > pci::kBaseConfigSize) {
    zxlogf(ERROR, "%s: virtio capability header at offset %#x out of standard PCI config space",
           tag(), offset);
    return ZX_ERR_OUT_OF_RANGE;
  }

  fidl::Result result =
      fidl::Call(pci())->ReadConfig8(CapFieldOffset(offset, offsetof(virtio_pci_cap_t, cap_vndr)));
  CHECK_RESULT(result);
  cap->cap_vndr = result->value();
  result =
      fidl::Call(pci())->ReadConfig8(CapFieldOffset(offset, offsetof(virtio_pci_cap_t, cap_next)));
  CHECK_RESULT(result);
  cap->cap_next = result->value();
  result =
      fidl::Call(pci())->ReadConfig8(CapFieldOffset(offset, offsetof(virtio_pci_cap_t, cap_len)));
  CHECK_RESULT(result);
  cap->cap_len = result->value();

  if (cap->cap_len < kVirtioCapHeaderSize ||
      static_cast<uint32_t>(offset) + cap->cap_len > pci::kBaseConfigSize) {
    zxlogf(ERROR, "%s: virtio capability at offset %#x has invalid length %u", tag(), offset,
           cap->cap_len);
    return ZX_ERR_OUT_OF_RANGE;
  }

  result =
      fidl::Call(pci())->ReadConfig8(CapFieldOffset(offset, offsetof(virtio_pci_cap_t, cfg_type)));
  CHECK_RESULT(result);
  cap->cfg_type = result->value();

  // VIRTIO 1.4 Section 4.1.4.1 / 4.1.4.8: Ignore unknown or unhandled capability types
  // (such as VIRTIO_PCI_CAP_VENDOR_CFG, which has a minimum length of 8 bytes, and
  // VIRTIO_PCI_CAP_PCI_CFG) before requiring the 16-byte virtio_pci_cap layout.
  if (!IsHandledVirtioCapType(cap->cfg_type)) {
    return ZX_OK;
  }

  if (cap->cap_len < sizeof(virtio_pci_cap_t) ||
      static_cast<uint32_t>(offset) + sizeof(virtio_pci_cap_t) > pci::kBaseConfigSize) {
    zxlogf(ERROR, "%s: virtio capability type %u at offset %#x truncated (cap_len=%u)", tag(),
           cap->cfg_type, offset, cap->cap_len);
    return ZX_ERR_OUT_OF_RANGE;
  }

  result = fidl::Call(pci())->ReadConfig8(CapFieldOffset(offset, offsetof(virtio_pci_cap_t, bar)));
  CHECK_RESULT(result);
  cap->bar = result->value();
  result = fidl::Call(pci())->ReadConfig8(CapFieldOffset(offset, offsetof(virtio_pci_cap_t, id)));
  CHECK_RESULT(result);
  cap->id = result->value();

  fidl::Result result2 =
      fidl::Call(pci())->ReadConfig32(CapFieldOffset(offset, offsetof(virtio_pci_cap_t, offset)));
  CHECK_RESULT(result2);
  cap->offset = result2->value();
  result2 =
      fidl::Call(pci())->ReadConfig32(CapFieldOffset(offset, offsetof(virtio_pci_cap_t, length)));
  CHECK_RESULT(result2);
  cap->length = result2->value();
  return ZX_OK;
}

zx_status_t PciModernBackend::ReadVirtioCap64(uint8_t cap_config_offset, virtio_pci_cap& cap,
                                              virtio_pci_cap64* cap64_out) {
  // VIRTIO 1.4 Section 4.1.4.7: 64-bit capabilities extend virtio_pci_cap with
  // offset_hi and length_hi within the 256-byte standard PCI config space.
  if (cap_config_offset < pci::kConfigHeaderSize || cap.cap_len < sizeof(virtio_pci_cap64_t) ||
      static_cast<uint32_t>(cap_config_offset) + sizeof(virtio_pci_cap64_t) >
          pci::kBaseConfigSize) {
    zxlogf(ERROR, "%s: 64-bit virtio capability at offset %#x out of range (cap_len=%u)", tag(),
           cap_config_offset, cap.cap_len);
    return ZX_ERR_OUT_OF_RANGE;
  }

  fidl::Result offset_hi = fidl::Call(pci())->ReadConfig32(
      CapFieldOffset(cap_config_offset, offsetof(virtio_pci_cap64_t, offset_hi)));
  CHECK_RESULT(offset_hi);

  fidl::Result length_hi = fidl::Call(pci())->ReadConfig32(
      CapFieldOffset(cap_config_offset, offsetof(virtio_pci_cap64_t, length_hi)));
  CHECK_RESULT(length_hi);

  cap64_out->cap = cap;
  cap64_out->offset_hi = offset_hi->value();
  cap64_out->length_hi = length_hi->value();

  return ZX_OK;
}

zx_status_t PciModernBackend::Init() {
  std::lock_guard guard(lock());

  // try to parse capabilities
  fidl::Result capabilities =
      fidl::Call(pci())->GetCapabilities(fuchsia_hardware_pci::CapabilityId::kVendor);
  if (capabilities.is_error()) {
    return capabilities.error_value().status();
  }
  for (const auto& off : capabilities->offsets()) {
    virtio_pci_cap_t cap;

    zx_status_t st = ReadVirtioCap(off, &cap);
    if (st != ZX_OK) {
      zxlogf(ERROR, "Failed to read PCI capabilities");
      return st;
    }
    if (!IsHandledVirtioCapType(cap.cfg_type)) {
      continue;
    }
    // VIRTIO 1.4 Section 4.1.4.1: Ignore capabilities referencing reserved BAR indices.
    if (cap.bar >= fuchsia_hardware_pci::wire::kMaxBarCount) {
      zxlogf(DEBUG, "%s: ignoring virtio capability type %u with reserved bar %u", tag(),
             cap.cfg_type, cap.bar);
      continue;
    }

    switch (cap.cfg_type) {
      case VIRTIO_PCI_CAP_COMMON_CFG:
        CommonCfgCallbackLocked(cap);
        break;
      case VIRTIO_PCI_CAP_NOTIFY_CFG: {
        // VIRTIO 1.4 Section 4.1.4.4: notify_off_multiplier is a 32-bit field
        // immediately following virtio_pci_cap.
        if (cap.cap_len < sizeof(virtio_pci_notify_cap_t) ||
            static_cast<uint32_t>(off) + sizeof(virtio_pci_notify_cap_t) > pci::kBaseConfigSize) {
          zxlogf(ERROR, "%s: notify capability at offset %#x out of range (cap_len=%u)", tag(), off,
                 cap.cap_len);
          return ZX_ERR_OUT_OF_RANGE;
        }
        fidl::Result result = fidl::Call(pci())->ReadConfig32(
            CapFieldOffset(off, offsetof(virtio_pci_notify_cap_t, notify_off_multiplier)));
        CHECK_RESULT(result);
        NotifyCfgCallbackLocked(cap, result->value());
        break;
      }
      case VIRTIO_PCI_CAP_ISR_CFG:
        IsrCfgCallbackLocked(cap);
        break;
      case VIRTIO_PCI_CAP_DEVICE_CFG:
        DeviceCfgCallbackLocked(cap);
        break;
      case VIRTIO_PCI_CAP_SHARED_MEMORY_CFG: {
        virtio_pci_cap64 cap64;
        if (zx_status_t st = ReadVirtioCap64(off, cap, &cap64); st != ZX_OK) {
          return st;
        }
        uint64_t offset = GetOffset64(cap64);
        uint64_t length = GetLength64(cap64);
        SharedMemoryCfgCallbackLocked(cap, offset, length);
        break;
      }
    }
  }

  // VIRTIO 1.4 Section 4.1.4.6 / 5.4.4: Device-specific configuration is optional
  // for devices that expose no device-specific fields (e.g. entropy).
  if (common_cfg_ == nullptr || !isr_status_mmio_.has_value() || !notify_mmio_.has_value()) {
    zxlogf(ERROR, "%s: failed to bind, missing capabilities", tag());
    return ZX_ERR_BAD_STATE;
  }

  zxlogf(TRACE, "virtio: modern pci backend successfully initialized");
  return ZX_OK;
}

template <typename T>
void PciModernBackend::ReadDeviceConfigLocked(uint16_t offset, T* value) {
  if (!device_cfg_mmio_.has_value() || offset > device_cfg_mmio_->get_size() ||
      sizeof(T) > device_cfg_mmio_->get_size() - offset) {
    zxlogf(ERROR, "%s: device config read at offset %#x (size %zu) out of range (cfg size %#zx)",
           tag(), offset, sizeof(T), device_cfg_mmio_ ? device_cfg_mmio_->get_size() : 0);
    *value = 0;
    return;
  }

  if constexpr (sizeof(T) == sizeof(uint64_t)) {
    // VIRTIO 1.4 Section 2.5.1 / 4.1.3.1: 64-bit fields must be accessed as two
    // 32-bit fields, retried if config_generation changes across the pair of reads.
    for (size_t attempt = 0; attempt < kMaxConfigGenerationRetries; ++attempt) {
      uint8_t gen_before = 0;
      MmioRead(&common_cfg_->config_generation, &gen_before);
      ReadDataMemoryBarrier();
      const uint32_t lo = device_cfg_mmio_->Read32(offset);
      const uint32_t hi = device_cfg_mmio_->Read32(offset + sizeof(uint32_t));
      ReadDataMemoryBarrier();
      uint8_t gen_after = 0;
      MmioRead(&common_cfg_->config_generation, &gen_after);
      if (gen_before == gen_after) {
        *value = static_cast<uint64_t>(lo) | (static_cast<uint64_t>(hi) << 32);
        return;
      }
    }
    zxlogf(ERROR,
           "%s: device config 64-bit read at offset %#x failed after %zu config_generation retries",
           tag(), offset, kMaxConfigGenerationRetries);
    *value = 0;
  } else {
    *value = device_cfg_mmio_->Read<T>(offset);
  }
}

template <typename T>
void PciModernBackend::WriteDeviceConfigLocked(uint16_t offset, T value) {
  if (!device_cfg_mmio_.has_value() || offset > device_cfg_mmio_->get_size() ||
      sizeof(T) > device_cfg_mmio_->get_size() - offset) {
    zxlogf(ERROR, "%s: device config write at offset %#x (size %zu) out of range (cfg size %#zx)",
           tag(), offset, sizeof(T), device_cfg_mmio_ ? device_cfg_mmio_->get_size() : 0);
    return;
  }

  if constexpr (sizeof(T) == sizeof(uint64_t)) {
    // VIRTIO 1.4 Section 4.1.3.1: 64-bit fields must be accessed as two 32-bit fields.
    device_cfg_mmio_->Write32(static_cast<uint32_t>(value), offset);
    device_cfg_mmio_->Write32(static_cast<uint32_t>(value >> 32), offset + sizeof(uint32_t));
  } else {
    device_cfg_mmio_->Write<T>(value, offset);
  }
}

// value pointers are used to maintain type safety with field width
void PciModernBackend::ReadDeviceConfig(uint16_t offset, uint8_t* value) {
  std::lock_guard guard(lock());
  ReadDeviceConfigLocked(offset, value);
}

void PciModernBackend::ReadDeviceConfig(uint16_t offset, uint16_t* value) {
  std::lock_guard guard(lock());
  ReadDeviceConfigLocked(offset, value);
}

void PciModernBackend::ReadDeviceConfig(uint16_t offset, uint32_t* value) {
  std::lock_guard guard(lock());
  ReadDeviceConfigLocked(offset, value);
}

void PciModernBackend::ReadDeviceConfig(uint16_t offset, uint64_t* value) {
  std::lock_guard guard(lock());
  ReadDeviceConfigLocked(offset, value);
}

void PciModernBackend::WriteDeviceConfig(uint16_t offset, uint8_t value) {
  std::lock_guard guard(lock());
  WriteDeviceConfigLocked(offset, value);
}

void PciModernBackend::WriteDeviceConfig(uint16_t offset, uint16_t value) {
  std::lock_guard guard(lock());
  WriteDeviceConfigLocked(offset, value);
}

void PciModernBackend::WriteDeviceConfig(uint16_t offset, uint32_t value) {
  std::lock_guard guard(lock());
  WriteDeviceConfigLocked(offset, value);
}

void PciModernBackend::WriteDeviceConfig(uint16_t offset, uint64_t value) {
  std::lock_guard guard(lock());
  WriteDeviceConfigLocked(offset, value);
}

// Attempt to map a bar found in a capability structure. If it has already been
// mapped and we have stored a valid handle in the structure then just return
// ZX_OK.
zx_status_t PciModernBackend::MapBar(uint8_t bar) {
  if (bar >= std::size(bar_)) {
    return ZX_ERR_INVALID_ARGS;
  }

  if (bar_[bar]) {
    return ZX_OK;
  }

  fidl::Result result = fidl::Call(pci())->GetBar(bar);
  CHECK_RESULT(result);

  if (result->result().result().Which() != fuchsia_hardware_pci::BarResult::Tag::kVmo) {
    return ZX_ERR_WRONG_TYPE;
  }

  auto& bar_result = result->result();

  zx::result mmio =
      fdf::MmioBuffer::Create(0, bar_result.size(), zx::vmo(bar_result.result().vmo()->release()),
                              ZX_CACHE_POLICY_UNCACHED_DEVICE);
  if (mmio.is_error()) {
    zxlogf(ERROR, "%s: Failed to map bar %u: %s", tag(), bar, mmio.status_string());
    return mmio.status_value();
  }

  bar_[bar] = std::move(*mmio);
  zxlogf(DEBUG, "%s: bar %u mapped to %p", tag(), bar, bar_[bar]->get());
  return ZX_OK;
}

zx::result<fdf::MmioView> PciModernBackend::MapCapabilityView(uint8_t bar, uint64_t offset,
                                                              uint64_t length, size_t min_length) {
  if (zx_status_t status = MapBar(bar); status != ZX_OK) {
    return zx::error(status);
  }
  const size_t bar_size = bar_[bar]->get_size();
  if (length < min_length || offset > bar_size || length > bar_size - offset) {
    zxlogf(ERROR,
           "%s: capability range [%#" PRIx64 ", +%#" PRIx64
           ") invalid for bar %u (size %#zx, min_length %#zx)",
           tag(), offset, length, bar, bar_size, min_length);
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  return zx::ok(bar_[bar]->View(offset, static_cast<size_t>(length)));
}

void PciModernBackend::CommonCfgCallbackLocked(const virtio_pci_cap_t& cap) {
  zxlogf(DEBUG, "%s: common cfg found in bar %u offset %#x", tag(), cap.bar, cap.offset);
  // VIRTIO 1.4 Section 4.1.4.1: Prefer the first supported capability of each type.
  if (common_cfg_ != nullptr) {
    return;
  }
  // VIRTIO 1.4 Section 4.1.4.3.1: Common configuration offset must be 4-byte aligned.
  if (cap.offset % alignof(uint32_t) != 0) {
    zxlogf(ERROR, "%s: common cfg offset %#x is not 4-byte aligned", tag(), cap.offset);
    return;
  }
  zx::result view =
      MapCapabilityView(cap.bar, cap.offset, cap.length, sizeof(virtio_pci_common_cfg_t));
  if (view.is_error()) {
    return;
  }

  // Common config is a structure of type virtio_pci_common_cfg_t located at
  // the bar and offset specified by the capability.
  common_cfg_ = reinterpret_cast<MMIO_PTR volatile virtio_pci_common_cfg_t*>(view->get());
}

void PciModernBackend::NotifyCfgCallbackLocked(const virtio_pci_cap_t& cap,
                                               uint32_t notify_off_mul) {
  zxlogf(DEBUG, "%s: notify cfg found in bar %u offset %#x", tag(), cap.bar, cap.offset);
  // VIRTIO 1.4 Section 4.1.4.1: Prefer the first supported capability of each type.
  if (notify_mmio_.has_value()) {
    return;
  }
  // VIRTIO 1.4 Section 4.1.4.4.1: Notify offset and notify_off_multiplier must be
  // 2-byte aligned (or 0 for notify_off_multiplier).
  if (cap.offset % alignof(uint16_t) != 0 || notify_off_mul % alignof(uint16_t) != 0) {
    zxlogf(ERROR, "%s: notify cfg offset %#x or multiplier %#x is not 2-byte aligned", tag(),
           cap.offset, notify_off_mul);
    return;
  }
  zx::result view = MapCapabilityView(cap.bar, cap.offset, cap.length, sizeof(uint16_t));
  if (view.is_error()) {
    return;
  }

  notify_mmio_.emplace(*view);
  notify_off_mul_ = notify_off_mul;
}

void PciModernBackend::IsrCfgCallbackLocked(const virtio_pci_cap_t& cap) {
  zxlogf(DEBUG, "%s: isr cfg found in bar %u offset %#x", tag(), cap.bar, cap.offset);
  // VIRTIO 1.4 Section 4.1.4.1: Prefer the first supported capability of each type.
  if (isr_status_mmio_.has_value()) {
    return;
  }
  // VIRTIO 1.4 Section 4.1.4.5: ISR status is a 1-byte register with no alignment requirement.
  zx::result view = MapCapabilityView(cap.bar, cap.offset, cap.length, sizeof(uint8_t));
  if (view.is_error()) {
    return;
  }

  isr_status_mmio_.emplace(*view);
}

void PciModernBackend::DeviceCfgCallbackLocked(const virtio_pci_cap_t& cap) {
  zxlogf(DEBUG, "%s: device cfg found in bar %u offset %#x", tag(), cap.bar, cap.offset);
  // VIRTIO 1.4 Section 4.1.4.1: Prefer the first supported capability of each type.
  if (device_cfg_mmio_.has_value()) {
    return;
  }
  // VIRTIO 1.4 Section 4.1.4.6.1: Device-specific configuration offset must be 4-byte aligned.
  if (cap.offset % alignof(uint32_t) != 0) {
    zxlogf(ERROR, "%s: device cfg offset %#x is not 4-byte aligned", tag(), cap.offset);
    return;
  }
  zx::result view = MapCapabilityView(cap.bar, cap.offset, cap.length, /*min_length=*/0);
  if (view.is_error()) {
    return;
  }

  device_cfg_mmio_.emplace(*view);
}

void PciModernBackend::SharedMemoryCfgCallbackLocked(const virtio_pci_cap_t& cap, uint64_t offset,
                                                     uint64_t length) {
  // VIRTIO 1.4 Section 4.1.4.7: cap.id identifies distinct shared memory regions.
  // GetSharedMemoryVmo() currently exposes only the first valid region's BAR.
  if (shared_memory_bar_.has_value()) {
    return;
  }
  zx::result view = MapCapabilityView(cap.bar, offset, length, /*min_length=*/0);
  if (view.is_error()) {
    return;
  }
  shared_memory_bar_ = cap.bar;
}

// Get the ring size of a specific index
uint16_t PciModernBackend::GetRingSize(uint16_t index) {
  std::lock_guard guard(lock());

  uint16_t queue_size = 0;
  MmioWrite(&common_cfg_->queue_select, index);
  MmioRead(&common_cfg_->queue_size, &queue_size);
  zxlogf(TRACE, "QueueSize: %#x", queue_size);
  return queue_size;
}

// Set up ring descriptors with the backend.
zx_status_t PciModernBackend::SetRing(uint16_t index, uint16_t count, zx_paddr_t pa_desc,
                                      zx_paddr_t pa_avail, zx_paddr_t pa_used) {
  std::lock_guard guard(lock());

  // These offsets are wrong and this should be changed
  MmioWrite(&common_cfg_->queue_select, index);
  MmioWrite(&common_cfg_->queue_size, count);
  MmioWrite(&common_cfg_->queue_desc, pa_desc);
  MmioWrite(&common_cfg_->queue_avail, pa_avail);
  MmioWrite(&common_cfg_->queue_used, pa_used);

  if (irq_mode() == fuchsia_hardware_pci::InterruptMode::kMsiX) {
    uint16_t vector = 0;
    MmioWrite(&common_cfg_->config_msix_vector, PciBackend::kMsiConfigVector);
    MmioRead(&common_cfg_->config_msix_vector, &vector);
    if (vector != PciBackend::kMsiConfigVector) {
      zxlogf(ERROR, "MSI-X config vector in invalid state after write: %#x", vector);
      return ZX_ERR_BAD_STATE;
    }

    MmioWrite(&common_cfg_->queue_msix_vector, PciBackend::kMsiQueueVector);
    MmioRead(&common_cfg_->queue_msix_vector, &vector);
    if (vector != PciBackend::kMsiQueueVector) {
      zxlogf(ERROR, "MSI-X queue vector in invalid state after write: %#x", vector);
      return ZX_ERR_BAD_STATE;
    }
  }

  // VIRTIO 1.4 Section 4.1.4.3.2 / 4.1.4.4: Validate the queue's notification offset
  // within the notify capability before enabling the queue.
  uint16_t queue_notify_off = 0;
  MmioRead(&common_cfg_->queue_notify_off, &queue_notify_off);
  const uint64_t notify_offset = static_cast<uint64_t>(queue_notify_off) * notify_off_mul_;
  if (!notify_mmio_.has_value() || notify_offset > notify_mmio_->get_size() ||
      sizeof(uint16_t) > notify_mmio_->get_size() - notify_offset) {
    zxlogf(ERROR, "%s: queue %u notify offset %#" PRIx64 " out of range (notify size %#zx)", tag(),
           index, notify_offset, notify_mmio_ ? notify_mmio_->get_size() : 0);
    return ZX_ERR_OUT_OF_RANGE;
  }

  queue_notify_offsets_[index] = notify_offset;
  MmioWrite<uint16_t>(&common_cfg_->queue_enable, 1);

  return ZX_OK;
}

void PciModernBackend::RingKick(uint16_t ring_index) {
  std::lock_guard guard(lock());

  // VIRTIO 1.4 Section 4.1.5.2.1: Write the 16-bit virtqueue index to the
  // queue's validated notification offset within the notify capability.
  auto it = queue_notify_offsets_.find(ring_index);
  if (it == queue_notify_offsets_.end()) {
    zxlogf(ERROR, "%s: kick for unconfigured ring %u", tag(), ring_index);
    return;
  }
  const uint64_t offset = it->second;
  zxlogf(TRACE, "%s: kick %u offset %#" PRIx64, tag(), ring_index, offset);
  notify_mmio_->Write16(ring_index, offset);
}

uint64_t PciModernBackend::ReadFeatures() {
  auto read_subset_features = [this](uint32_t select) {
    uint32_t val;
    {
      std::lock_guard guard(lock());
      MmioWrite(&common_cfg_->device_feature_select, select);
      MmioRead(&common_cfg_->device_feature, &val);
    }
    return val;
  };

  uint64_t bitmap = read_subset_features(1);
  bitmap = bitmap << 32 | read_subset_features(0);
  return bitmap;
}

void PciModernBackend::SetFeatures(uint64_t bitmap) {
  auto write_subset_features = [this](uint32_t select, uint32_t sub_bitmap) {
    std::lock_guard guard(lock());
    MmioWrite(&common_cfg_->driver_feature_select, select);
    uint32_t val;
    MmioRead(&common_cfg_->driver_feature, &val);
    MmioWrite(&common_cfg_->driver_feature, val | sub_bitmap);
    zxlogf(DEBUG, "%s: feature bits %08uh now set at offset %u", tag(), sub_bitmap, 32 * select);
  };

  uint32_t sub_bitmap = bitmap & UINT32_MAX;
  if (sub_bitmap) {
    write_subset_features(0, sub_bitmap);
  }
  sub_bitmap = bitmap >> 32;
  if (sub_bitmap) {
    write_subset_features(1, sub_bitmap);
  }
}

zx_status_t PciModernBackend::ConfirmFeatures() {
  std::lock_guard guard(lock());
  uint8_t val;

  MmioRead(&common_cfg_->device_status, &val);
  val |= VIRTIO_STATUS_FEATURES_OK;
  MmioWrite(&common_cfg_->device_status, val);

  // Check that the device confirmed our feature choices were valid
  MmioRead(&common_cfg_->device_status, &val);
  if ((val & VIRTIO_STATUS_FEATURES_OK) == 0) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  return ZX_OK;
}

void PciModernBackend::DeviceReset() {
  std::lock_guard guard(lock());

  queue_notify_offsets_.clear();
  MmioWrite<uint8_t>(&common_cfg_->device_status, 0u);
}

void PciModernBackend::WaitForDeviceReset() {
  std::lock_guard guard(lock());

  uint8_t device_status = 0xFF;
  while (device_status != 0) {
    MmioRead(&common_cfg_->device_status, &device_status);
  }
}

void PciModernBackend::DriverStatusOk() {
  std::lock_guard guard(lock());

  uint8_t device_status;
  MmioRead(&common_cfg_->device_status, &device_status);
  device_status |= VIRTIO_STATUS_DRIVER_OK;
  MmioWrite(&common_cfg_->device_status, device_status);
}

void PciModernBackend::DriverStatusAck() {
  std::lock_guard guard(lock());

  uint8_t device_status;
  MmioRead(&common_cfg_->device_status, &device_status);
  device_status |= VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER;
  MmioWrite(&common_cfg_->device_status, device_status);
}

uint32_t PciModernBackend::IsrStatus() {
  // VIRTIO 1.4 Section 4.1.4.5: ISR status is a single 8-bit register.
  return static_cast<uint32_t>(isr_status_mmio_->Read8(0)) &
         (VIRTIO_ISR_QUEUE_INT | VIRTIO_ISR_DEV_CFG_INT);
}

zx_status_t PciModernBackend::GetBarVmo(uint8_t bar_id, zx::vmo* vmo_out) {
  fidl::Result result = fidl::Call(pci())->GetBar(bar_id);
  CHECK_RESULT(result);

  if (result->result().result().Which() != fuchsia_hardware_pci::BarResult::Tag::kVmo) {
    return ZX_ERR_WRONG_TYPE;
  }

  *vmo_out = zx::vmo(result->result().result().vmo()->release());
  return ZX_OK;
}

zx_status_t PciModernBackend::GetSharedMemoryVmo(zx::vmo* vmo_out) {
  std::optional<uint8_t> bar;
  {
    std::lock_guard guard(lock());
    bar = shared_memory_bar_;
  }
  if (!bar) {
    return ZX_ERR_NOT_SUPPORTED;
  }
  return GetBarVmo(*bar, vmo_out);
}

}  // namespace virtio
