// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_THERMAL_DRIVERS_AML_THERMAL_S905D2G_LEGACY_AML_CPUFREQ_H_
#define SRC_DEVICES_THERMAL_DRIVERS_AML_THERMAL_S905D2G_LEGACY_AML_CPUFREQ_H_

#include <fidl/fuchsia.hardware.clock/cpp/wire.h>
#include <lib/ddk/device.h>
#include <lib/ddk/platform-defs.h>
#include <zircon/types.h>

#include <fbl/macros.h>
#include <soc/aml-common/aml-thermal.h>

namespace thermal {

// This class handles the dynamic changing of
// CPU frequency.
class AmlCpuFrequency {
 public:
  DISALLOW_COPY_AND_ASSIGN_ALLOW_MOVE(AmlCpuFrequency);
  AmlCpuFrequency() = default;
  AmlCpuFrequency(fidl::WireSyncClient<fuchsia_hardware_clock::Clock> big_cluster_clock,
                  fidl::WireSyncClient<fuchsia_hardware_clock::Clock> little_cluster_clock,
                  const fuchsia_hardware_thermal::wire::ThermalDeviceInfo& thermal_config,
                  const aml_thermal_info_t& thermal_info)
      : big_cluster_clock_(std::move(big_cluster_clock)),
        little_cluster_clock_(std::move(little_cluster_clock)),
        big_cluster_current_rate_(thermal_info.initial_cluster_frequencies[static_cast<uint32_t>(
            fuchsia_hardware_thermal::wire::PowerDomain::kBigClusterPowerDomain)]),
        little_cluster_current_rate_(thermal_info.initial_cluster_frequencies[static_cast<uint32_t>(
            fuchsia_hardware_thermal::wire::PowerDomain::kLittleClusterPowerDomain)]),
        big_little_(thermal_config.big_little) {}
  ~AmlCpuFrequency() = default;
  zx_status_t SetFrequency(fuchsia_hardware_thermal::wire::PowerDomain power_domain, uint32_t rate);
  zx_status_t Create(zx_device_t* parent,
                     const fuchsia_hardware_thermal::wire::ThermalDeviceInfo& thermal_config,
                     const aml_thermal_info_t& thermal_info);

  zx_status_t Init();
  uint32_t GetFrequency(fuchsia_hardware_thermal::wire::PowerDomain power_domain) const;

 private:
  fidl::WireSyncClient<fuchsia_hardware_clock::Clock> big_cluster_clock_;
  fidl::WireSyncClient<fuchsia_hardware_clock::Clock> little_cluster_clock_;
  // Current Frequency, default is 1.2GHz,
  // which is set by u-boot while booting up.
  uint32_t big_cluster_current_rate_;
  uint32_t little_cluster_current_rate_;
  bool big_little_ = false;
};
}  // namespace thermal

#endif  // SRC_DEVICES_THERMAL_DRIVERS_AML_THERMAL_S905D2G_LEGACY_AML_CPUFREQ_H_
