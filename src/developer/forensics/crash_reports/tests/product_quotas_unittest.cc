// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/crash_reports/product_quotas.h"

#include <lib/async/dispatcher.h>
#include <lib/zx/time.h>

#include <cstdint>
#include <format>
#include <memory>
#include <optional>
#include <string>

#include <gtest/gtest.h>

#include "src/developer/forensics/testing/stubs/utc_clock_ready_watcher.h"
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/files/scoped_temp_dir.h"
#include "src/lib/timekeeper/async_test_clock.h"
#include "src/lib/timekeeper/test_clock.h"

namespace forensics::crash_reports {
namespace {

using ::testing::HasSubstr;
using ::testing::TestParamInfo;
using ::testing::ValuesIn;
using ::testing::WithParamInterface;

constexpr char kJsonName[] = "product_quotas.json";
constexpr uint64_t kDefaultQuota = 5;
constexpr zx::duration kDay = zx::hour(24);
constexpr zx::duration kNegativeResetOffset = zx::min(-10);
constexpr zx::duration kPositiveResetOffset = zx::min(10);

// Using an arbitrary, non-hour offset to avoid uncaught bugs from, for example, the monotonic and
// UTC clocks passing midnight at the same time.
constexpr zx::duration kUtcOffsetFromMonotonic = zx::hour(53) + zx::min(14) + zx::sec(52);

class ProductQuotasTest : public UnitTestFixture {
 public:
  ProductQuotasTest() : clock_(dispatcher()) {}

  void SetUp() override { MakeNewProductQuotas(kDefaultQuota); }

 protected:
  void StartClock() { utc_clock_ready_watcher_.StartClock(); }

  std::string QuotasJsonPath() { return files::JoinPath(tmp_dir_.path(), kJsonName); }

  std::string ReadQuotasJson() {
    std::string json;
    files::ReadFileToString(QuotasJsonPath(), &json);
    return json;
  }

  void MakeNewProductQuotas(std::optional<uint64_t> quota, zx::duration reset_offset = zx::min(0)) {
    // Clear callbacks to avoid ASAN failures due to callbacks from the old |product_quotas_| being
    // called.
    utc_clock_ready_watcher_.ClearCallbacks();
    product_quotas_ = std::make_unique<ProductQuotas>(&clock_, quota, QuotasJsonPath(),
                                                      &utc_clock_ready_watcher_, reset_offset);
  }

  std::unique_ptr<ProductQuotas> product_quotas_;
  stubs::UtcClockReadyWatcher utc_clock_ready_watcher_;

 private:
  timekeeper::AsyncTestClock clock_;
  files::ScopedTempDir tmp_dir_;
};

using ProductQuotasDeathTest = ProductQuotasTest;

TEST_F(ProductQuotasTest, HasQuotaRemaining_InsertsProduct) {
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
  EXPECT_EQ(ReadQuotasJson(), R"({
    "quotas": {
        "some name-some version": 5
    }
})");
}

TEST_F(ProductQuotasTest, HasQuotaRemaining_InsertsProductWithoutVersion) {
  const Product product{
      .name = "some name",
      .version = ErrorOrString(Error::kMissingValue),
      .channel = ErrorOrString(Error::kMissingValue),
  };

  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
  EXPECT_EQ(ReadQuotasJson(), R"({
    "quotas": {
        "some name": 5
    }
})");
}

TEST_F(ProductQuotasTest, HasQuotaRemaining_Unlimited) {
  MakeNewProductQuotas(std::nullopt);

  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
  EXPECT_FALSE(files::IsFile(QuotasJsonPath()));
}

TEST_F(ProductQuotasTest, DecrementRemainingQuota) {
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  // Query for product to get it inserted first
  product_quotas_->HasQuotaRemaining(product);
  product_quotas_->DecrementRemainingQuota(product);

  EXPECT_EQ(ReadQuotasJson(), R"({
    "quotas": {
        "some name-some version": 4
    }
})");
}

TEST_F(ProductQuotasTest, DecrementRemainingQuota_Unlimited) {
  MakeNewProductQuotas(std::nullopt);

  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  // Query for product to get it (potentially) inserted first
  product_quotas_->HasQuotaRemaining(product);
  product_quotas_->DecrementRemainingQuota(product);

  EXPECT_FALSE(files::IsFile(QuotasJsonPath()));
}

