// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/wlan/drivers/third_party/broadcom/brcmfmac/wme_rx_err_backoff.h"

#include <zircon/time.h>

#include <gtest/gtest.h>

#include "src/connectivity/wlan/drivers/third_party/broadcom/brcmfmac/cfg80211.h"

namespace wlan::brcmfmac {
namespace {

// Durations as client stats log counts, the time unit WmeRxErrBackoff uses.
constexpr uint32_t LogCounts(zx_duration_t duration) {
  return static_cast<uint32_t>(duration / BRCMF_CONNECT_LOG_DUR);
}
constexpr uint32_t kBaseBackoff = LogCounts(BRCMF_WME_RX_ERR_DEAUTH_BASE_BACKOFF_DUR);
constexpr uint32_t kReset = LogCounts(BRCMF_WME_RX_ERR_DEAUTH_RESET_DUR);
constexpr uint32_t kHour = LogCounts(ZX_HOUR(1));

class WmeRxErrBackoffTest : public ::testing::Test {
 protected:
  // The poll at |now| finds the threshold hit on BSSID number |bssid|.
  uint32_t TryRecordDeauth(uint8_t bssid, uint32_t now, bool deauth_triggered = false) {
    return backoff_.TryRecordDeauth(Bssid(bssid).data(), now, deauth_triggered);
  }

  void CountCleanPolls(uint8_t bssid, uint32_t polls) {
    for (uint32_t i = 0; i < polls; i++) {
      backoff_.CountCleanPoll(Bssid(bssid).data());
    }
  }

  WmeRxErrBackoff backoff_;

