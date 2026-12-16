// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "poisson_sampler.h"

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <random>

namespace memory_sampler {

// We sample with a Poisson process, with constant average sampling
// interval. This follows the exponential probability distribution with
// parameter λ = 1/interval where |interval| is the average number of bytes
// between samples.
// Let u be a uniformly distributed random number (0,1], then
// next_sample = -ln(u) / λ
//
// Note: This formula is derived from inverse transform sampling, by
// computing the inverse cumulative distribution to get a random
// number following an arbitrary distribution from a uniform random
// number generator.
size_t PoissonSampler::GetNextSampleInterval(uint64_t mean_interval) {
  if (custom_interval_generator_ != nullptr) [[unlikely]] {
    return custom_interval_generator_(mean_interval);
  }

  // We use a hardware RNG only for seeding; we expect a PRNG to be good enough
  // for the lifetime of the thread's sampler.
  if (!generator_.has_value()) [[unlikely]] {
    generator_.emplace(std::random_device{}());
  }

  // `distribution` returns numbers in [0, 1). We use `1 - uniform` to avoid a
  // possible floating-point exception from taking the log of 0.
  std::uniform_real_distribution<double> distribution{0.0, 1.0};
  double uniform = distribution(*generator_);
  double value = -std::log(1.0 - uniform) * static_cast<double>(mean_interval);
  double min_value = 1.0;
  // We limit the upper bound of a sample interval to make sure we don't have
  // huge gaps in the sampling stream. Probability of the upper bound gets hit
  // is exp(-20) ~ 2e-9, so it should not skew the distribution.
  //
  // Note: a mean interval of 0 means "sample every non-zero allocation";
  // clamping the upper bound up to `min_value` keeps it well-formed, since
  // `std::clamp` requires its lower bound not to exceed its upper bound.
  double max_value = std::max(min_value, static_cast<double>(mean_interval) * 20.0);
  return static_cast<size_t>(std::clamp(value, min_value, max_value));
}

}  // namespace memory_sampler
