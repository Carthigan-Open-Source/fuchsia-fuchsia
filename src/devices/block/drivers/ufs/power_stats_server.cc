// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/block/drivers/ufs/power_stats_server.h"

#include <lib/driver/logging/cpp/logger.h>

#include <algorithm>
#include <limits>
#include <utility>
#include <vector>

namespace ufs {

namespace fpowerstats = fuchsia_hardware_power_stats;

fpowerstats::Service::InstanceHandler UfsPowerStatsServer::GetInstanceHandler(
    async_dispatcher_t *dispatcher) {
  return fpowerstats::Service::InstanceHandler({
      .device = bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure),
  });
}

void UfsPowerStatsServer::GetStats(GetStatsCompleter::Sync &completer) {
  const HibernateStats::Snapshot snapshot = stats_.GetSnapshot();
  std::vector<fpowerstats::StateResidency> residencies;
  residencies.emplace_back(fpowerstats::StateResidency{{
      .id = kHibernateStateId,
      .name = kHibernateStateName,
      .total_time_ms = static_cast<uint64_t>(snapshot.total_time.to_msecs()),
      .entry_count = static_cast<uint32_t>(
          std::min<uint64_t>(snapshot.entry_count, std::numeric_limits<uint32_t>::max())),
      .last_entry_timestamp_ms =
          static_cast<uint64_t>((snapshot.last_enter_time - zx::time_boot()).to_msecs()),
  }});
  std::vector<fpowerstats::Stats> reports;
  reports.emplace_back(fpowerstats::Stats{{
      .entity = kEntityName,
      .state_residency_data = std::move(residencies),
  }});
  completer.Reply({{.reports = std::move(reports)}});
}

void UfsPowerStatsServer::GetEntities(GetEntitiesCompleter::Sync &completer) {
  std::vector<fpowerstats::State> states;
  states.emplace_back(fpowerstats::State{{
      .id = kHibernateStateId,
      .name = kHibernateStateName,
  }});
  std::vector<fpowerstats::Entity> entities;
  entities.emplace_back(fpowerstats::Entity{{
      .name = kEntityName,
      .states = std::move(states),
  }});
  completer.Reply({{.entities = std::move(entities)}});
}

void UfsPowerStatsServer::handle_unknown_method(
    fidl::UnknownMethodMetadata<fpowerstats::Device> metadata,
    fidl::UnknownMethodCompleter::Sync &completer) {
  fdf::warn("Unknown fuchsia.hardware.power.stats/Device method ordinal {}",
            metadata.method_ordinal);
}

}  // namespace ufs
