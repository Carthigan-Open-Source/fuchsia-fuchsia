// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_WLAN_DRIVERS_THIRD_PARTY_BROADCOM_BRCMFMAC_FW_COUNTERS_H_
#define SRC_CONNECTIVITY_WLAN_DRIVERS_THIRD_PARTY_BROADCOM_BRCMFMAC_FW_COUNTERS_H_

#include <lib/stdcompat/span.h>
#include <netinet/if_ether.h>
#include <stdint.h>

#include <optional>

#include "third_party/bcmdhd/crossdriver/wlioctl.h"

// Versions of the "counters" iovar payload. Versions 6 through 11 use the fixed layouts in
// wlioctl.h (version 10 is a strict prefix of version 11, ending before txmpdu). Version 30 and
// later use an XTLV encoding that those structs do not describe.
#define WL_CNT_VERSION_6 6
#define WL_CNT_VERSION_10 10
#define WL_CNT_VERSION_11 11
#define WL_CNT_VERSION_XTLV 30

// Version-aware view over the payload of the firmware "counters" iovar.
//
// Fixed-layout versions 6, 10 and 11 are supported. Every field from the start of the payload
// through wepexcluded sits at the same offset in all three, so those are exposed through `common`
// using the version 6 layout. Fields after wepexcluded move between versions and are resolved per
// version; they are unset when the firmware did not report them.
struct brcmf_fw_counters {
  uint16_t version = 0;
  uint16_t length = 0;
  // Fields through wepexcluded. Do not read anything past wepexcluded through this pointer.
  const wl_cnt_ver_6_t* common = nullptr;
  std::optional<uint32_t> rxundec_mcst;
  std::optional<uint32_t> ccmpreplay_mcst;
};

// Parses a "counters" payload. Returns nullopt if the buffer is too short or the version is not
// one of the supported fixed layouts.
std::optional<brcmf_fw_counters> brcmf_parse_fw_counters(cpp20::span<const uint8_t> buf);

#endif  // SRC_CONNECTIVITY_WLAN_DRIVERS_THIRD_PARTY_BROADCOM_BRCMFMAC_FW_COUNTERS_H_
