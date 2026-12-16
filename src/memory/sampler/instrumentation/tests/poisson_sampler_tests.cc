// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <cstdint>

#include <gtest/gtest.h>

#include "src/memory/sampler/instrumentation/poisson_sampler.h"

namespace memory_sampler {
namespace {
constexpr size_t kHighSamplingRateInterval = 1;
constexpr size_t kLowSamplingRateInterval = 1000;
constexpr size_t kSmallAllocation = 1;
constexpr size_t kLargeAllocation = 1000;
constexpr size_t kMediumAllocation = 100;

TEST(PoissonSamplerTest, SampleLargeAllocation) {
  // Create a sampler with a high sampling rate.
  PoissonSampler sampler{[](uint64_t) -> size_t { return kHighSamplingRateInterval; }};

  // Query the sampler with a large allocation.
  EXPECT_TRUE(sampler
                  .ShouldSampleAllocation(kLargeAllocation,
                                          [] -> uint64_t { return kHighSamplingRateInterval; })
                  .has_value());
}

TEST(PoissonSamplerTest, DontSampleSmallAllocation) {
  // Create a sampler with a low sampling rate.
  PoissonSampler sampler{[](uint64_t) -> size_t { return kLowSamplingRateInterval; }};

  // Query the sampler with a small allocation.
  EXPECT_FALSE(sampler
                   .ShouldSampleAllocation(kSmallAllocation,
                                           [] -> uint64_t { return kLowSamplingRateInterval; })
                   .has_value());
}

TEST(PoissonSamplerTest, SampleProbabilityIncreases) {
  // Create a sampler with a low sampling rate.
  PoissonSampler sampler{[](uint64_t) -> size_t { return kLowSamplingRateInterval; }};
  auto get_mean_interval = [] -> uint64_t { return kLowSamplingRateInterval; };

  // Query the sampler with small allocations until it samples.
  size_t allocated_bytes = 0;
  while (allocated_bytes < kLowSamplingRateInterval - kMediumAllocation) {
    EXPECT_FALSE(sampler.ShouldSampleAllocation(kMediumAllocation, get_mean_interval).has_value());
    allocated_bytes += kMediumAllocation;
  }

  EXPECT_TRUE(sampler.ShouldSampleAllocation(kMediumAllocation, get_mean_interval).has_value());
}

TEST(PoissonSamplerTest, ReturnActualMeanIntervalUsed) {
  uint64_t dynamic_interval = 500;
  auto get_mean_interval = [&] -> uint64_t { return dynamic_interval; };
  PoissonSampler sampler{[](uint64_t interval) -> size_t { return interval; }};

  // Initialize sampler with dynamic_interval = 500.
  // 500 - 100 = 400 bytes remaining.
  EXPECT_FALSE(sampler.ShouldSampleAllocation(100, get_mean_interval).has_value());

  // Before next sample is triggered, change dynamic interval to 1000.
  dynamic_interval = 1000;

  // The allocation of 500 bytes will trigger the sample that was initialized with 500.
  auto result = sampler.ShouldSampleAllocation(500, get_mean_interval);
  ASSERT_TRUE(result.has_value());
  EXPECT_EQ(result.value(), 500u);

  // Spillover was 500 - 400 = 100 bytes.
  // Next interval generated was 1000.
  // Remaining bytes before next sample: 1000 - 100 = 900.
  // Change dynamic interval to 2000.
  dynamic_interval = 2000;

  // 1000 bytes will trigger the next sample (needs 900).
  result = sampler.ShouldSampleAllocation(1000, get_mean_interval);
  ASSERT_TRUE(result.has_value());
  EXPECT_EQ(result.value(), 1000u);
}

TEST(PoissonSamplerTest, ConstinitDefaultGeneratorRespectsBounds) {
  constinit thread_local PoissonSampler tls_sampler;
  struct ResetSampler {
    ~ResetSampler() { tls_sampler = PoissonSampler{}; }
  } reset_sampler;

  // A mean interval of 0 clamps the generated interval to 1 byte, so a 0-byte
  // allocation is skipped while any non-zero allocation is sampled.
  EXPECT_FALSE(tls_sampler.ShouldSampleAllocation(0, [] -> uint64_t { return 0; }).has_value());
  auto zero_mean_sample =
      tls_sampler.ShouldSampleAllocation(1, [] -> uint64_t { return kLowSamplingRateInterval; });
  ASSERT_TRUE(zero_mean_sample.has_value());
  EXPECT_EQ(*zero_mean_sample, 0u);

  // Generated intervals are clamped to at most `20 * mean_interval`, so an
  // allocation of `20 * kLowSamplingRateInterval` is guaranteed to trigger.
  auto bounded_sample = tls_sampler.ShouldSampleAllocation(
      kLowSamplingRateInterval * 20, [] -> uint64_t { return kLowSamplingRateInterval; });
  ASSERT_TRUE(bounded_sample.has_value());
  EXPECT_EQ(*bounded_sample, kLowSamplingRateInterval);
}
}  // namespace
}  // namespace memory_sampler