TEST_F(ProductQuotasDeathTest, DecrementRemainingQuota) {
  MakeNewProductQuotas(1);
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
  product_quotas_->DecrementRemainingQuota(product);
  ASSERT_DEATH(
      { product_quotas_->DecrementRemainingQuota(product); },
      HasSubstr("Check failed: remaining_quotas_[key] > 0"));
}

TEST_F(ProductQuotasTest, NoQuotaRemaining) {
  MakeNewProductQuotas(1);
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
  product_quotas_->DecrementRemainingQuota(product);
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  EXPECT_EQ(ReadQuotasJson(), R"({
    "quotas": {
        "some name-some version": 0
    }
})");
}

TEST_F(ProductQuotasTest, ReinitializesFromJson) {
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));

  const Product another_product{
      .name = "another name",
      .version = ErrorOrString("another version"),
      .channel = ErrorOrString("another channel"),
  };

  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(another_product));
  product_quotas_->DecrementRemainingQuota(another_product);

  EXPECT_EQ(ReadQuotasJson(), R"({
    "quotas": {
        "some name-some version": 5,
        "another name-another version": 4
    }
})");

  MakeNewProductQuotas(kDefaultQuota);
  product_quotas_->DecrementRemainingQuota(another_product);

  EXPECT_EQ(ReadQuotasJson(), R"({
    "quotas": {
        "some name-some version": 5,
        "another name-another version": 3
    }
})");
}

TEST_F(ProductQuotasTest, NoQuota_DeletesJson) {
  ASSERT_TRUE(files::WriteFile(QuotasJsonPath(), "Test data"));
  ASSERT_FALSE(ReadQuotasJson().empty());

  MakeNewProductQuotas(std::nullopt);

  EXPECT_FALSE(files::IsFile(QuotasJsonPath()));
}

TEST_F(ProductQuotasTest, InsertTimeIntoJson) {
  StartClock();

  // 259200000000000 is January 04 1970 00:00:00, which is the next midnight after the starting
  // point for MonotonicTestClockBase.
  EXPECT_EQ(ReadQuotasJson(), R"({
    "next_reset_time_utc_nanos": 259200000000000
})");
}

TEST_F(ProductQuotasTest, Clock_NeverStarts) {
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };
  MakeNewProductQuotas(1);
  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));

  // Exhaust quota
  product_quotas_->DecrementRemainingQuota(product);
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  RunLoopFor(zx::hour(12));

  // Make new ProductQuota to force it to start a new reset period because no UTC time was persisted
  // in JSON.
  MakeNewProductQuotas(1);

  // Run loop past the UTC deadline without starting the clock.
  RunLoopFor(zx::hour(13));
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Run loop past the 24 hour reset.
  RunLoopFor(zx::hour(12));
  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));

  // Exhaust quota
  product_quotas_->DecrementRemainingQuota(product);
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Run loop past the 24 hour reset again.
  RunLoopFor(zx::hour(25));
  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
}

TEST_F(ProductQuotasTest, Clock_StartBeforeDeadlineWithNegativeOffset) {
  // 259200000000000 is January 04 1970 00:00:00
  // AsyncTestClock starting point is 191692000000000, January 03 1970 05:14:52
  // Reset should be executed on January 03 1970 23:50:00
  const std::string json = R"({
    "next_reset_time_utc_nanos": 259200000000000,
    "quotas": {
        "some name-some version": 0
    }
  })";
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };
  ASSERT_TRUE(files::WriteFile(QuotasJsonPath(), json));

  MakeNewProductQuotas(1, kNegativeResetOffset);
  StartClock();
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Clock time: January 03 1970 23:50:52
  RunLoopFor(zx::hour(18) + zx::min(36));
  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));

  // Exhaust quota.
  product_quotas_->DecrementRemainingQuota(product);
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Run loop past the 24 hour fallback (which should have been cancelled).
  // Clock time: January 04 1970 11:50:52
  RunLoopFor(zx::hour(12));
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Run loop past the new UTC deadline.
  // Clock time: January 04 1970 23:50:52
  RunLoopFor(zx::hour(12));
  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
}

