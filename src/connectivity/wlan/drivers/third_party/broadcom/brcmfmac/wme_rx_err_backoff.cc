// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/wlan/drivers/third_party/broadcom/brcmfmac/wme_rx_err_backoff.h"

#include <string.h>
#include <zircon/assert.h>

#include <algorithm>

#include "src/connectivity/wlan/drivers/third_party/broadcom/brcmfmac/cfg80211.h"

namespace wlan::brcmfmac {

bool TryRecordHourlyDeauth(std::list<uint32_t>& deauth_times, uint32_t current_log_count) {
  if (deauth_times.size() >= BRCMF_MAX_DEAUTHS_PER_HOUR) {
    if ((current_log_count - deauth_times.front()) <= ZX_HOUR(1) / BRCMF_CONNECT_LOG_DUR) {
      return false;
    }
    // It has been more than an hour since the oldest recorded deauth.
    deauth_times.pop_front();
  }
  deauth_times.push_back(current_log_count);
  return true;
}

uint32_t WmeRxErrBackoff::BackoffLogCounts(uint32_t trigger_count) {
  ZX_DEBUG_ASSERT(trigger_count > 0);
  constexpr uint32_t kBaseBackoff =
      BRCMF_WME_RX_ERR_DEAUTH_BASE_BACKOFF_DUR / BRCMF_CONNECT_LOG_DUR;
  constexpr uint32_t kMaxBackoff = BRCMF_WME_RX_ERR_DEAUTH_MAX_BACKOFF_DUR / BRCMF_CONNECT_LOG_DUR;
  // Doubling stops here so the shift cannot overflow. It must still reach the maximum backoff.
  constexpr uint32_t kMaxShift = 6;
  static_assert((kBaseBackoff << kMaxShift) >= kMaxBackoff);
  const uint32_t shift = std::min<uint32_t>(trigger_count - 1, kMaxShift);
  return std::min<uint32_t>(kBaseBackoff << shift, kMaxBackoff);
}

std::list<WmeRxErrBackoff::Entry>::iterator WmeRxErrBackoff::Find(const uint8_t bssid[ETH_ALEN]) {
  for (auto it = entries_.begin(); it != entries_.end(); ++it) {
    if (memcmp(it->bssid.data(), bssid, ETH_ALEN) == 0) {
      // Move the matched entry to the front of the list so it becomes the most recently used.
      entries_.splice(entries_.begin(), entries_, it);
      return it;
    }
  }
  return entries_.end();
}

uint32_t WmeRxErrBackoff::TryRecordDeauth(const uint8_t bssid[ETH_ALEN], uint32_t current_log_count,
                                          bool deauth_triggered) {
  auto entry = Find(bssid);
  // A BSSID with no entry has had no WME RX error deauth, so it has no backoff to wait out.
  if (entry != entries_.end()) {
    // Any poll that hits the WME RX error threshold breaks the BSSID's clean streak, even if
    // backoff or an RX freeze deauth keeps us from sending a WME deauth right now.
    entry->clean_log_count = 0;
    if ((current_log_count - entry->last_trigger_log_count) <
        BackoffLogCounts(entry->trigger_count)) {
      return 0;
    }
  }
  // Skip the WME deauth if an RX freeze already triggered one on this poll. The backoff is per
  // BSSID, so the hourly limit is what bounds deauths for a client that keeps moving between
  // BSSIDs.
  if (deauth_triggered || !TryRecordHourlyDeauth(deauth_times_, current_log_count)) {
    return 0;
  }
  if (entry == entries_.end()) {
    // Start tracking this BSSID. If the list is full, drop the least recently used one.
    if (entries_.size() >= kMaxBssids) {
      entries_.pop_back();
    }
    entry = entries_.emplace(entries_.begin());
    memcpy(entry->bssid.data(), bssid, ETH_ALEN);
  }
  entry->trigger_count++;
  entry->last_trigger_log_count = current_log_count;
  return entry->trigger_count;
}

void WmeRxErrBackoff::CountCleanPoll(const uint8_t bssid[ETH_ALEN]) {
  auto entry = Find(bssid);
  if (entry == entries_.end()) {
    return;
  }
  constexpr uint32_t kResetLogCounts = BRCMF_WME_RX_ERR_DEAUTH_RESET_DUR / BRCMF_CONNECT_LOG_DUR;
  entry->clean_log_count++;
  if (entry->clean_log_count >= kResetLogCounts) {
    entries_.erase(entry);
  }
}

}  // namespace wlan::brcmfmac
