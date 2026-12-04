// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BLOCK_DRIVERS_UFS_HIBERNATE_STATS_H_
#define SRC_DEVICES_BLOCK_DRIVERS_UFS_HIBERNATE_STATS_H_

#include <lib/fit/function.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <lib/zx/clock.h>
#include <lib/zx/time.h>

#include <cstdint>
#include <mutex>
#include <utility>

namespace ufs {

// Accounts the time the UniPro link spends in Hibern8, for the HIBERN8 state residency reported
// over fuchsia.hardware.power.stats, which Starnix serves as the ufs_stats sysfs nodes read by the
// Android PowerStats HAL.
//
// The snapshot follows the fuchsia.hardware.power.stats definitions: |entry_count| counts every
// entry into Hibern8 and |total_time| includes the period in progress, if any, up to the time of
// the snapshot.
//
// Only Hibern8 entered and exited by the driver with DME_HIBERNATE_ENTER / DME_HIBERNATE_EXIT is
// recorded; Auto-Hibern8 is not. See DeviceManager::SuspendPowerLocked() for why.
//
// Times are on the boot timeline, so that a Hibern8 period spanning a system suspend includes the
// time spent suspended: the driver only enters software Hibern8 for runtime device Sleep and for
// system suspend, and a runtime Sleep period often carries over into a system suspend, so on the
// monotonic timeline much of the Hibern8 residency would be hidden. The clock is read under the
// lock, so that the recorded times are ordered consistently with the snapshots and |total_time|
// never decreases.
class HibernateStats {
 public:
  using Clock = fit::function<zx::time_boot()>;

  struct Snapshot {
    // Total time spent in Hibern8, including the period in progress, if any.
    zx::duration total_time;
    // Number of entries into Hibern8, including the period in progress, if any.
    uint64_t entry_count = 0;
    // Time of the last entry into Hibern8, or zero if Hibern8 was never entered.
    zx::time_boot last_enter_time;
  };

  // |clock| is called with the lock held, so it must not call back into this object.
  explicit HibernateStats(Clock clock = [] { return zx::clock::get_boot(); })
      : clock_(std::move(clock)) {}

  // Records that the link entered Hibern8. Does nothing if the link is already recorded as being in
  // Hibern8, so that the period in progress is neither counted twice nor restarted.
  void RecordEnter() TA_EXCL(lock_);

  // Records that the link left Hibern8. Does nothing if the link is not recorded as being in
  // Hibern8.
  void RecordExit() TA_EXCL(lock_);

  Snapshot GetSnapshot() const TA_EXCL(lock_);

 private:
  const Clock clock_;
  mutable std::mutex lock_;
  bool in_hibernate_ TA_GUARDED(lock_) = false;
  // Time spent in Hibern8 over completed periods.
  zx::duration completed_time_ TA_GUARDED(lock_);
  uint64_t entry_count_ TA_GUARDED(lock_) = 0;
  zx::time_boot last_enter_time_ TA_GUARDED(lock_);
};

}  // namespace ufs

#endif  // SRC_DEVICES_BLOCK_DRIVERS_UFS_HIBERNATE_STATS_H_