TEST_F(ProductQuotasTest, Clock_StartBeforeDeadlineWithPositiveOffset) {
  // 259200000000000 is January 04 1970 00:00:00
  // AsyncTestClock starting point is 191692000000000, January 03 1970 05:14:52
  // Reset should be executed on January 04 1970 00:10:00
  const std::string json = R"({
    "next_reset_time_utc_nanos": 259200000000000,
    "quotas": {
        "some name-some version": 0
    }
  })";
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };
  ASSERT_TRUE(files::WriteFile(QuotasJsonPath(), json));

  MakeNewProductQuotas(1, kPositiveResetOffset);
  StartClock();
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Clock time: January 04 1970 00:10:52
  RunLoopFor(zx::hour(18) + zx::min(56));
  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));

  // Exhaust quota
  product_quotas_->DecrementRemainingQuota(product);
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Run loop past the 24 hour fallback (which should have been cancelled).
  // Clock time: January 04 1970 12:50:52
  RunLoopFor(zx::hour(12));
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Run loop past the new UTC deadline.
  // Clock time: January 05 1970 00:10:52
  RunLoopFor(zx::hour(12));
  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
}

TEST_F(ProductQuotasTest, Clock_StartAfterDeadlineWithNegativeOffset) {
  // 259200000000000 is January 04 1970 00:00:00
  // AsyncTestClock starting point is 191692000000000, January 03 1970 05:14:52
  // Reset should be executed on January 03 1970 23:50:00
  const std::string json = R"({
    "next_reset_time_utc_nanos": 259200000000000,
    "quotas": {
        "some name-some version": 0
    }
  })";
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };
  ASSERT_TRUE(files::WriteFile(QuotasJsonPath(), json));

  MakeNewProductQuotas(1, kNegativeResetOffset);
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Run loop past the UTC deadline without starting the clock.
  // Clock Time: January 03 1970 23:50:52
  RunLoopFor(zx::hour(18) + zx::min(36));
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  StartClock();
  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));

  // Exhaust quota
  product_quotas_->DecrementRemainingQuota(product);
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Run loop past the 24 hour fallback (which should have been cancelled).
  // Clock time: January 04 1970 11:50:52
  RunLoopFor(zx::hour(12));
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Run loop past the new UTC deadline.
  // Clock time: January 04 1970 23:10:52
  RunLoopFor(zx::hour(12));
  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
}

TEST_F(ProductQuotasTest, Clock_StartAfterDeadlineWithPositiveOffset) {
  // 259200000000000 is January 04 1970 00:00:00
  // AsyncTestClock starting point is 191692000000000, January 03 1970 05:14:52
  // Reset should be executed on January 04 1970 00:50:00
  const std::string json = R"({
    "next_reset_time_utc_nanos": 259200000000000,
    "quotas": {
        "some name-some version": 0
    }
  })";
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };
  ASSERT_TRUE(files::WriteFile(QuotasJsonPath(), json));

  MakeNewProductQuotas(1, kNegativeResetOffset);
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Run loop past the UTC deadline without starting the clock.
  // Clock Time: January 04 1970 00:50:52
  RunLoopFor(zx::hour(18) + zx::min(56));
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  StartClock();
  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));

  // Exhaust quota
  product_quotas_->DecrementRemainingQuota(product);
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Run loop past the 24 hour fallback (which should have been cancelled).
  // Clock time: January 04 1970 12:50:52
  RunLoopFor(zx::hour(12));
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Run loop past the new UTC deadline.
  // Clock time: January 05 1970 00:10:52
  RunLoopFor(zx::hour(12));
  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
}

TEST_F(ProductQuotasTest, ResetAtMidnightWithNegativeOffset) {
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  // AsyncTestClock starting point is 191692000000000, January 03 1970 05:14:52
  // Reset should be executed on January 03 1970 23:50:00
  MakeNewProductQuotas(1, kNegativeResetOffset);
  StartClock();

  // Clock Time: January 03 1970 23:45:52
  RunLoopFor(zx::hour(18) + zx::min(31));

  // 259200000000000 is January 04 1970 00:00:00
  EXPECT_EQ(ReadQuotasJson(), R"({
    "next_reset_time_utc_nanos": 259200000000000
})");

  // Clock Time: January 03 1970 23:50:52
  RunLoopFor(zx::min(5));

  // Query remaining quota to trigger lazy reset.
  product_quotas_->HasQuotaRemaining(product);

  // 345600000000000 is January 05 1970 00:00:00
  EXPECT_EQ(ReadQuotasJson(), R"({
    "next_reset_time_utc_nanos": 345600000000000,
    "quotas": {
        "some name-some version": 1
    }
})");
}

