// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "aml-cpufreq.h"

#include <fidl/fuchsia.hardware.clock/cpp/wire.h>
#include <lib/ddk/debug.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <vector>

#include <ddktl/device.h>

namespace {

// 1GHz Frequency.
constexpr uint32_t kFrequencyThreshold = 1'000'000'000;

}  // namespace

namespace thermal {

zx_status_t AmlCpuFrequency::Create(
    zx_device_t* parent, const fuchsia_hardware_thermal::wire::ThermalDeviceInfo& thermal_config,
    const aml_thermal_info_t& thermal_info) {
  big_little_ = thermal_config.big_little;
  big_cluster_current_rate_ = thermal_info.initial_cluster_frequencies[static_cast<uint32_t>(
      fuchsia_hardware_thermal::wire::PowerDomain::kBigClusterPowerDomain)];
  little_cluster_current_rate_ = thermal_info.initial_cluster_frequencies[static_cast<uint32_t>(
      fuchsia_hardware_thermal::wire::PowerDomain::kLittleClusterPowerDomain)];

  zx::result big_clock_result =
      ddk::Device<void>::DdkConnectFragmentFidlProtocol<fuchsia_hardware_clock::Service::Clock>(
          parent, "sys-cpu-big-clk");
  if (big_clock_result.is_error()) {
    zxlogf(ERROR, "Failed to get clock protocol from fragment 'sys-cpu-big-clk': %s",
           big_clock_result.status_string());
    return big_clock_result.status_value();
  }
  big_cluster_clock_.Bind(std::move(*big_clock_result));

  if (big_little_) {
    zx::result little_clock_result =
        ddk::Device<void>::DdkConnectFragmentFidlProtocol<fuchsia_hardware_clock::Service::Clock>(
            parent, "sys-cpu-little-clk");
    if (little_clock_result.is_error()) {
      zxlogf(ERROR, "Failed to get clock protocol from fragment 'sys-cpu-little-clk': %s",
             little_clock_result.status_string());
      return little_clock_result.status_value();
    }
    little_cluster_clock_.Bind(std::move(*little_clock_result));
  }

  // Enable the following clocks so we can measure them
  // and calculate what the actual CPU freq is set to at
  // any given point.
  std::vector<const char*> fragments;
  fragments.emplace_back("sys-pll-div16");
  fragments.emplace_back("sys-cpu-div16");
  if (big_little_) {
    fragments.emplace_back("sys-pllb-div16");
    fragments.emplace_back("sys-cpub-div16");
  }

  for (const auto& fragment : fragments) {
    zx::result clock_result =
        ddk::Device<void>::DdkConnectFragmentFidlProtocol<fuchsia_hardware_clock::Service::Clock>(
            parent, fragment);
    if (clock_result.is_error()) {
      zxlogf(ERROR, "Failed to get clock protocol from fragment '%s': %s", fragment,
             clock_result.status_string());
      return clock_result.status_value();
    }
    fidl::WireSyncClient<fuchsia_hardware_clock::Clock> clock{std::move(*clock_result)};
    fidl::WireResult result = clock->Enable();
    if (!result.ok()) {
      zxlogf(ERROR, "Failed to send Enable request to clock %s: %s", fragment,
             result.status_string());
      return result.status();
    }
    if (result->is_error()) {
      zxlogf(ERROR, "Failed to enable clock %s: %s", fragment,
             zx_status_get_string(result->error_value()));
      return result->error_value();
    }
  }
  return Init();
}

zx_status_t AmlCpuFrequency::Init() {
  zx_status_t status = SetFrequency(
      fuchsia_hardware_thermal::wire::PowerDomain::kBigClusterPowerDomain, kFrequencyThreshold);
  if (status != ZX_OK) {
    zxlogf(ERROR, "aml-cpufreq: failed to set CPU freq, status = %d", status);
    return status;
  }

  if (big_little_) {
    status = SetFrequency(fuchsia_hardware_thermal::wire::PowerDomain::kLittleClusterPowerDomain,
                          kFrequencyThreshold);
    if (status != ZX_OK) {
      zxlogf(ERROR, "aml-cpufreq: failed to set CPU freq, status = %d", status);
      return status;
    }
  }

  return ZX_OK;
}

zx_status_t AmlCpuFrequency::SetFrequency(fuchsia_hardware_thermal::wire::PowerDomain power_domain,
                                          uint32_t new_rate) {
  if (power_domain == fuchsia_hardware_thermal::wire::PowerDomain::kBigClusterPowerDomain) {
    fidl::WireResult result = big_cluster_clock_->SetRate(new_rate);
    if (!result.ok()) {
      zxlogf(ERROR, "Failed to send SetRate request to big cluster clock: %s",
             result.status_string());
      return result.status();
    }
    if (result->is_error()) {
      zxlogf(ERROR, "Failed to set big cluster clock rate: %s",
             zx_status_get_string(result->error_value()));
      return result->error_value();
    }
    big_cluster_current_rate_ = new_rate;
    return ZX_OK;
  }
  if (power_domain == fuchsia_hardware_thermal::wire::PowerDomain::kLittleClusterPowerDomain) {
    if (!big_little_) {
      return ZX_ERR_NOT_SUPPORTED;
    }

    fidl::WireResult result = little_cluster_clock_->SetRate(new_rate);
    if (!result.ok()) {
      zxlogf(ERROR, "Failed to send SetRate request to little cluster clock: %s",
             result.status_string());
      return result.status();
    }
    if (result->is_error()) {
      zxlogf(ERROR, "Failed to set little cluster clock rate: %s",
             zx_status_get_string(result->error_value()));
      return result->error_value();
    }
    little_cluster_current_rate_ = new_rate;
    return ZX_OK;
  }
  return ZX_ERR_INVALID_ARGS;
}

uint32_t AmlCpuFrequency::GetFrequency(
    fuchsia_hardware_thermal::wire::PowerDomain power_domain) const {
  if (power_domain == fuchsia_hardware_thermal::wire::PowerDomain::kBigClusterPowerDomain) {
    return big_cluster_current_rate_;
  }
  if (power_domain == fuchsia_hardware_thermal::wire::PowerDomain::kLittleClusterPowerDomain) {
    return little_cluster_current_rate_;
  }
  return ZX_ERR_INVALID_ARGS;
}

}  // namespace thermal
