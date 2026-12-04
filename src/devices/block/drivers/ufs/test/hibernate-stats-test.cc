// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <gtest/gtest.h>

#include "src/devices/block/drivers/ufs/hibernate_stats.h"

namespace ufs {
namespace {

constexpr zx::time_boot kStart(ZX_SEC(100));

class HibernateStatsTest : public ::testing::Test {
 protected:
  zx::time_boot now_ = kStart;
  HibernateStats stats_{[this] { return now_; }};
};

TEST_F(HibernateStatsTest, InitiallyEmpty) {
  HibernateStats::Snapshot snapshot = stats_.GetSnapshot();
  EXPECT_EQ(snapshot.total_time, zx::duration(0));
  EXPECT_EQ(snapshot.entry_count, 0u);
  EXPECT_EQ(snapshot.last_enter_time, zx::time_boot(0));
}

TEST_F(HibernateStatsTest, PeriodInProgressIsCountedAndTimed) {
  stats_.RecordEnter();
  HibernateStats::Snapshot snapshot = stats_.GetSnapshot();
  EXPECT_EQ(snapshot.entry_count, 1u);
  EXPECT_EQ(snapshot.total_time, zx::duration(0));
  EXPECT_EQ(snapshot.last_enter_time, kStart);

  now_ += zx::msec(5);
  snapshot = stats_.GetSnapshot();
  EXPECT_EQ(snapshot.entry_count, 1u);
  EXPECT_EQ(snapshot.total_time, zx::msec(5));

  // Exiting completes the period without changing what was already reported.
  stats_.RecordExit();
  now_ += zx::msec(5);
  snapshot = stats_.GetSnapshot();
  EXPECT_EQ(snapshot.entry_count, 1u);
  EXPECT_EQ(snapshot.total_time, zx::msec(5));
}

TEST_F(HibernateStatsTest, PeriodsAccumulate) {
  stats_.RecordEnter();
  now_ += zx::msec(3);
  stats_.RecordExit();
  now_ += zx::msec(7);
  stats_.RecordEnter();
  now_ += zx::msec(7);
  stats_.RecordExit();
  HibernateStats::Snapshot snapshot = stats_.GetSnapshot();
  EXPECT_EQ(snapshot.total_time, zx::msec(10));
  EXPECT_EQ(snapshot.entry_count, 2u);
  EXPECT_EQ(snapshot.last_enter_time, kStart + zx::msec(10));
}

TEST_F(HibernateStatsTest, UnpairedExitIsIgnored) {
  stats_.RecordExit();
  now_ += zx::msec(1);
  stats_.RecordEnter();
  now_ += zx::msec(1);
  stats_.RecordExit();
  now_ += zx::msec(3);
  stats_.RecordExit();
  HibernateStats::Snapshot snapshot = stats_.GetSnapshot();
  EXPECT_EQ(snapshot.total_time, zx::msec(1));
  EXPECT_EQ(snapshot.entry_count, 1u);
}

TEST_F(HibernateStatsTest, RepeatedEnterContinuesPeriod) {
  stats_.RecordEnter();
  now_ += zx::msec(4);
  const zx::duration total_before = stats_.GetSnapshot().total_time;
  stats_.RecordEnter();
  // A repeated entry neither counts again nor restarts the period, so the reported time keeps
  // growing from the first entry.
  HibernateStats::Snapshot snapshot = stats_.GetSnapshot();
  EXPECT_EQ(snapshot.entry_count, 1u);
  EXPECT_EQ(snapshot.last_enter_time, kStart);
  EXPECT_EQ(snapshot.total_time, total_before);
  now_ += zx::msec(2);
  stats_.RecordExit();
  snapshot = stats_.GetSnapshot();
  EXPECT_EQ(snapshot.total_time, zx::msec(6));
  EXPECT_EQ(snapshot.entry_count, 1u);
}

}  // namespace
}  // namespace ufs
