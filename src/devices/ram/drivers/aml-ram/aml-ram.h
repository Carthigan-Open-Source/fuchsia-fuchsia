// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_RAM_DRIVERS_AML_RAM_AML_RAM_H_
#define SRC_DEVICES_RAM_DRIVERS_AML_RAM_AML_RAM_H_

#include <fidl/fuchsia.device/cpp/wire.h>
#include <fidl/fuchsia.hardware.ram.metrics/cpp/wire.h>
#include <lib/driver/mmio/cpp/mmio.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <lib/zx/interrupt.h>
#include <lib/zx/port.h>
#include <lib/zx/result.h>

#include <array>
#include <deque>
#include <string>
#include <thread>

#include <ddktl/device.h>
#include <fbl/mutex.h>

namespace ram_metrics = fuchsia_hardware_ram_metrics;

namespace amlogic_ram {

// The AmlRam device provides FIDL services directly to applications
// to query performance counters. For example effective DDR bandwith.
//
// There are 4 monitoring channels and each one can aggregate up to 64
// hardware memory ports. NOTE: the word channel and port in this file
// refer to hardware, not to zircon objects.
constexpr size_t MEMBW_MAX_CHANNELS = 4u;

// For `dmc_reg_ctl.port_ctrl_offset`
// Bit31 qos_mon_en;
// Bit30 qos_mon irq clear;
constexpr uint32_t DMC_QOS_ENABLE_CTRL = (0x01 << 31);
constexpr uint32_t DMC_QOS_CLEAR_CTRL = (0x01 << 30);

// Sticky bit that holds the DDR windowing tool results
// address is: 0xff638804
// We mapped at T931_DMC_BASE (0xff638000)
constexpr uint32_t DMC_STICKY_1 = 0x804;

constexpr uint64_t kMinimumCycleCount = 1024 * 512;
constexpr uint64_t kMaximumCycleCount = 0xffffffff;

typedef struct dmc_reg_ctl {
  uint32_t port_ctrl_offset;  // Controls start,stop and if polling or interrupt mode.
                              // Bit31 qos_mon_en;
                              // Bit30 qos_mon irq clear;
                              // Bit[x:0] BW monitor [?] enable
  uint32_t timer_offset;      // Controls how long to measure cycles for.

  // Controls which ports are assigned to each channel.
  uint32_t ctrl1_offset[MEMBW_MAX_CHANNELS];
  // Controls which subports are assigned to each channel.
  uint32_t ctrl2_offset[MEMBW_MAX_CHANNELS];
  // At the test period, Returns all granted cycles.
  uint32_t all_bw_offset;
  // At the test period, Returns the granted cycles per channel.
  uint32_t bw_offset[MEMBW_MAX_CHANNELS];
  // Contains the DDR frequency config settings.
  uint32_t pll_ctrl0_offset;  // Access with mmio read.
} dmc_reg_ctl_t;

// For S905D2 / T931 / S905D3 / A311D
static constexpr dmc_reg_ctl_t g12_dmc_regs = {
    .port_ctrl_offset = (0x0020 << 2),
    .timer_offset = (0x002f << 2),
    .ctrl1_offset = {(0x0021 << 2), (0x0023 << 2), (0x0025 << 2), (0x0027 << 2)},
    .ctrl2_offset = {(0x0022 << 2), (0x0024 << 2), (0x0026 << 2), (0x0028 << 2)},
    .all_bw_offset = (0x002a << 2),
    .bw_offset = {(0x002b << 2), (0x002c << 2), (0x002d << 2), (0x002e << 2)},
    .pll_ctrl0_offset = (0x0300 << 2),
};

class AmlRam;
using DeviceType = ddk::Device<AmlRam, ddk::Suspendable>;

class AmlRam : public DeviceType, public fidl::WireServer<ram_metrics::Device> {
 public:
  DISALLOW_COPY_AND_ASSIGN_ALLOW_MOVE(AmlRam);

  static zx::result<std::unique_ptr<AmlRam>> Create(zx_device_t* parent);
  static zx_status_t Create(void* context, zx_device_t* parent);
  static bool RunUnitTests(void* context, zx_device_t* parent, zx_handle_t channel);

  AmlRam(zx_device_t* parent, fdf::MmioBuffer mmio, zx::interrupt irq, zx::port port,
         std::string board_name);
  ~AmlRam();
  void DdkRelease();
  void DdkSuspend(ddk::SuspendTxn txn);

 private:
  friend class AmlRamHardwareTest;

  struct Job {
    ram_metrics::wire::BandwidthMeasurementConfig config;
    MeasureBandwidthCompleter::Async completer;
    zx_time_t start_time = 0;
    Job() = delete;
    Job(ram_metrics::wire::BandwidthMeasurementConfig config,
        MeasureBandwidthCompleter::Async completer)
        : config(std::move(config)), completer(std::move(completer)) {}
  };

  // Implementation of fidl::WireServer<ram_metrics::Device> FIDL service.
  void MeasureBandwidth(MeasureBandwidthRequestView request,
                        MeasureBandwidthCompleter::Sync& completer) override;
  void GetDdrWindowingResults(GetDdrWindowingResultsCompleter::Sync& completer) override;

  void StartReadBandwithCounters(Job* job);
  zx_status_t FinishReadBandwithCounters(ram_metrics::wire::BandwidthInfo* bpi,
                                         zx_time_t start_time);
  void CancelReadBandwithCounters();

  zx_status_t Bind();
  void ReadLoop();
  void RevertJobs(std::deque<AmlRam::Job>* source);
  void AcceptJobs(std::deque<AmlRam::Job>* source);
  void Shutdown();
  uint64_t ReadFrequency() const;

  void MeasureBandwidthTest(const std::array<uint32_t, MEMBW_MAX_CHANNELS>& channels,
                            uint32_t cycles_to_measure);

  fdf::MmioBuffer mmio_;
  zx::interrupt irq_;
  zx::port port_;
  std::string board_name_;

  fidl::ServerBindingGroup<fuchsia_hardware_ram_metrics::Device> bindings_;

  // DMC Register Offset
  dmc_reg_ctl_t dmc_offsets_;

  std::thread thread_;
  fbl::Mutex lock_;
  std::deque<Job> requests_ TA_GUARDED(lock_);
  bool shutdown_ TA_GUARDED(lock_) = false;
  bool all_grant_broken_ = true;

  bool windowing_data_supported_ = false;
};

}  // namespace amlogic_ram

#endif  // SRC_DEVICES_RAM_DRIVERS_AML_RAM_AML_RAM_H_
