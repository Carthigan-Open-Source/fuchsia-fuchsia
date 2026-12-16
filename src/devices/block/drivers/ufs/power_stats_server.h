// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BLOCK_DRIVERS_UFS_POWER_STATS_SERVER_H_
#define SRC_DEVICES_BLOCK_DRIVERS_UFS_POWER_STATS_SERVER_H_

#include <fidl/fuchsia.hardware.power.stats/cpp/fidl.h>
#include <lib/async/dispatcher.h>

#include <cstdint>

#include "src/devices/block/drivers/ufs/hibernate_stats.h"

namespace ufs {

// Serves the Hibern8 residency recorded in a HibernateStats over fuchsia.hardware.power.stats, as
// the HIBERN8 state of the "ufs" power entity.
class UfsPowerStatsServer : public fidl::Server<fuchsia_hardware_power_stats::Device> {
 public:
  static constexpr char kEntityName[] = "ufs";
  static constexpr int32_t kHibernateStateId = 0;
  static constexpr char kHibernateStateName[] = "HIBERN8";

  // |stats| must outlive this server.
  explicit UfsPowerStatsServer(const HibernateStats &stats) : stats_(stats) {}

  fuchsia_hardware_power_stats::Service::InstanceHandler GetInstanceHandler(
      async_dispatcher_t *dispatcher);

  // fidl::Server<fuchsia_hardware_power_stats::Device>
  void GetStats(GetStatsCompleter::Sync &completer) override;
  void GetEntities(GetEntitiesCompleter::Sync &completer) override;
  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_hardware_power_stats::Device> metadata,
      fidl::UnknownMethodCompleter::Sync &completer) override;

 private:
  const HibernateStats &stats_;
  fidl::ServerBindingGroup<fuchsia_hardware_power_stats::Device> bindings_;
};

}  // namespace ufs

#endif  // SRC_DEVICES_BLOCK_DRIVERS_UFS_POWER_STATS_SERVER_H_
