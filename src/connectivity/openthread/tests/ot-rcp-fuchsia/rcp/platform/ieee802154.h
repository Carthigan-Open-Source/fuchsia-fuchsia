// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_OPENTHREAD_TESTS_OT_RCP_FUCHSIA_RCP_PLATFORM_IEEE802154_H_
#define SRC_CONNECTIVITY_OPENTHREAD_TESTS_OT_RCP_FUCHSIA_RCP_PLATFORM_IEEE802154_H_

#include <cstdint>

// The bits of the Frame Control Field of an IEEE 802.15.4 frame (IEEE 802.15.4-2015 §7.2.1) that
// the radio reads and its tests set.
namespace ot_rcp {

// In the first octet.
inline constexpr uint8_t kFcfTypeMask = 0b111u;
inline constexpr uint8_t kFcfTypeData = 0x1;
inline constexpr uint8_t kFcfTypeAck = 0x2;
inline constexpr uint8_t kFcfTypeCommand = 0x3;
inline constexpr uint8_t kFcfFramePending = 1u << 4u;
inline constexpr uint8_t kFcfAckRequest = 1u << 5u;
inline constexpr uint8_t kFcfPanIdCompression = 1u << 6u;

// In the second octet.
inline constexpr uint8_t kFcfDstAddrModeMask = 0b11u << 2u;
inline constexpr uint8_t kFcfDstAddrShort = 0b10u << 2u;
inline constexpr uint8_t kFcfDstAddrExtended = 0b11u << 2u;
inline constexpr uint8_t kFcfVersionMask = 0b11u << 4u;
inline constexpr uint8_t kFcfVersion2003 = 0b00u << 4u;
inline constexpr uint8_t kFcfVersion2006 = 0b01u << 4u;
inline constexpr uint8_t kFcfVersion2015 = 0b10u << 4u;
inline constexpr uint8_t kFcfSrcAddrShort = 0b10u << 6u;

}  // namespace ot_rcp

#endif  // SRC_CONNECTIVITY_OPENTHREAD_TESTS_OT_RCP_FUCHSIA_RCP_PLATFORM_IEEE802154_H_
