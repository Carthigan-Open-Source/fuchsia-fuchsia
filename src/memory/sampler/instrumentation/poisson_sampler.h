// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_MEMORY_SAMPLER_INSTRUMENTATION_POISSON_SAMPLER_H_
#define SRC_MEMORY_SAMPLER_INSTRUMENTATION_POISSON_SAMPLER_H_

#include <cstddef>
#include <cstdint>
#include <optional>
#include <random>
#include <type_traits>
#include <utility>

namespace memory_sampler {
// Helper class to implement a Poisson point process.
//
// The Poisson point process is a commonly used sampling strategy:
// we consider the line of allocated bytes over time, and we select
// bytes following a Poisson distribution. When a byte has been
// selected, we record its entire allocation (and the corresponding
// deallocation).
//
// This strategy has desirable properties:
//
//   * It skews profiles towards large allocations, which are more
//   likely to be problematic or interesting.
//
//   * It introduces some amount of randomness, to prevent aliasing
//   issues (i.e. an allocation pattern that significantly distorts
//   the view presented by the profile).
//
//   * It is memoryless (in the sense that computing sampled bytes
//   does not rely on the history of previously sampled bytes).
//
//   * We can define a sampling rate in terms of average allocated
//   memory between samples.
//
//   * There is a rather straightforward way of generating
//   inter-arrival intervals via the inverse CDF method, making it
//   rather straightforward to implement.
class PoissonSampler {
 public:
  // Computes a positive (>= 1) interval of seen bytes between samples for a
  // given mean interval. Used by tests to override the default exponential
  // distribution.
  using SampleIntervalGenerator = size_t (*)(uint64_t mean_interval);

  // Constructs a sampler with the default exponential sample-interval
  // generator.
  constexpr PoissonSampler() = default;

  // Constructs a sampler with a custom deterministic sample-interval generator
  // for testing.
  constexpr explicit PoissonSampler(SampleIntervalGenerator custom_interval_generator)
      : custom_interval_generator_(custom_interval_generator) {}

  // Given the size of an allocation, and the current state of the sampler,
  // decide whether to capture a sample. `get_mean_interval` provides the
  // current mean number of bytes between samples and is only consulted on lazy
  // initialization and when a sample triggers. Returns the sampling interval if
  // the allocation should be sampled; returns `std::nullopt` otherwise.
  //
  // Note: calling this function progresses the Poisson point process,
  // which is effectful.
  template <typename MeanIntervalProvider>
  std::optional<uint64_t> ShouldSampleAllocation(size_t size,
                                                 MeanIntervalProvider get_mean_interval) {
    // Fast path: check only `bytes_before_next_sample_ > size` to avoid
    // branching on `sampling_interval_initialized_` on every allocation. On a
    // thread's first allocation, `bytes_before_next_sample_` is 0, so
    // `0 > size` is false and routes initialization to the slow path.
    if (bytes_before_next_sample_ > size) [[likely]] {
      bytes_before_next_sample_ -= size;
      return std::nullopt;
    }
    return ShouldSampleAllocationSlow(size, std::move(get_mean_interval));
  }

 private:
  // The overall strategy to implement our Poisson process goes like
  // this:
  //
  //   * Compute a sample interval.
  //
  //   * Keep track of the number of allocated bytes so far.
  //
  //   * Once this total has crossed the threshold defined by the
  //   interval (which means that the "sampled byte" was part of this
  //   allocation), compute the new threshold by getting a new interval,
  //   then record this allocation.
  //
  // Marked `noinline` so LTO does not inline slow-path stack buffers (such as
  // `ApplyBackpressure`) into the Scudo allocation hook.
  template <typename MeanIntervalProvider>
  [[gnu::noinline]] std::optional<uint64_t> ShouldSampleAllocationSlow(
      size_t size, MeanIntervalProvider get_mean_interval) {
    if (!sampling_interval_initialized_) {
      sampling_interval_initialized_ = true;
      interval_used_for_next_sample_ = get_mean_interval();
      bytes_before_next_sample_ = GetNextSampleInterval(interval_used_for_next_sample_);
      // Intentionally repeat the `bytes_before_next_sample_ > size` check:
      // a thread's first allocation enters `ShouldSampleAllocationSlow` only
      // because `bytes_before_next_sample_` started at 0 (avoiding an extra
      // branch on the fast path), not because it crossed a real threshold.
      // Re-check against the newly drawn threshold so the first allocation is
      // not unconditionally sampled (and `size - bytes_before_next_sample_`
      // below cannot underflow).
      if (bytes_before_next_sample_ > size) {
        bytes_before_next_sample_ -= size;
        return std::nullopt;
      }
    }

    uint64_t triggered_interval = interval_used_for_next_sample_;
    size_t spillover_bytes = size - bytes_before_next_sample_;
    size_t new_interval = 0;
    uint64_t current_mean = get_mean_interval();
    interval_used_for_next_sample_ = current_mean;
    do {
      new_interval += GetNextSampleInterval(current_mean);
    } while (new_interval < spillover_bytes);

    bytes_before_next_sample_ = new_interval - spillover_bytes;
    return triggered_interval;
  }

  size_t GetNextSampleInterval(uint64_t mean_interval);

  size_t bytes_before_next_sample_ = 0;
  bool sampling_interval_initialized_ = false;
  uint64_t interval_used_for_next_sample_ = 0;
  SampleIntervalGenerator custom_interval_generator_ = nullptr;
  // Lazily seeded on first sample evaluation so `PoissonSampler` is
  // `constexpr`-constructible and trivially destructible for
  // `constinit thread_local` storage.
  std::optional<std::default_random_engine> generator_;
};

static_assert(std::is_trivially_destructible_v<PoissonSampler>);

}  // namespace memory_sampler

#endif  // SRC_MEMORY_SAMPLER_INSTRUMENTATION_POISSON_SAMPLER_H_
