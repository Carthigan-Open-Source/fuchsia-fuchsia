// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BLOCK_DRIVERS_UFS_UPIU_FLAGS_H_
#define SRC_DEVICES_BLOCK_DRIVERS_UFS_UPIU_FLAGS_H_

#include <utility>

#include "query_request.h"

namespace ufs {

// UFS Specification Version 3.1, section 14.2 "Flags".
enum class Flags : uint8_t {
  fReserved = 0x0,
  fDeviceInit = 0x1,
  fPermanentWPEn,
  fPowerOnWPEn,
  fBackgroundOpsEn,
  fDeviceLifeSpanModeEn,
  fPurgeEnable,
  fRefreshEnable,
  fPhyResourceRemoval = 0x8,
  fBusyRTC,
  fPermanentlyDisableFwUpdate = 0xb,
  fWriteBoosterEn = 0xe,
  fWBBufferFlushEn = 0xf,
  fWBBufferFlushDuringHibernate = 0x10,
  kFlagCount = 0x11,
};

// Returns whether external FIDL clients are denied writes to |flag| (UFS 4.0 section 14.2,
// Table 14.26). Fails closed on unknown or reserved flag IDNs (e.g. 0x00, 0x0a, 0x0c, 0x0d),
// matching the Rust UFS driver's client policy.
constexpr bool IsClientWriteDenied(Flags flag) {
  switch (flag) {
    case Flags::fDeviceInit:
    case Flags::fBackgroundOpsEn:
    case Flags::fDeviceLifeSpanModeEn:
    case Flags::fPurgeEnable:
    case Flags::fRefreshEnable:
    case Flags::fBusyRTC:
    case Flags::fWriteBoosterEn:
    case Flags::fWBBufferFlushEn:
    case Flags::fWBBufferFlushDuringHibernate:
      return false;
    case Flags::fPermanentWPEn:               // Write-once; permanently write-protects LUs.
    case Flags::fPowerOnWPEn:                 // Power-on; locks write-protected LUs until reset.
    case Flags::fPhyResourceRemoval:          // Persistent; irreversibly removes capacity.
    case Flags::fPermanentlyDisableFwUpdate:  // Write-once; permanently disables FW updates.
    default:
      return true;
  }
}

class ReadFlagUpiu : public QueryReadRequestUpiu {
 public:
  explicit ReadFlagUpiu(Flags type, uint8_t index = 0, uint8_t selector = 0)
      : QueryReadRequestUpiu(QueryOpcode::kReadFlag, std::to_underlying(type), index, selector) {}
};

class SetFlagUpiu : public QueryWriteRequestUpiu {
 public:
  explicit SetFlagUpiu(Flags type, uint8_t index = 0, uint8_t selector = 0)
      : QueryWriteRequestUpiu(QueryOpcode::kSetFlag, std::to_underlying(type), index, selector) {}
};

class ClearFlagUpiu : public QueryWriteRequestUpiu {
 public:
  explicit ClearFlagUpiu(Flags type, uint8_t index = 0, uint8_t selector = 0)
      : QueryWriteRequestUpiu(QueryOpcode::kClearFlag, std::to_underlying(type), index, selector) {}
};

class ToggleFlagUpiu : public QueryWriteRequestUpiu {
 public:
  explicit ToggleFlagUpiu(Flags type, uint8_t index = 0, uint8_t selector = 0)
      : QueryWriteRequestUpiu(QueryOpcode::kToggleFlag, std::to_underlying(type), index, selector) {
  }
};

class FlagResponseUpiu : public QueryResponseUpiu {
 public:
  uint8_t GetFlag() { return GetData<QueryResponseUpiuData>()->flag_value; }
};

}  // namespace ufs

#endif  // SRC_DEVICES_BLOCK_DRIVERS_UFS_UPIU_FLAGS_H_
