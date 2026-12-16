// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_LIB_USB_ENDPOINT_INCLUDE_USB_ENDPOINT_INTERNAL_VMO_VALIDATION_H_
#define SRC_DEVICES_USB_LIB_USB_ENDPOINT_INCLUDE_USB_ENDPOINT_INTERNAL_VMO_VALIDATION_H_

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <lib/zx/vmo.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <algorithm>
#include <cstddef>
#include <cstdint>

namespace usb::internal {

// Per-VMO size cap matching EndpointServer::kMaxRegisteredVmoSize (4 MiB).
inline constexpr uint64_t kDefaultMaxRegisteredVmoSize = 4ULL * 1024 * 1024;

inline constexpr zx_rights_t kRequiredClientVmoRights =
    ZX_RIGHT_TRANSFER | ZX_RIGHT_DUPLICATE | ZX_RIGHT_MAP | ZX_RIGHT_READ | ZX_RIGHT_WRITE;

inline constexpr uint32_t kDisallowedClientVmoFlags =
    ZX_INFO_VMO_RESIZABLE | ZX_INFO_VMO_PAGER_BACKED | ZX_INFO_VMO_DISCARDABLE;

// zx_bti_pin caps uncompressed address arrays at 64 pages of zx_paddr_t entries.
inline size_t MaxBtiPinAddrs(size_t page_size) { return (page_size * 64) / sizeof(zx_paddr_t); }

inline uint64_t MaxPinnableVmoSize(size_t page_size,
                                   uint64_t max_vmo_size = kDefaultMaxRegisteredVmoSize) {
  return std::min(max_vmo_size, static_cast<uint64_t>(MaxBtiPinAddrs(page_size)) * page_size);
}

enum class VmoInfoError {
  kNone,
  kMissingOrBothSizeAndVmo,
  kInvalidHandle,
  kGetInfoFailed,
  kInvalidSuppliedVmoProperties,
  kInvalidSize,
};

struct ValidatedVmoInfo {
  VmoInfoError error = VmoInfoError::kNone;
  zx_status_t get_info_status = ZX_OK;
  zx_info_vmo_t vmo_info{};
  zx::vmo vmo;
  uint64_t size = 0;

  bool is_ok() const { return error == VmoInfoError::kNone; }
};

inline ValidatedVmoInfo ValidateRegisterVmoInfo(fuchsia_hardware_usb_endpoint::VmoInfo& info,
                                                uint64_t max_vmo_size) {
  ValidatedVmoInfo result;
  auto& opt_vmo = info.vmo();
  const auto& opt_size = info.size();
  if (opt_vmo.has_value() == opt_size.has_value()) {
    result.error = VmoInfoError::kMissingOrBothSizeAndVmo;
    return result;
  }

  if (opt_vmo.has_value()) {
    if (!opt_vmo->is_valid()) {
      result.error = VmoInfoError::kInvalidHandle;
      return result;
    }
    zx::vmo vmo = std::move(*opt_vmo);
    zx_status_t status =
        vmo.get_info(ZX_INFO_VMO, &result.vmo_info, sizeof(result.vmo_info), nullptr, nullptr);
    if (status != ZX_OK) {
      result.error = VmoInfoError::kGetInfoFailed;
      result.get_info_status = status;
      return result;
    }
    if (result.vmo_info.size_bytes == 0 || result.vmo_info.size_bytes > max_vmo_size ||
        ZX_INFO_VMO_TYPE(result.vmo_info.flags) != ZX_INFO_VMO_TYPE_PAGED ||
        (result.vmo_info.flags & kDisallowedClientVmoFlags) != 0 ||
        result.vmo_info.cache_policy != ZX_CACHE_POLICY_CACHED ||
        (result.vmo_info.handle_rights & kRequiredClientVmoRights) != kRequiredClientVmoRights) {
      result.error = VmoInfoError::kInvalidSuppliedVmoProperties;
      return result;
    }
    result.size = result.vmo_info.size_bytes;
    result.vmo = std::move(vmo);
    return result;
  }

  result.size = *opt_size;
  if (result.size == 0 || result.size > max_vmo_size) {
    result.error = VmoInfoError::kInvalidSize;
    return result;
  }
  return result;
}

// Re-checks cache policy after zx_bti_pin() (once pinned, zx_vmo_set_cache_policy() cannot change
// the policy) to close any pre-pin cache-policy race before mapping into the server VMAR.
inline zx_status_t VerifyPinnedVmoCached(const zx::vmo& vmo, uint32_t* out_cache_policy = nullptr) {
  zx_info_vmo_t vmo_info{};
  zx_status_t status = vmo.get_info(ZX_INFO_VMO, &vmo_info, sizeof(vmo_info), nullptr, nullptr);
  if (status != ZX_OK) {
    return status;
  }
  if (out_cache_policy != nullptr) {
    *out_cache_policy = vmo_info.cache_policy;
  }
  return vmo_info.cache_policy == ZX_CACHE_POLICY_CACHED ? ZX_OK : ZX_ERR_INVALID_ARGS;
}

}  // namespace usb::internal

#endif  // SRC_DEVICES_USB_LIB_USB_ENDPOINT_INCLUDE_USB_ENDPOINT_INTERNAL_VMO_VALIDATION_H_