TEST_F(ProductQuotasTest, ResetAtMidnightWithPositiveOffset) {
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  // AsyncTestClock starting point is 191692000000000, January 03 1970 05:14:52
  // Reset should be executed on January 04 1970 00:10:00
  MakeNewProductQuotas(1, kPositiveResetOffset);
  StartClock();

  // Clock Time: January 04 1970 00:05:52
  RunLoopFor(zx::hour(18) + zx::min(51));

  // 259200000000000 is January 04 1970 00:00:00
  EXPECT_EQ(ReadQuotasJson(), R"({
    "next_reset_time_utc_nanos": 259200000000000
})");

  // Clock Time: January 04 1970 00:10:52
  RunLoopFor(zx::min(5));

  // Query remaining quota to trigger lazy reset.
  product_quotas_->HasQuotaRemaining(product);

  // 345600000000000 is January 05 1970 00:00:00
  EXPECT_EQ(ReadQuotasJson(), R"({
    "next_reset_time_utc_nanos": 345600000000000,
    "quotas": {
        "some name-some version": 1
    }
})");
}

TEST_F(ProductQuotasTest, TimeFromJson) {
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  StartClock();

  // 259200000000000 is January 04 1970 00:00:00
  EXPECT_EQ(ReadQuotasJson(), R"({
    "next_reset_time_utc_nanos": 259200000000000
})");

  // Make new ProductQuotas to force it to read from JSON.
  MakeNewProductQuotas(5);
  RunLoopFor(zx::hour(25));

  // Query remaining quota to trigger lazy reset.
  product_quotas_->HasQuotaRemaining(product);

  // 345600000000000 is January 05 1970 00:00:00
  EXPECT_EQ(ReadQuotasJson(), R"({
    "next_reset_time_utc_nanos": 345600000000000,
    "quotas": {
        "some name-some version": 5
    }
})");
}

TEST_F(ProductQuotasTest, LazilyResetIfPastBootDeadline) {
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  timekeeper::TestClock clock;
  clock.SetBoot(zx::time_boot(0));
  clock.SetMonotonic(zx::time_monotonic(0));
  clock.SetUtc(timekeeper::time_utc(kUtcOffsetFromMonotonic.get()));

  product_quotas_ = std::make_unique<ProductQuotas>(&clock, /*quota=*/1, QuotasJsonPath(),
                                                    &utc_clock_ready_watcher_, zx::duration(0));

  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
  product_quotas_->DecrementRemainingQuota(product);
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // The UTC clock hasn't become accurate, so resets will occur based on the boot timeline. Act like
  // the system suspended long enough for the boot clock to go past the 24 hour deadline.
  clock.SetBoot(clock.BootNow() + zx::hour(25));
  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
}

TEST_F(ProductQuotasTest, LazilyResetIfPastUtcDeadline) {
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  timekeeper::TestClock clock;
  clock.SetBoot(zx::time_boot(0));
  clock.SetMonotonic(zx::time_monotonic(0));
  clock.SetUtc(timekeeper::time_utc(kUtcOffsetFromMonotonic.get()));

  // Clear callbacks to avoid ASAN failures due to callbacks from the old |product_quotas_| being
  // called.
  utc_clock_ready_watcher_.ClearCallbacks();
  product_quotas_ = std::make_unique<ProductQuotas>(&clock, /*quota=*/1, QuotasJsonPath(),
                                                    &utc_clock_ready_watcher_, zx::duration(0));

  StartClock();

  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
  product_quotas_->DecrementRemainingQuota(product);
  EXPECT_FALSE(product_quotas_->HasQuotaRemaining(product));

  // Act like the system suspended long enough for the UTC clock to go past the midnight deadline.
  timekeeper::time_utc utc_time;
  ASSERT_EQ(clock.UtcNow(&utc_time), ZX_OK);
  clock.SetUtc(utc_time + zx::hour(18) + zx::min(46));

  EXPECT_TRUE(product_quotas_->HasQuotaRemaining(product));
}

struct MultiDayResetParam {
  std::string test_name;
  zx::duration reset_offset;
  timekeeper::time_utc crash_time;
  timekeeper::time_utc expected_next_reset_utc;
};

