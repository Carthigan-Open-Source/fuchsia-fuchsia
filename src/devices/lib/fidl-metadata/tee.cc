// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#include "src/devices/lib/fidl-metadata/tee.h"

#include <fidl/fuchsia.hardware.tee/cpp/fidl.h>

#include <algorithm>
#include <array>
#include <functional>
#include <iterator>
#include <utility>

namespace fidl_metadata::tee {
namespace {

fuchsia_tee::Uuid ToFidlUuid(const raw_uuid_t& src) {
  std::array<uint8_t, 8> clock_seq_and_node;
  std::copy(std::begin(src.clock_seq_and_node), std::end(src.clock_seq_and_node),
            clock_seq_and_node.begin());
  return fuchsia_tee::Uuid(src.time_low, src.time_mid, src.time_hi_and_version, clock_seq_and_node);
}

}  // namespace

zx::result<std::vector<uint8_t>> TeeMetadataToFidl(
    uint32_t default_thread_count, cpp20::span<const CustomThreadConfig> thread_config,
    cpp20::span<const raw_uuid_t> driver_allowed_trusted_apps) {
  std::vector<fuchsia_hardware_tee::CustomThreadConfig> thr_config;
  thr_config.reserve(thread_config.size());

  for (const auto& src_thr : thread_config) {
    std::vector<fuchsia_tee::Uuid> apps;
    apps.reserve(src_thr.trusted_apps.size());
    for (const auto& src_app : src_thr.trusted_apps) {
      apps.emplace_back(ToFidlUuid(src_app));
    }

    thr_config.emplace_back(fuchsia_hardware_tee::CustomThreadConfig{{
        .role{src_thr.role},
        .count = src_thr.count,
        .trusted_apps = std::move(apps),
    }});
  }

  fuchsia_hardware_tee::TeeMetadata metadata{{
      .default_thread_count = default_thread_count,
      .custom_threads = std::move(thr_config),
  }};

  if (!driver_allowed_trusted_apps.empty()) {
    std::vector<fuchsia_tee::Uuid> allowed_apps;
    allowed_apps.reserve(driver_allowed_trusted_apps.size());
    for (const auto& src_app : driver_allowed_trusted_apps) {
      allowed_apps.emplace_back(ToFidlUuid(src_app));
    }
    metadata.driver_allowed_trusted_apps() = std::move(allowed_apps);
  }

  return zx::result<std::vector<uint8_t>>{
      fidl::Persist(metadata).map_error(std::mem_fn(&fidl::Error::status))};
}

}  // namespace fidl_metadata::tee
