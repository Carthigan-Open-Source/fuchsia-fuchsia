// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/wlan/drivers/third_party/broadcom/brcmfmac/fw_counters.h"

#include <string.h>

#include <vector>

#include <gtest/gtest.h>

namespace {

template <typename T>
std::vector<uint8_t> ToBuffer(const T& counters, size_t buffer_size = sizeof(wl_cnt_ver_11_t)) {
  std::vector<uint8_t> buf(buffer_size, 0);
  memcpy(buf.data(), &counters, std::min(sizeof(counters), buffer_size));
  return buf;
}

TEST(FwCountersTest, Version6) {
  wl_cnt_ver_6_t counters = {};
  counters.version = WL_CNT_VERSION_6;
  counters.length = sizeof(counters);
  counters.rxdup = 1;
  counters.wepexcluded = 2;
  counters.rxundec_mcst = 3;
  counters.ccmpreplay_mcst = 4;
  // These sit at the version 11 offsets of rxundec_mcst and ccmpreplay_mcst; they must not be
  // picked up.
  static_assert(offsetof(wl_cnt_ver_6_t, rx378mbps) == offsetof(wl_cnt_ver_11_t, rxundec_mcst));
  static_assert(offsetof(wl_cnt_ver_6_t, pktengrxdmcast) ==
                offsetof(wl_cnt_ver_11_t, ccmpreplay_mcst));
  counters.rx378mbps = 98;
  counters.pktengrxdmcast = 99;

  auto buf = ToBuffer(counters);
  auto parsed = brcmf_parse_fw_counters(buf);
  ASSERT_TRUE(parsed.has_value());
  EXPECT_EQ(parsed->version, WL_CNT_VERSION_6);
  EXPECT_EQ(parsed->length, sizeof(wl_cnt_ver_6_t));
  EXPECT_EQ(parsed->common->rxdup, 1u);
  EXPECT_EQ(parsed->common->wepexcluded, 2u);
  EXPECT_EQ(parsed->rxundec_mcst, 3u);
  EXPECT_EQ(parsed->ccmpreplay_mcst, 4u);
}

TEST(FwCountersTest, Version11) {
  wl_cnt_ver_11_t counters = {};
  counters.version = WL_CNT_VERSION_11;
  counters.length = sizeof(counters);
  counters.rxdup = 1;
  counters.wepexcluded = 2;
  counters.rxundec_mcst = 3;
  counters.ccmpreplay_mcst = 4;
  // This sits at the version 6 offset of rxundec_mcst; it must not be picked up.
  static_assert(offsetof(wl_cnt_ver_11_t, txchanrej) == offsetof(wl_cnt_ver_6_t, rxundec_mcst));
  counters.txchanrej = 99;

  auto buf = ToBuffer(counters);
  auto parsed = brcmf_parse_fw_counters(buf);
  ASSERT_TRUE(parsed.has_value());
  EXPECT_EQ(parsed->version, WL_CNT_VERSION_11);
  EXPECT_EQ(parsed->common->rxdup, 1u);
  EXPECT_EQ(parsed->common->wepexcluded, 2u);
  EXPECT_EQ(parsed->rxundec_mcst, 3u);
  EXPECT_EQ(parsed->ccmpreplay_mcst, 4u);
}

// Version 10 is the version 11 layout truncated before txmpdu. The multicast security counters
// come before that point, so they are still available.
TEST(FwCountersTest, Version10IsPrefixOfVersion11) {
  wl_cnt_ver_11_t counters = {};
  counters.version = WL_CNT_VERSION_10;
  counters.length = offsetof(wl_cnt_ver_11_t, txmpdu);
  counters.rxdup = 1;
  counters.rxundec_mcst = 3;
  counters.ccmpreplay_mcst = 4;

  auto buf = ToBuffer(counters);
  auto parsed = brcmf_parse_fw_counters(buf);
  ASSERT_TRUE(parsed.has_value());
  EXPECT_EQ(parsed->version, WL_CNT_VERSION_10);
  EXPECT_EQ(parsed->common->rxdup, 1u);
  EXPECT_EQ(parsed->rxundec_mcst, 3u);
  EXPECT_EQ(parsed->ccmpreplay_mcst, 4u);
}

// A firmware that reports a shorter length than the field offset does not provide that field.
TEST(FwCountersTest, LengthGatesVersionSpecificFields) {
  wl_cnt_ver_11_t counters = {};
  counters.version = WL_CNT_VERSION_11;
  counters.length = offsetof(wl_cnt_ver_11_t, rxundec_mcst);
  counters.rxdup = 1;
  counters.rxundec_mcst = 3;
  counters.ccmpreplay_mcst = 4;

  auto buf = ToBuffer(counters);
  auto parsed = brcmf_parse_fw_counters(buf);
  ASSERT_TRUE(parsed.has_value());
  EXPECT_EQ(parsed->common->rxdup, 1u);
  EXPECT_FALSE(parsed->rxundec_mcst.has_value());
  EXPECT_FALSE(parsed->ccmpreplay_mcst.has_value());
}

TEST(FwCountersTest, UnsupportedVersion) {
  wl_cnt_ver_11_t counters = {};
  counters.version = WL_CNT_VERSION_XTLV;
  counters.length = sizeof(counters);
  EXPECT_FALSE(brcmf_parse_fw_counters(ToBuffer(counters)).has_value());

  counters.version = 0;
  EXPECT_FALSE(brcmf_parse_fw_counters(ToBuffer(counters)).has_value());
}

TEST(FwCountersTest, ShortBuffer) {
  wl_cnt_ver_6_t counters = {};
  counters.version = WL_CNT_VERSION_6;
  counters.length = sizeof(counters);
  EXPECT_FALSE(brcmf_parse_fw_counters(ToBuffer(counters, 2)).has_value());
  EXPECT_FALSE(brcmf_parse_fw_counters(ToBuffer(counters, sizeof(counters) - 1)).has_value());
  EXPECT_TRUE(brcmf_parse_fw_counters(ToBuffer(counters, sizeof(counters))).has_value());
}

}  // namespace
