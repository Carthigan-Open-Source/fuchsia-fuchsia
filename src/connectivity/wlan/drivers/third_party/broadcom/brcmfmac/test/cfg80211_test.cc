/*
 * Copyright (c) 2020 The Fuchsia Authors
 *
 * Permission to use, copy, modify, and/or distribute this software for any
 * purpose with or without fee is hereby granted, provided that the above
 * copyright notice and this permission notice appear in all copies.
 *
 * THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
 * WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
 * MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY
 * SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
 * WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN ACTION
 * OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN
 * CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
 */

#include "src/connectivity/wlan/drivers/third_party/broadcom/brcmfmac/cfg80211.h"

#include <gmock/gmock.h>

#include "gtest/gtest.h"
#include "src/connectivity/wlan/drivers/third_party/broadcom/brcmfmac/fweh.h"

namespace {

using ::testing::ElementsAre;
using ::testing::SizeIs;

TEST(Cfg80211, FindSsidInIes_Success) {
  const uint8_t ies[] = {
      0x00, 0x03, 0x66, 0x6f, 0x6f,                                // SSID
      0x01, 0x08, 0x8c, 0x12, 0x98, 0x24, 0xb0, 0x48, 0x60, 0x6c,  // Supported rates
      0x07, 0x06, 0x55, 0x53, 0x20, 0x01, 0x0b, 0x1e,              // Country
  };

  auto ssid = brcmf_find_ssid_in_ies(ies, sizeof(ies));

  const uint8_t ssid_bytes[] = {0x66, 0x6f, 0x6f};
  ASSERT_EQ(ssid.size(), sizeof(ssid_bytes));
  EXPECT_EQ(std::memcmp(ssid.data(), ssid_bytes, sizeof(ssid_bytes)), 0);
}

TEST(Cfg80211, FindSsidInIes_Empty) {
  const uint8_t ies[] = {
      0x01, 0x08, 0x8c, 0x12, 0x98, 0x24, 0xb0, 0x48, 0x60, 0x6c,  // Supported rates
      0x07, 0x06, 0x55, 0x53, 0x20, 0x01, 0x0b, 0x1e,              // Country
  };

  auto ssid = brcmf_find_ssid_in_ies(ies, sizeof(ies));
  ASSERT_THAT(ssid, SizeIs(0));

  // Malformed IEs must not yield an SSID or be read past their end.
  const uint8_t trailing_tag[] = {0x00, 0x01, 'Z'};
  EXPECT_THAT(brcmf_find_ssid_in_ies(trailing_tag, 1), SizeIs(0));
  const uint8_t truncated_ssid[] = {0x00, 0x05, 'a', 'b'};
  EXPECT_THAT(brcmf_find_ssid_in_ies(truncated_ssid, sizeof(truncated_ssid)), SizeIs(0));
  // The fake SSID header inside this truncated element's body must not be parsed.
  const uint8_t truncated_other[] = {0x01, 0x05, 0x00, 0x01, 'a'};
  EXPECT_THAT(brcmf_find_ssid_in_ies(truncated_other, sizeof(truncated_other)), SizeIs(0));

  // An SSID IE that ends exactly at the end of the buffer is well formed.
  const uint8_t ssid_at_end[] = {0x01, 0x01, 0x82, 0x00, 0x02, 'o', 'k'};
  EXPECT_THAT(brcmf_find_ssid_in_ies(ssid_at_end, sizeof(ssid_at_end)), ElementsAre('o', 'k'));
}

TEST(Cfg80211, ChannelSwitchTest) {
  // The second and third arguments aren't required or used, so this is intended to test
  // a NULL first parameter.
  EXPECT_EQ(brcmf_notify_channel_switch(nullptr, nullptr, nullptr), ZX_ERR_INVALID_ARGS);
}

TEST(Cfg80211, ScanStatusReport) {
  std::string scan_status_report;

  // Check one status bit printed alone.
  EXPECT_EQ(ZX_ERR_UNAVAILABLE,
            brcmf_check_scan_status((1 << static_cast<size_t>(brcmf_scan_status_bit_t::ABORT)),
                                    &scan_status_report));

  EXPECT_EQ(scan_status_report, "ABORT (0x2)");

  // Check two status bits concatenated with '+'.
  EXPECT_EQ(
      ZX_ERR_UNAVAILABLE,
      brcmf_check_scan_status((1 << static_cast<size_t>(brcmf_scan_status_bit_t::BUSY)) |
                                  (1 << static_cast<size_t>(brcmf_scan_status_bit_t::SUPPRESS)),
                              &scan_status_report));

  EXPECT_EQ(scan_status_report, "BUSY+SUPPRESS (0x5)");

  // Check threes status bits concatenated with '+'.
  EXPECT_EQ(
      ZX_ERR_UNAVAILABLE,
      brcmf_check_scan_status((1 << static_cast<size_t>(brcmf_scan_status_bit_t::BUSY)) |
                                  (1 << static_cast<size_t>(brcmf_scan_status_bit_t::ABORT)) |
                                  (1 << static_cast<size_t>(brcmf_scan_status_bit_t::SUPPRESS)),
                              &scan_status_report));
  EXPECT_EQ(scan_status_report, "BUSY+ABORT+SUPPRESS (0x7)");
}

TEST(Cfg80211, EventStatusStrings) {
  EXPECT_STREQ(brcmf_fweh_get_event_status_str(BRCMF_E_STATUS_NO_NETWORKS),
               "BRCMF_E_STATUS_NO_NETWORKS");
  EXPECT_STREQ(brcmf_fweh_get_event_status_str(BRCMF_E_STATUS_NOCHANS), "BRCMF_E_STATUS_NOCHANS");
  // Status value 14 is unmapped between NOCHANS (13) and CS_ABORT (15) in Broadcom firmware.
  EXPECT_STREQ(brcmf_fweh_get_event_status_str(static_cast<brcmf_fweh_event_status_t>(14)),
               "(unknown)");
  EXPECT_EQ(static_cast<uint32_t>(BRCMF_E_STATUS_CS_ABORT), 15u);
  EXPECT_STREQ(brcmf_fweh_get_event_status_str(BRCMF_E_STATUS_CS_ABORT), "BRCMF_E_STATUS_CS_ABORT");
  EXPECT_EQ(static_cast<uint32_t>(BRCMF_E_STATUS_ERROR), 16u);
  EXPECT_STREQ(brcmf_fweh_get_event_status_str(BRCMF_E_STATUS_ERROR), "BRCMF_E_STATUS_ERROR");
  EXPECT_STREQ(brcmf_fweh_get_event_status_str(static_cast<brcmf_fweh_event_status_t>(99)),
               "(unknown)");
}

TEST(Cfg80211, PruneReasonStrings) {
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(0), "(unknown)");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(1), "BRCMF_E_PRUNE_ENCR_MISMATCH");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(5), "BRCMF_E_PRUNE_REG_PASSV");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(7), "BRCMF_E_PRUNE_RADAR");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(8), "BRCMF_E_PRUNE_RSN_MISMATCH");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(10), "BRCMF_E_PRUNE_BASIC_RATES");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(11), "(unknown)");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(12), "BRCMF_E_PRUNE_CIPHER_NA");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(13), "BRCMF_E_PRUNE_KNOWN_STA");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(14), "(unknown)");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(15), "BRCMF_E_PRUNE_WDS_PEER");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(17), "BRCMF_E_PRUNE_HOME_AP");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(18), "(unknown)");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(19), "(unknown)");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(20), "BRCMF_E_PRUNE_AUTH_RESP_MAC");
  EXPECT_STREQ(brcmf_fweh_get_prune_reason_str(27), "(unknown)");
}

}  // namespace