class ProductQuotasMultiDayResetTest : public ProductQuotasTest,
                                       public WithParamInterface<MultiDayResetParam> {};

TEST_P(ProductQuotasMultiDayResetTest, LazilyResetsOnceAfterMultipleDays) {
  const MultiDayResetParam& params = GetParam();
  const Product product{
      .name = "some name",
      .version = ErrorOrString("some version"),
      .channel = ErrorOrString("some channel"),
  };

  timekeeper::TestClock clock;
  clock.SetBoot(zx::time_boot(0));
  clock.SetMonotonic(zx::time_monotonic(0));
  clock.SetUtc(timekeeper::time_utc(kUtcOffsetFromMonotonic.get()));

  stubs::UtcClockReadyWatcher utc_clock_ready_watcher;
  ProductQuotas product_quotas(&clock, /*quota=*/1, QuotasJsonPath(), &utc_clock_ready_watcher,
                               params.reset_offset);

  utc_clock_ready_watcher.StartClock();

  EXPECT_TRUE(product_quotas.HasQuotaRemaining(product));
  product_quotas.DecrementRemainingQuota(product);
  EXPECT_FALSE(product_quotas.HasQuotaRemaining(product));

  // Advance several days without any crash reports so |next_reset_utc_time_| falls multiple days
  // behind the current UTC time.
  clock.SetUtc(params.crash_time);

  EXPECT_TRUE(product_quotas.HasQuotaRemaining(product));
  EXPECT_EQ(ReadQuotasJson(), std::format(R"({{
    "next_reset_time_utc_nanos": {},
    "quotas": {{
        "some name-some version": 1
    }}
}})",
                                          params.expected_next_reset_utc.get()));

  // Exhaust quota and verify subsequent reports do not trigger additional resets.
  product_quotas.DecrementRemainingQuota(product);
  EXPECT_FALSE(product_quotas.HasQuotaRemaining(product));

  // Verify the next scheduled reset does not trigger early and triggers on time.
  clock.SetUtc(params.expected_next_reset_utc + params.reset_offset - zx::nsec(1));
  EXPECT_FALSE(product_quotas.HasQuotaRemaining(product));

  clock.SetUtc(params.expected_next_reset_utc + params.reset_offset);
  EXPECT_TRUE(product_quotas.HasQuotaRemaining(product));
}

INSTANTIATE_TEST_SUITE_P(
    WithVariousOffsetsAndTimes, ProductQuotasMultiDayResetTest,
    ValuesIn<MultiDayResetParam>({
        {
            .test_name = "ZeroOffsetMidday",
            .reset_offset = zx::min(0),
            // January 08 1970 12:00:00 -> next reset January 09 1970 00:00:00.
            .crash_time = timekeeper::time_utc((7 * kDay + zx::hour(12)).get()),
            .expected_next_reset_utc = timekeeper::time_utc((8 * kDay).get()),
        },
        {
            .test_name = "NegativeOffsetAfterWindowBeforeMidnight",
            .reset_offset = kNegativeResetOffset,
            // January 08 1970 23:55:00 -> next reset January 10 1970 00:00:00 (actual 23:50 Jan 9).
            .crash_time = timekeeper::time_utc((7 * kDay + zx::hour(23) + zx::min(55)).get()),
            .expected_next_reset_utc = timekeeper::time_utc((9 * kDay).get()),
        },
        {
            .test_name = "PositiveOffsetBeforeWindowAfterMidnight",
            .reset_offset = kPositiveResetOffset,
            // January 08 1970 00:05:00 -> next reset January 08 1970 00:00:00 (actual 00:10 Jan 8).
            .crash_time = timekeeper::time_utc((7 * kDay + zx::min(5)).get()),
            .expected_next_reset_utc = timekeeper::time_utc((7 * kDay).get()),
        },
        {
            .test_name = "PositiveOffsetAfterWindow",
            .reset_offset = kPositiveResetOffset,
            // January 08 1970 00:15:00 -> next reset January 09 1970 00:00:00 (actual 00:10 Jan 9).
            .crash_time = timekeeper::time_utc((7 * kDay + zx::min(15)).get()),
            .expected_next_reset_utc = timekeeper::time_utc((8 * kDay).get()),
        },
    }),
    [](const TestParamInfo<MultiDayResetParam>& info) { return info.param.test_name; });

}  // namespace
}  // namespace forensics::crash_reports
