// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_WLAN_DRIVERS_THIRD_PARTY_BROADCOM_BRCMFMAC_WME_RX_ERR_BACKOFF_H_
#define SRC_CONNECTIVITY_WLAN_DRIVERS_THIRD_PARTY_BROADCOM_BRCMFMAC_WME_RX_ERR_BACKOFF_H_

#include <netinet/if_ether.h>
#include <stddef.h>
#include <stdint.h>

#include <array>
#include <list>

namespace wlan::brcmfmac {

// Records a deauth at |current_log_count| and returns true if it fits within
// BRCMF_MAX_DEAUTHS_PER_HOUR. Otherwise returns false and leaves |deauth_times| as it is.
// |deauth_times| holds the most recent deauths as client stats log counts.
bool TryRecordHourlyDeauth(std::list<uint32_t>& deauth_times, uint32_t current_log_count);

// Decides when the driver may deauth for a high WME RX error rate.
//
// The first deauth on a BSSID is allowed right away. Each repeat on that BSSID must wait twice as
// long as the one before, from BRCMF_WME_RX_ERR_DEAUTH_BASE_BACKOFF_DUR up to
// BRCMF_WME_RX_ERR_DEAUTH_MAX_BACKOFF_DUR. A BSSID starts over after
// BRCMF_WME_RX_ERR_DEAUTH_RESET_DUR of clean polls in a row. Across all BSSIDs these deauths are
// limited to BRCMF_MAX_DEAUTHS_PER_HOUR.
//
// Time is counted in client stats log counts: one per 30s poll while connected.
class WmeRxErrBackoff {
 public:
  // Maximum number of BSSIDs tracked. The least recently used one is dropped to make room.
  static constexpr size_t kMaxBssids = 16;

  // Returns how many log counts a BSSID must wait after its |trigger_count|th deauth before the
  // next one.
  static uint32_t BackoffLogCounts(uint32_t trigger_count);

  // Call when a poll finds the WME RX error threshold hit on |bssid|. If a deauth should be sent
  // now, records it and returns how many deauths |bssid| has had, counting this one. Otherwise
  // returns 0. |deauth_triggered| says another deauth was already triggered on this poll.
  uint32_t TryRecordDeauth(const uint8_t bssid[ETH_ALEN], uint32_t current_log_count,
                           bool deauth_triggered);

  // Call when a poll on |bssid| is below the WME RX error threshold.
  void CountCleanPoll(const uint8_t bssid[ETH_ALEN]);

 private:
  struct Entry {
    std::array<uint8_t, ETH_ALEN> bssid = {};
    // Number of deauths on this BSSID since it was last reset.
    uint32_t trigger_count = 0;
    // Log count of the most recent deauth on this BSSID.
    uint32_t last_trigger_log_count = 0;
    // Clean polls in a row.
    uint32_t clean_log_count = 0;
  };

  // Returns the entry for |bssid|, or end() if it has none. A found entry becomes the most
  // recently used.
  std::list<Entry>::iterator Find(const uint8_t bssid[ETH_ALEN]);

  // The most recent deauths, across all BSSIDs.
  std::list<uint32_t> deauth_times_;
  // One entry per BSSID that has had a deauth, most recently used first.
  std::list<Entry> entries_;
};

}  // namespace wlan::brcmfmac

#endif  // SRC_CONNECTIVITY_WLAN_DRIVERS_THIRD_PARTY_BROADCOM_BRCMFMAC_WME_RX_ERR_BACKOFF_H_
