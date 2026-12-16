// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/wlan/drivers/third_party/broadcom/brcmfmac/fw_counters.h"

#include <string.h>

namespace {

// Every field the driver reads through brcmf_fw_counters::common must be at the same offset in
// the version 6 and version 11 layouts (version 10 is a prefix of version 11).
#define BRCMF_ASSERT_COMMON_COUNTER(field)                                           \
  static_assert(offsetof(wl_cnt_ver_6_t, field) == offsetof(wl_cnt_ver_11_t, field), \
                #field " differs between counters versions")

BRCMF_ASSERT_COMMON_COUNTER(txretrans);
BRCMF_ASSERT_COMMON_COUNTER(txerror);
BRCMF_ASSERT_COMMON_COUNTER(txserr);
BRCMF_ASSERT_COMMON_COUNTER(txnobuf);
BRCMF_ASSERT_COMMON_COUNTER(txrunt);
BRCMF_ASSERT_COMMON_COUNTER(txuflo);
BRCMF_ASSERT_COMMON_COUNTER(txphyerr);
BRCMF_ASSERT_COMMON_COUNTER(txfail);
BRCMF_ASSERT_COMMON_COUNTER(txnoassoc);
BRCMF_ASSERT_COMMON_COUNTER(txnoack);
BRCMF_ASSERT_COMMON_COUNTER(rxerror);
BRCMF_ASSERT_COMMON_COUNTER(rxoflo);
BRCMF_ASSERT_COMMON_COUNTER(rxnobuf);
BRCMF_ASSERT_COMMON_COUNTER(rxrunt);
BRCMF_ASSERT_COMMON_COUNTER(rxfragerr);
BRCMF_ASSERT_COMMON_COUNTER(rxbadplcp);
BRCMF_ASSERT_COMMON_COUNTER(rxcrsglitch);
BRCMF_ASSERT_COMMON_COUNTER(rxbadfcs);
BRCMF_ASSERT_COMMON_COUNTER(rxgiant);
BRCMF_ASSERT_COMMON_COUNTER(rxnoscb);
BRCMF_ASSERT_COMMON_COUNTER(rxbadsrcmac);
BRCMF_ASSERT_COMMON_COUNTER(rxdfrmocast);
BRCMF_ASSERT_COMMON_COUNTER(rxdfrmmcast);
BRCMF_ASSERT_COMMON_COUNTER(rxmfrmmcast);
BRCMF_ASSERT_COMMON_COUNTER(rxdup);
BRCMF_ASSERT_COMMON_COUNTER(rxmulti);
BRCMF_ASSERT_COMMON_COUNTER(rxundec);
BRCMF_ASSERT_COMMON_COUNTER(tkipmicfaill);
BRCMF_ASSERT_COMMON_COUNTER(tkipcntrmsr);
BRCMF_ASSERT_COMMON_COUNTER(tkipreplay);
BRCMF_ASSERT_COMMON_COUNTER(ccmpfmterr);
BRCMF_ASSERT_COMMON_COUNTER(ccmpreplay);
BRCMF_ASSERT_COMMON_COUNTER(ccmpundec);
BRCMF_ASSERT_COMMON_COUNTER(fourwayfail);
BRCMF_ASSERT_COMMON_COUNTER(tkipicverr);
BRCMF_ASSERT_COMMON_COUNTER(wepexcluded);

#undef BRCMF_ASSERT_COMMON_COUNTER

// End of the prefix shared by all supported versions.
constexpr size_t kCommonPrefixEnd = offsetof(wl_cnt_ver_6_t, wepexcluded) + sizeof(uint32_t);

// Reads the uint32 at `offset` if it lies within both the buffer and the length reported by the
// firmware.
std::optional<uint32_t> ReadCounter(cpp20::span<const uint8_t> buf, uint16_t length,
                                    size_t offset) {
  const size_t end = offset + sizeof(uint32_t);
  if (end > buf.size() || end > length) {
    return std::nullopt;
  }
  uint32_t value;
  memcpy(&value, buf.data() + offset, sizeof(value));
  return value;
}

}  // namespace

std::optional<brcmf_fw_counters> brcmf_parse_fw_counters(cpp20::span<const uint8_t> buf) {
  brcmf_fw_counters counters;
  if (buf.size() < sizeof(counters.version) + sizeof(counters.length)) {
    return std::nullopt;
  }
  memcpy(&counters.version, buf.data(), sizeof(counters.version));
  memcpy(&counters.length, buf.data() + sizeof(counters.version), sizeof(counters.length));

  // `common` is typed as the version 6 layout, so the buffer must be able to back a full version
  // 6 struct even though only the shared prefix is read through it.
  if (buf.size() < sizeof(wl_cnt_ver_6_t) || counters.length < kCommonPrefixEnd) {
    return std::nullopt;
  }

  switch (counters.version) {
    case WL_CNT_VERSION_6:
      counters.rxundec_mcst =
          ReadCounter(buf, counters.length, offsetof(wl_cnt_ver_6_t, rxundec_mcst));
      counters.ccmpreplay_mcst =
          ReadCounter(buf, counters.length, offsetof(wl_cnt_ver_6_t, ccmpreplay_mcst));
      break;
    case WL_CNT_VERSION_10:
    case WL_CNT_VERSION_11:
      counters.rxundec_mcst =
          ReadCounter(buf, counters.length, offsetof(wl_cnt_ver_11_t, rxundec_mcst));
      counters.ccmpreplay_mcst =
          ReadCounter(buf, counters.length, offsetof(wl_cnt_ver_11_t, ccmpreplay_mcst));
      break;
    default:
      return std::nullopt;
  }

  counters.common = reinterpret_cast<const wl_cnt_ver_6_t*>(buf.data());
  return counters;
}