 private:
  static std::array<uint8_t, ETH_ALEN> Bssid(uint8_t number) {
    return {0x12, 0x34, 0x56, 0x78, 0x9a, number};
  }
};

TEST_F(WmeRxErrBackoffTest, BackoffDoublesUpToMax) {
  // The wait after each deauth on one BSSID. Doubling 16h would give 32h, but the wait is capped
  // at 24h.
  constexpr zx_duration_t kWaits[] = {ZX_MIN(30), ZX_HOUR(1),  ZX_HOUR(2),  ZX_HOUR(4),
                                      ZX_HOUR(8), ZX_HOUR(16), ZX_HOUR(24), ZX_HOUR(24)};
  uint32_t now = 100;
  uint32_t count = 1;
  EXPECT_EQ(TryRecordDeauth(0, now), count);
  for (zx_duration_t wait : kWaits) {
    EXPECT_EQ(TryRecordDeauth(0, now + LogCounts(wait) - 1), 0u);
    now += LogCounts(wait);
    count++;
    EXPECT_EQ(TryRecordDeauth(0, now), count);
  }
}

TEST_F(WmeRxErrBackoffTest, BackoffIsPerBssid) {
  EXPECT_EQ(TryRecordDeauth(0, 10), 1u);
  EXPECT_EQ(TryRecordDeauth(0, 20), 0u);
  EXPECT_EQ(TryRecordDeauth(1, 20), 1u);
}

TEST_F(WmeRxErrBackoffTest, HourlyLimitAcrossBssids) {
  ASSERT_EQ(BRCMF_MAX_DEAUTHS_PER_HOUR, 2);
  EXPECT_EQ(TryRecordDeauth(0, 10), 1u);
  EXPECT_EQ(TryRecordDeauth(1, 11), 1u);
  // The third BSSID has no backoff, but two deauths have already happened this hour.
  EXPECT_EQ(TryRecordDeauth(2, 12), 0u);
  // It may deauth once the first deauth is more than an hour old.
  EXPECT_EQ(TryRecordDeauth(2, 10 + kHour), 0u);
  EXPECT_EQ(TryRecordDeauth(2, 10 + kHour + 1), 1u);
}

TEST_F(WmeRxErrBackoffTest, NoDeauthWhenAnotherWasTriggered) {
  EXPECT_EQ(TryRecordDeauth(0, 10, /*deauth_triggered=*/true), 0u);
  // The skipped deauth started no backoff and used none of the hourly limit.
  EXPECT_EQ(TryRecordDeauth(0, 11), 1u);
  EXPECT_EQ(TryRecordDeauth(1, 12), 1u);
  EXPECT_EQ(TryRecordDeauth(2, 13), 0u);
}

TEST_F(WmeRxErrBackoffTest, CleanPollsResetBackoff) {
  EXPECT_EQ(TryRecordDeauth(0, 0), 1u);
  EXPECT_EQ(TryRecordDeauth(0, kBaseBackoff), 2u);

  // One clean poll short of the reset, the BSSID keeps its count.
  CountCleanPolls(0, kReset - 1);
  EXPECT_EQ(TryRecordDeauth(0, kReset), 3u);

  CountCleanPolls(0, kReset);
  EXPECT_EQ(TryRecordDeauth(0, 3 * kReset), 1u);
}

TEST_F(WmeRxErrBackoffTest, ThresholdPollBreaksCleanStreak) {
  EXPECT_EQ(TryRecordDeauth(0, 0), 1u);
  EXPECT_EQ(TryRecordDeauth(0, kBaseBackoff), 2u);

  // The backoff refuses a deauth on this poll, but the poll still breaks the clean streak. So the
  // clean polls before it and after it do not add up to a reset.
  CountCleanPolls(0, kReset - 1);
  EXPECT_EQ(TryRecordDeauth(0, kBaseBackoff + 1), 0u);
  CountCleanPolls(0, kReset - 1);
  EXPECT_EQ(TryRecordDeauth(0, 3 * kReset), 3u);
}

TEST_F(WmeRxErrBackoffTest, OnlyTracksBssidsThatDeauthed) {
  // Three deauths on BSSID 0. It must now wait four times the base backoff.
  EXPECT_EQ(TryRecordDeauth(0, 0), 1u);
  EXPECT_EQ(TryRecordDeauth(0, kBaseBackoff), 2u);
  EXPECT_EQ(TryRecordDeauth(0, 3 * kBaseBackoff), 3u);

  // As many other BSSIDs as the list holds hit the threshold. The hourly limit lets the first one
  // deauth and refuses the rest, so the rest must not take a place in the list.
  uint32_t now = 3 * kBaseBackoff;
  for (uint8_t bssid = 1; bssid <= WmeRxErrBackoff::kMaxBssids; bssid++) {
    now++;
    EXPECT_EQ(TryRecordDeauth(bssid, now), bssid == 1 ? 1u : 0u);
  }

  // So BSSID 0 still has its backoff. The hourly limit would allow a deauth here.
  EXPECT_EQ(TryRecordDeauth(0, now + kHour + 1), 0u);
  EXPECT_EQ(TryRecordDeauth(0, 7 * kBaseBackoff), 4u);
}

TEST_F(WmeRxErrBackoffTest, EvictsLeastRecentlyUsedBssid) {
  // Deauths this far apart never hit the hourly limit or the base backoff.
  constexpr uint32_t kStep = kHour / 2 + 1;
  ASSERT_GE(kStep, kBaseBackoff);
  uint32_t now = 0;
  auto deauth = [&](uint8_t bssid) {
    now += kStep;
    return TryRecordDeauth(bssid, now);
  };

  // BSSID 1 is used before BSSID 0's second deauth, so 1 is the least recently used.
  EXPECT_EQ(deauth(0), 1u);
  EXPECT_EQ(deauth(1), 1u);
  EXPECT_EQ(deauth(0), 2u);
  // The last of these is one BSSID more than the list holds.
  for (uint8_t bssid = 2; bssid <= WmeRxErrBackoff::kMaxBssids; bssid++) {
    EXPECT_EQ(deauth(bssid), 1u);
  }

  // BSSID 0 kept its count. BSSID 1 was dropped and starts over.
  EXPECT_EQ(deauth(0), 3u);
  EXPECT_EQ(deauth(1), 1u);
}

}  // namespace
}  // namespace wlan::brcmfmac
