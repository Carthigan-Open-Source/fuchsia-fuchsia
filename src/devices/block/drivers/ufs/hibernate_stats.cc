// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/block/drivers/ufs/hibernate_stats.h"

namespace ufs {

void HibernateStats::RecordEnter() {
  std::scoped_lock lock(lock_);
  if (in_hibernate_) {
    return;
  }
  last_enter_time_ = clock_();
  entry_count_++;
  in_hibernate_ = true;
}

void HibernateStats::RecordExit() {
  std::scoped_lock lock(lock_);
  if (!in_hibernate_) {
    return;
  }
  completed_time_ += clock_() - last_enter_time_;
  in_hibernate_ = false;
}

HibernateStats::Snapshot HibernateStats::GetSnapshot() const {
  std::scoped_lock lock(lock_);
  Snapshot snapshot{
      .total_time = completed_time_,
      .entry_count = entry_count_,
      .last_enter_time = last_enter_time_,
  };
  if (in_hibernate_) {
    snapshot.total_time += clock_() - last_enter_time_;
  }
  return snapshot;
}

}  // namespace ufs
