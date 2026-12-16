// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "aml-nna.h"

#include <lib/driver/component/cpp/driver_export.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/fit/defer.h>
#include <stdlib.h>
#include <unistd.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <memory>

#include <bind/fuchsia/cpp/bind.h>
#include <hwreg/bitfields.h>
#include <soc/aml-common/aml-registers.h>

#include "s905d3-nna-regs.h"
#include "t931-nna-regs.h"

namespace aml_nna {

namespace {

zx::result<registers::Registers> ConnectRegisters(const fdf::Namespace& incoming,
                                                  std::string_view name) {
  zx::result client_end = incoming.Connect<fuchsia_hardware_registers::Service::Device>(name);
  if (client_end.is_error()) {
    fdf::error("Failed to connect to {} register: {}", name, client_end);
    return client_end.take_error();
  }
  zx::result regs = registers::Registers::Create(std::move(*client_end));
  if (regs.is_error()) {
    fdf::error("Failed to create {} registers: {}", name, regs);
    return regs.take_error();
  }
  return regs;
}

}  // namespace

zx_status_t AmlNnaDriver::PowerDomainControl(bool turn_on) {
  ZX_ASSERT(smc_monitor_.is_valid());
  static const zx_smc_parameters_t kSetPdCall =
      aml_pd_smc::CreatePdSmcCall(nna_block_.nna_domain_id, turn_on ? 1 : 0);

  zx_smc_result_t result;
  zx_status_t status = zx_smc_call(smc_monitor_.get(), &kSetPdCall, &result);
  if (status != ZX_OK) {
    fdf::error("Call zx_smc_call failed: {}", zx_status_get_string(status));
  }

  return status;
}

zx::result<> AmlNnaDriver::Reset() {
  if (nna_block_.nna_power_version == kNnaPowerDomain) {
    fdf::error("Reset not yet supported for PowerDomainControl\n");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  if (!reset_registers_.has_value()) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  registers::RegistersIo reset_regs(*reset_registers_);

  Reset2LevelReg::Get(nna_block_.nna_regs.reset_level2_offset)
      .FromValue(0)
      .set_nna(0)
      .WriteTo(&reset_regs)
      .set_nna(1)
      .WriteTo(&reset_regs);
  if (zx::result status = reset_regs.status(); status.is_error()) {
    fdf::error("Failed to reset NNA: {}", status);
    return status.take_error();
  }

  return zx::ok();
}

void AmlNnaDriver::Reset(ResetCompleter::Sync& completer) { completer.Reply(Reset()); }

zx::result<> AmlNnaDriver::Start(fdf::DriverContext context) {
  auto incoming = std::shared_ptr<fdf::Namespace>(context.take_incoming());

  {
    zx::result<> result =
        compat_server_.Initialize(incoming, outgoing(), context.node_name(), kChildNodeName,
                                  compat::ForwardMetadata::Some({0}));
    if (result.is_error()) {
      return result.take_error();
    }
  }

  zx::result reset_register_client_end =
      incoming->Connect<fuchsia_hardware_registers::Service::Device>(kResetRegisterParentName);
  if (reset_register_client_end.is_error()) {
    fdf::error("Failed to connect to reset register: {}", reset_register_client_end);
    return reset_register_client_end.take_error();
  }

  zx::result core_clock_client_end =
      incoming->Connect<fuchsia_hardware_clock::Service::Clock>(kCoreClockParentName);
  if (core_clock_client_end.is_error()) {
    fdf::error("Failed to connect to core clock: {}", core_clock_client_end);
    return core_clock_client_end.take_error();
  }
  core_clock_.Bind(std::move(core_clock_client_end.value()));

  zx::result axi_clock_client_end =
      incoming->Connect<fuchsia_hardware_clock::Service::Clock>(kAxiClockParentName);
  if (axi_clock_client_end.is_error()) {
    fdf::error("Failed to connect to axi clock: {}", axi_clock_client_end);
    return axi_clock_client_end.take_error();
  }
  axi_clock_.Bind(std::move(axi_clock_client_end.value()));

  zx::result pdev_client_end = incoming->Connect<fuchsia_hardware_platform_device::Service::Device>(
      kPlatformDeviceParentName);
  if (pdev_client_end.is_error()) {
    fdf::error("Failed to connect to platform device: {}", pdev_client_end);
    return pdev_client_end.take_error();
  }
  fdf::PDev pdev{std::move(pdev_client_end.value())};

  zx::result info_result = pdev.GetBoardInfo();
  if (info_result.is_error()) {
    fdf::error("Failed to get board info: {}", info_result);
    return info_result.take_error();
  }
  const std::string& board_name = info_result->board_name;

  if (board_name == "sherlock" || board_name == "vim3") {
    nna_block_ = T931NnaBlock;
  } else if (board_name == "nelson") {
    nna_block_ = S905d3NnaBlock;
  } else {
    fdf::error("unhandled board: {}", board_name);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  const bool is_power_domain = nna_block_.nna_power_version == kNnaPowerDomain;
  fdf::info("Starting hardware: {} ", is_power_domain ? "PowerDomain" : "Registers");

  if (nna_block_.nna_power_version == kNnaPowerDomain) {
    zx_status_t status = PowerDomainControl(true);
    if (status != ZX_OK) {
      fdf::error("PowerDomainControl failed: {}\n", zx_status_get_string(status));
      return zx::error(status);
    }
  } else {
    zx::result reset_regs =
        registers::Registers::Create(std::move(reset_register_client_end.value()));
    if (reset_regs.is_error()) {
      fdf::error("Failed to create reset registers: {}", reset_regs);
      return reset_regs.take_error();
    }
    reset_registers_ = std::move(*reset_regs);

    zx::result memory_pd_regs = ConnectRegisters(*incoming, kMemoryPdRegisterParentName);
    if (memory_pd_regs.is_error()) {
      return memory_pd_regs.take_error();
    }

    zx::result ao_rti_regs = ConnectRegisters(*incoming, kAoRtiRegisterParentName);
    if (ao_rti_regs.is_error()) {
      return ao_rti_regs.take_error();
    }

    if (zx::result status =
            ao_rti_regs->WriteRegister<uint32_t>(0, nna_block_.nna_regs.domain_power_sleep_offset);
        status.is_error()) {
      fdf::error("Failed to power on NNA domain: {}", status);
      return status.take_error();
    }

    registers::RegistersIo memory_pd_io(*memory_pd_regs);
    HhiNanoqMemPdReg::Get(nna_block_.nna_regs.hhi_mem_pd_reg0_offset)
        .FromValue(0)
        .set_mem_pd(0)
        .WriteTo(&memory_pd_io);
    HhiNanoqMemPdReg::Get(nna_block_.nna_regs.hhi_mem_pd_reg1_offset)
        .FromValue(0)
        .set_mem_pd(0)
        .WriteTo(&memory_pd_io);
    if (zx::result status = memory_pd_io.status(); status.is_error()) {
      fdf::error("Failed to power on NNA memory PD: {}", status);
      return status.take_error();
    }

    registers::RegistersIo reset_io(*reset_registers_);
    Reset2LevelReg::Get(nna_block_.nna_regs.reset_level2_offset)
        .FromValue(0)
        .set_nna(0)
        .WriteTo(&reset_io);
    if (zx::result status = reset_io.status(); status.is_error()) {
      fdf::error("Failed to clear reset register: {}", status);
      return status.take_error();
    }

    if (zx::result status =
            ao_rti_regs->WriteRegister<uint32_t>(0, nna_block_.nna_regs.domain_power_iso_offset);
        status.is_error()) {
      fdf::error("Failed to remove NNA isolation: {}", status);
      return status.take_error();
    }

    Reset2LevelReg::Get(nna_block_.nna_regs.reset_level2_offset)
        .FromValue(0)
        .set_nna(1)
        .WriteTo(&reset_io);
    if (zx::result status = reset_io.status(); status.is_error()) {
      fdf::error("Failed to set reset register: {}", status);
      return status.take_error();
    }
  }
  // Setup Clocks.
  // VIPNANOQ Core clock
  {
    fidl::WireResult result = core_clock_->Enable();
    if (!result.ok()) {
      fdf::error("Failed to send request to enable core clock: {}", result.status_string());
      return zx::error(result.status());
    }
    if (result->is_error()) {
      fdf::error("Failed to enable core clock: {}", zx_status_get_string(result->error_value()));
      return result->take_error();
    }
    core_clock_enabled_ = true;
  }
  auto disable_clocks = fit::defer([this] { DisableClocks(); });

  // VIPNANOQ Axi clock
  {
    fidl::WireResult result = axi_clock_->Enable();
    if (!result.ok()) {
      fdf::error("Failed to send request to enable axi clock: {}", result.status_string());
      return zx::error(result.status());
    }
    if (result->is_error()) {
      fdf::error("Failed to enable axi clock: {}", zx_status_get_string(result->error_value()));
      return result->take_error();
    }
    axi_clock_enabled_ = true;
  }

  zx::result result = outgoing()->AddService<fuchsia_hardware_platform_device::Service>(
      fuchsia_hardware_platform_device::Service::InstanceHandler({
          .device =
              [incoming](fidl::ServerEnd<fuchsia_hardware_platform_device::Device> server_end) {
                zx::result result =
                    incoming->Connect<fuchsia_hardware_platform_device::Service::Device>(
                        std::move(server_end), "pdev");
                if (result.is_error()) {
                  fdf::error("Failed to connect to platform device: {}", result);
                }
              },
      }));
  if (result.is_error()) {
    fdf::error("Failed to add platform device service: {}", result);
    return result.take_error();
  }

  result = outgoing()->AddService<fuchsia_hardware_vsi::PowerParentService>(
      fuchsia_hardware_vsi::PowerParentService::InstanceHandler({
          .power = [this](fidl::ServerEnd<fuchsia_hardware_vsi::PowerParent> server) {
            fidl::BindServer(dispatcher(), std::move(server), this);
          },
      }));
  if (result.is_error()) {
    fdf::error("Failed to add nna service: {}", result);
    return result.take_error();
  }

  std::vector offers = compat_server_.CreateOffers2();
  offers.push_back(fdf::MakeOffer2<fuchsia_hardware_platform_device::Service>());
  offers.push_back(fdf::MakeOffer2<fuchsia_hardware_vsi::PowerParentService>());

  std::vector properties = {
      fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "verisilicon,vip"),
      fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.platform.device.Service"),
  };

  zx::result child = AddChild(kChildNodeName, properties, offers);
  if (child.is_error()) {
    fdf::error("Failed to add child: {}", child);
    return child.take_error();
  }
  child_ = std::move(child.value());
  disable_clocks.cancel();

  return zx::ok();
}

void AmlNnaDriver::Stop(fdf::StopCompleter completer) {
  DisableClocks();
  completer(zx::ok());
}

void AmlNnaDriver::DisableClocks() {
  if (axi_clock_enabled_) {
    fidl::WireResult result = axi_clock_->Disable();
    if (!result.ok()) {
      fdf::error("Failed to send request to disable axi clock: {}", result.status_string());
    } else if (result->is_error()) {
      fdf::error("Failed to disable axi clock: {}", zx_status_get_string(result->error_value()));
    }
    axi_clock_enabled_ = false;
  }
  if (core_clock_enabled_) {
    fidl::WireResult result = core_clock_->Disable();
    if (!result.ok()) {
      fdf::error("Failed to send request to disable core clock: {}", result.status_string());
    } else if (result->is_error()) {
      fdf::error("Failed to disable core clock: {}", zx_status_get_string(result->error_value()));
    }
    core_clock_enabled_ = false;
  }
}

}  // namespace aml_nna

FUCHSIA_DRIVER_EXPORT2(aml_nna::AmlNnaDriver);
