// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/aml-usb-phy/aml-usb-phy-device.h"

#include <fidl/fuchsia.driver.metadata/cpp/fidl.h>
#include <fidl/fuchsia.hardware.registers/cpp/wire.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/platform-device/cpp/pdev.h>
#include <lib/registers/registers-io.h>

#include <mutex>

#include <bind/fuchsia/cpp/bind.h>

#include "src/devices/usb/drivers/aml-usb-phy/aml-usb-phy.h"
#include "src/devices/usb/drivers/aml-usb-phy/aml-usb-phy_parser.h"
#include "src/devices/usb/drivers/aml-usb-phy/power-regs.h"
#include "src/devices/usb/drivers/aml-usb-phy/usb-phy-regs.h"

namespace aml_usb_phy {
namespace {

bool IsValidPortId(std::string_view port_id) {
  return !port_id.empty() && port_id != "." && port_id != ".." &&
         port_id.find('/') == std::string_view::npos &&
         port_id.find('\0') == std::string_view::npos;
}

fuchsia_hardware_usb_phy::ProtocolVersion ConvertProtocolVersion(
    aml_usb_phy_metadata::ProtocolVersion protocol) {
  switch (protocol) {
    case aml_usb_phy_metadata::ProtocolVersion::kUsb20:
      return fuchsia_hardware_usb_phy::ProtocolVersion::kUsb20;
    case aml_usb_phy_metadata::ProtocolVersion::kUsb30:
      return fuchsia_hardware_usb_phy::ProtocolVersion::kUsb30;
  }
}

fuchsia_hardware_usb_phy::Mode ConvertMode(aml_usb_phy_metadata::Mode mode) {
  switch (mode) {
    case aml_usb_phy_metadata::Mode::kUnknown:
      return fuchsia_hardware_usb_phy::Mode::kUnknown;
    case aml_usb_phy_metadata::Mode::kHost:
      return fuchsia_hardware_usb_phy::Mode::kHost;
    case aml_usb_phy_metadata::Mode::kPeripheral:
      return fuchsia_hardware_usb_phy::Mode::kPeripheral;
    case aml_usb_phy_metadata::Mode::kOtg:
      return fuchsia_hardware_usb_phy::Mode::kOtg;
  }
}

fuchsia_hardware_usb_phy::AmlogicPhyType ConvertPhyType(
    aml_usb_phy_metadata::AmlogicPhyType phy_type) {
  switch (phy_type) {
    case aml_usb_phy_metadata::AmlogicPhyType::kG12A:
      return fuchsia_hardware_usb_phy::AmlogicPhyType::kG12A;
    case aml_usb_phy_metadata::AmlogicPhyType::kG12B:
      return fuchsia_hardware_usb_phy::AmlogicPhyType::kG12B;
  }
}

fuchsia_hardware_usb_phy::Metadata ConvertMetadata(
    const aml_usb_phy_metadata::AmlUsbPhyConfig& parsed) {
  fuchsia_hardware_usb_phy::Metadata metadata;
  if (parsed.phy_type.has_value()) {
    metadata.phy_type(ConvertPhyType(*parsed.phy_type));
  }
  if (parsed.usb_phy_modes.has_value()) {
    std::vector<fuchsia_hardware_usb_phy::UsbPhyMode> modes;
    for (const auto& mode : *parsed.usb_phy_modes) {
      fuchsia_hardware_usb_phy::UsbPhyMode phy_mode;
      if (mode.protocol.has_value()) {
        phy_mode.protocol(ConvertProtocolVersion(*mode.protocol));
      }
      if (mode.dr_mode.has_value()) {
        phy_mode.dr_mode(ConvertMode(*mode.dr_mode));
      }
      if (mode.is_otg_capable.has_value()) {
        phy_mode.is_otg_capable(*mode.is_otg_capable);
      }
      if (mode.port_id.has_value()) {
        phy_mode.port_id(*mode.port_id);
      }
      modes.push_back(std::move(phy_mode));
    }
    metadata.usb_phy_modes(std::move(modes));
  }
  return metadata;
}

[[maybe_unused]] void dump_power_regs(registers::RegistersIo& ao_rti_regs) {
  DUMP_REG(AO_RTI_GEN_PWR_SLEEP0, ao_rti_regs)
  DUMP_REG(AO_RTI_GEN_PWR_ISO0, ao_rti_regs)
  if (zx::result status = ao_rti_regs.status(); status.is_error()) {
    fdf::error("Failed to read AO-RTI power registers: {}", status);
  }
}

[[maybe_unused]] void dump_hhi_mem_pd_regs(registers::RegistersIo& power_regs) {
  DUMP_REG(HHI_MEM_PD_REG0, power_regs)
  if (zx::result status = power_regs.status(); status.is_error()) {
    fdf::error("Failed to read HHI_MEM_PD_REG0: {}", status);
  }
}

zx::result<registers::Registers> ConnectRegisters(const fdf::Namespace& incoming,
                                                  std::string_view name) {
  zx::result client_end = incoming.Connect<fuchsia_hardware_registers::Service::Device>(name);
  if (client_end.is_error()) {
    fdf::error("Failed to open {} register service: {}", name, client_end);
    return client_end.take_error();
  }
  zx::result regs = registers::Registers::Create(std::move(*client_end));
  if (regs.is_error()) {
    fdf::error("Failed to initialize {} register I/O: {}", name, regs);
    return regs.take_error();
  }
  return regs;
}

zx::result<> PowerOn(fidl::ClientEnd<fuchsia_hardware_registers::Device>& reset_register,
                     const registers::Registers& power_registers,
                     const registers::Registers& ao_rti_registers, bool dump_regs = false) {
  registers::RegistersIo power_regs(power_registers);
  registers::RegistersIo ao_rti_regs(ao_rti_registers);
  AO_RTI_GEN_PWR_SLEEP0::Get()
      .ReadFrom(&ao_rti_regs)
      .set_usb_comb_power_off(0)
      .WriteTo(&ao_rti_regs);
  if (zx::result status = ao_rti_regs.status(); status.is_error()) {
    fdf::error("Failed to power on USB combo domain: {}", status);
    return status.take_error();
  }
  HHI_MEM_PD_REG0::Get().ReadFrom(&power_regs).set_usb_comb_pd(0).WriteTo(&power_regs);
  if (zx::result status = power_regs.status(); status.is_error()) {
    fdf::error("Failed to power on USB combo memory PD: {}", status);
    return status.take_error();
  }
  zx::nanosleep(zx::deadline_after(zx::usec(100)));

  fidl::Arena<> arena;
  fidl::WireUnownedResult register_result1 =
      fidl::WireCall(reset_register).buffer(arena)->WriteRegister32(RESET1_LEVEL_OFFSET, 0x4, 0);
  if (!register_result1.ok() || register_result1->is_error()) {
    fdf::error("Reset Register Write on 1 << 2 failed: {}",
               register_result1.FormatDescription().c_str());
    return zx::error(ZX_ERR_INTERNAL);
  }
  zx::nanosleep(zx::deadline_after(zx::usec(100)));
  AO_RTI_GEN_PWR_ISO0::Get()
      .ReadFrom(&ao_rti_regs)
      .set_usb_comb_isolation_enable(0)
      .WriteTo(&ao_rti_regs);
  if (zx::result status = ao_rti_regs.status(); status.is_error()) {
    fdf::error("Failed to disable USB combo isolation: {}", status);
    return status.take_error();
  }

  fidl::WireUnownedResult register_result2 =
      fidl::WireCall(reset_register).buffer(arena)->WriteRegister32(RESET1_LEVEL_OFFSET, 0x4, 0x4);
  if (!register_result2.ok() || register_result2->is_error()) {
    fdf::error("Reset Register Write on 1 << 2 failedd: {}",
               register_result2.FormatDescription().c_str());
    return zx::error(ZX_ERR_INTERNAL);
  }
  zx::nanosleep(zx::deadline_after(zx::usec(100)));
  AO_RTI_GEN_PWR_SLEEP0::Get()
      .ReadFrom(&ao_rti_regs)
      .set_pci_comb_power_off(0)
      .WriteTo(&ao_rti_regs);
  if (zx::result status = ao_rti_regs.status(); status.is_error()) {
    fdf::error("Failed to power on PCI combo domain: {}", status);
    return status.take_error();
  }

  fidl::WireUnownedResult register_result3 =
      fidl::WireCall(reset_register)
          .buffer(arena)
          ->WriteRegister32(RESET1_LEVEL_OFFSET, 0xF << 26, 0);
  if (!register_result3.ok() || register_result3->is_error()) {
    fdf::error("Reset Register Write on 1 << 2 failed: {}",
               register_result3.FormatDescription().c_str());
    return zx::error(ZX_ERR_INTERNAL);
  }

  AO_RTI_GEN_PWR_ISO0::Get()
      .ReadFrom(&ao_rti_regs)
      .set_pci_comb_isolation_enable(0)
      .WriteTo(&ao_rti_regs);
  AO_RTI_GEN_PWR_SLEEP0::Get().ReadFrom(&ao_rti_regs).set_ge2d_power_off(0).WriteTo(&ao_rti_regs);
  if (zx::result status = ao_rti_regs.status(); status.is_error()) {
    fdf::error("Failed to configure PCI isolation and GE2D power on: {}", status);
    return status.take_error();
  }

  HHI_MEM_PD_REG0::Get().ReadFrom(&power_regs).set_ge2d_pd(0).WriteTo(&power_regs);
  if (zx::result status = power_regs.status(); status.is_error()) {
    fdf::error("Failed to power on GE2D memory PD: {}", status);
    return status.take_error();
  }

  AO_RTI_GEN_PWR_ISO0::Get()
      .ReadFrom(&ao_rti_regs)
      .set_ge2d_isolation_enable(0)
      .WriteTo(&ao_rti_regs)
      .set_ge2d_isolation_enable(1)
      .WriteTo(&ao_rti_regs);
  if (zx::result status = ao_rti_regs.status(); status.is_error()) {
    fdf::error("Failed to toggle GE2D isolation: {}", status);
    return status.take_error();
  }

  HHI_MEM_PD_REG0::Get().ReadFrom(&power_regs).set_ge2d_pd(0xFF).WriteTo(&power_regs);
  if (zx::result status = power_regs.status(); status.is_error()) {
    fdf::error("Failed to power off GE2D memory PD: {}", status);
    return status.take_error();
  }
  AO_RTI_GEN_PWR_SLEEP0::Get().ReadFrom(&ao_rti_regs).set_ge2d_power_off(1).WriteTo(&ao_rti_regs);
  if (zx::result status = ao_rti_regs.status(); status.is_error()) {
    fdf::error("Failed to power off GE2D domain: {}", status);
    return status.take_error();
  }

  if (dump_regs) {
    dump_power_regs(ao_rti_regs);
    dump_hhi_mem_pd_regs(power_regs);
  }
  return zx::ok();
}

}  // namespace

zx::result<> AmlUsbPhyDevice::Start(fdf::DriverContext context) {
  auto incoming = context.take_incoming();

  // Get Reset Register.
  fidl::ClientEnd<fuchsia_hardware_registers::Device> reset_register;
  {
    zx::result result =
        incoming->Connect<fuchsia_hardware_registers::Service::Device>("register-reset");
    if (result.is_error()) {
      fdf::error("Failed to open registers service: {}", result);
      return result.take_error();
    }
    reset_register = std::move(result.value());
  }

  zx::result pdev_client_end =
      incoming->Connect<fuchsia_hardware_platform_device::Service::Device>("pdev");
  if (pdev_client_end.is_error()) {
    fdf::error("Failed to connect to platform device: {}", pdev_client_end);
    return pdev_client_end.take_error();
  }
  fdf::PDev pdev{std::move(pdev_client_end.value())};

  fuchsia_hardware_usb_phy::Metadata usb_phy_metadata;
  auto dict_result = pdev.GetFidlMetadata<fuchsia_driver_metadata::Dictionary>(
      "fuchsia.hardware.usb.phy.AmlUsbPhyConfig");
  if (dict_result.is_ok()) {
    auto parsed = aml_usb_phy_metadata::AmlUsbPhyConfig::Parse(dict_result.value());
    if (!parsed.has_value()) {
      fdf::error("Failed to parse metadata from Dictionary");
      return zx::error(ZX_ERR_INTERNAL);
    }
    usb_phy_metadata = ConvertMetadata(*parsed);
  } else {
    zx::result legacy_result = pdev.GetFidlMetadata<fuchsia_hardware_usb_phy::Metadata>();
    if (legacy_result.is_error()) {
      fdf::error("Failed to get metadata as Dictionary ({}) or Metadata ({})", dict_result,
                 legacy_result);
      return legacy_result.take_error();
    }
    usb_phy_metadata = std::move(legacy_result.value());
  }

  // Get mmio.
  std::vector<UsbPhy2> usbphy2;
  std::vector<UsbPhy3> usbphy3;
  bool needs_hack = false;
  zx::result board_info = pdev.GetBoardInfo();
  if (board_info.is_error()) {
    fdf::error("Failed to get board info: {}", board_info);
    return board_info.take_error();
  }
  if (board_info->board_name == "astro" || board_info->board_name == "nelson") {
    fdf::error("Using hack");
    needs_hack = true;
  }
  const bool is_nelson = board_info->board_name == "nelson";

  zx::result usbctrl_mmio = MapMmio(pdev, 0);
  if (usbctrl_mmio.is_error()) {
    fdf::error("Failed to map mmio: {}", usbctrl_mmio);
    return usbctrl_mmio.take_error();
  }

  bool has_host_port = false;
  bool has_otg_port = false;
  std::optional<std::string> host_port_id;
  std::optional<std::string> otg_port_id;
  const auto& usb_phy_modes = usb_phy_metadata.usb_phy_modes();
  if (!usb_phy_modes.has_value()) {
    fdf::error("Metadata missing usb_phy_modes field");
    return zx::error(ZX_ERR_INTERNAL);
  }
  for (size_t i = 0; i < usb_phy_modes.value().size(); ++i) {
    zx::result mmio = MapMmio(pdev, static_cast<uint32_t>(i + 1));
    if (mmio.is_error()) {
      return mmio.take_error();
    }
    const auto& phy_mode = usb_phy_modes.value()[i];
    const auto& protocol = phy_mode.protocol();
    if (!protocol.has_value()) {
      fdf::error("Phy-mode {} missing protocol field", i);
      return zx::error(ZX_ERR_INTERNAL);
    }
    const auto& is_otg_capable = phy_mode.is_otg_capable();
    if (!is_otg_capable.has_value()) {
      fdf::error("Phy-mode {} missing is_otg_capable field", i);
      return zx::error(ZX_ERR_INTERNAL);
    }
    const auto& dr_mode = phy_mode.dr_mode();
    if (!dr_mode.has_value()) {
      fdf::error("Phy-mode {} missing dr_mode field", i);
      return zx::error(ZX_ERR_INTERNAL);
    }

    bool supported_protocol = true;
    switch (protocol.value()) {
      case fuchsia_hardware_usb_phy::ProtocolVersion::kUsb20: {
        usbphy2.emplace_back(usbphy2.size(), std::move(*mmio), is_otg_capable.value(),
                             dr_mode.value());
      } break;
      case fuchsia_hardware_usb_phy::ProtocolVersion::kUsb30: {
        usbphy3.emplace_back(usbphy3.size(), std::move(*mmio), is_otg_capable.value(),
                             dr_mode.value());
      } break;
      default:
        fdf::error("Unsupported protocol type {}", static_cast<uint32_t>(protocol.value()));
        supported_protocol = false;
        break;
    }

    if (supported_protocol) {
      const bool is_dedicated_host =
          dr_mode.value() == fuchsia_hardware_usb_phy::Mode::kHost && !is_otg_capable.value();
      auto record_port = [&](bool& has_port, std::optional<std::string>& port_id,
                             const char* label) {
        has_port = true;
        if (phy_mode.port_id().has_value() && !phy_mode.port_id()->empty()) {
          if (!port_id.has_value()) {
            port_id = *phy_mode.port_id();
          } else if (*port_id != *phy_mode.port_id()) {
            fdf::warn("{} PHY {} has conflicting port_id '{}' (keeping '{}')", label, i,
                      *phy_mode.port_id(), *port_id);
          }
        }
      };
      if (is_dedicated_host) {
        record_port(has_host_port, host_port_id, "Host");
      } else {
        record_port(has_otg_port, otg_port_id, "OTG/peripheral");
      }
    }
  }

  std::optional<std::string> resolved_host_port_id;
  if (has_host_port) {
    resolved_host_port_id = host_port_id.value_or("host");
  }
  std::optional<std::string> resolved_otg_port_id;
  if (has_otg_port) {
    resolved_otg_port_id = otg_port_id.value_or("otg");
  }
  if (resolved_host_port_id.has_value() && resolved_otg_port_id.has_value() &&
      *resolved_host_port_id == *resolved_otg_port_id) {
    fdf::error("Host and OTG/peripheral ports cannot share the same port_id '{}'",
               *resolved_host_port_id);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  zx::result interrupt = pdev.GetInterrupt(0);
  if (interrupt.is_error()) {
    fdf::error("Failed to get interrupt: {}", interrupt);
    return interrupt.take_error();
  }

  // Nelson requires HIU and AO-RTI power registers (optional in the manifest for other boards).
  if (is_nelson) {
    zx::result power_regs = ConnectRegisters(*incoming, "register-power");
    if (power_regs.is_error()) {
      return power_regs.take_error();
    }
    zx::result ao_rti_regs = ConnectRegisters(*incoming, "register-ao-rti");
    if (ao_rti_regs.is_error()) {
      return ao_rti_regs.take_error();
    }
    if (zx::result status = PowerOn(reset_register, *power_regs, *ao_rti_regs); status.is_error()) {
      fdf::error("Failed to power on: {}", status);
      return status.take_error();
    }
  }

  // DML boards map each child's name to the global ID that consumers bind to. Other boards provide
  // the legacy `fuchsia.hardware.usb.phy.Metadata` FIDL table under the same ID, which doesn't
  // decode as a Dictionary.
  zx::result ids_result = pdev.GetFidlMetadata<fuchsia_driver_metadata::Dictionary>(
      "fuchsia.hardware.usb.phy.Metadata");
  if (ids_result.is_ok()) {
    std::optional parsed = aml_usb_phy_metadata::Metadata::Parse(ids_result.value());
    if (parsed.has_value() && parsed->phys.has_value()) {
      for (const aml_usb_phy_metadata::Service& phy : parsed->phys.value()) {
        if (!phy.id.has_value() || !phy.name.has_value()) {
          continue;
        }
        for (ChildNode* child : {&xhci_, &dwc2_}) {
          if (*phy.name == child->name()) {
            child->set_global_id(*phy.id);
          }
        }
      }
    }
  }

  // Create and initialize device
  const auto& phy_type = usb_phy_metadata.phy_type();
  if (!phy_type.has_value()) {
    fdf::error("Metadata missing phy_type field");
    return zx::error(ZX_ERR_INTERNAL);
  }
  device_ = std::make_unique<AmlUsbPhy>(this, phy_type.value(), std::move(reset_register),
                                        std::move(*usbctrl_mmio), std::move(interrupt.value()),
                                        std::move(usbphy2), std::move(usbphy3), needs_hack);

  // Publish RoleService instances before CreateNode()/Init() so any invalid port_id fails Start()
  // cleanly without leaving child nodes or delayed PHY init tasks running.
  if (zx::result role_res = ServeRoleServices(resolved_host_port_id, resolved_otg_port_id);
      role_res.is_error()) {
    fdf::error("Failed to serve RoleService: {}", role_res);
    return role_res.take_error();
  }

  {
    auto result = CreateNode();
    if (result.is_error()) {
      fdf::error("Failed to create node: {}", result);
      RemoveRoleServices();
      return zx::error(result.status_value());
    }
  }

  // Initialize device. Must come after CreateNode() because Init() will create xHCI and DWC2
  // nodes on top of node_.
  auto status = device_->Init();
  if (status != ZX_OK) {
    fdf::error("Init() error {}", zx_status_get_string(status));
    RemoveRoleServices();
    return zx::error(status);
  }

  return zx::ok();
}

fuchsia_hardware_usb_connector::DataRole AmlUsbPhyDevice::RolePortServer::ActiveDataRole() const {
  if (!parent_->device_) {
    return fuchsia_hardware_usb_connector::DataRole::kNone;
  }
  switch (kind_) {
    case RolePortKind::kHost:
      return parent_->device_->ActiveHostPortRole();
    case RolePortKind::kOtg:
      return parent_->device_->ActiveOtgPortRole();
  }
}

void AmlUsbPhyDevice::RolePortServer::Connect(
    fidl::ServerEnd<fuchsia_hardware_usb_policy::RoleWatcher> server_end) {
  if (watchers_.size() >= kMaxRoleWatchers) {
    if (!watcher_cap_logged_) {
      fdf::warn("RoleService port '{}' reached watcher cap ({}); rejecting excess clients",
                port_id_, kMaxRoleWatchers);
      watcher_cap_logged_ = true;
    }
    server_end.Close(ZX_ERR_NO_RESOURCES);
    return;
  }
  watchers_.push_back(std::make_unique<RoleWatcherInstance>(std::move(server_end), this));
}

size_t AmlUsbPhyDevice::RolePortServer::pending_watcher_count() const {
  size_t count = 0;
  for (const auto& watcher : watchers_) {
    if (watcher->has_pending_completer()) {
      ++count;
    }
  }
  return count;
}

void AmlUsbPhyDevice::RolePortServer::NotifyRole() {
  const auto role = ActiveDataRole();
  for (auto& watcher : watchers_) {
    watcher->NotifyRole(role);
  }
}

void AmlUsbPhyDevice::RolePortServer::OnWatcherClosed(const RoleWatcherInstance* instance) {
  std::erase_if(watchers_, [instance](const auto& w) { return w.get() == instance; });
  if (watchers_.size() < kMaxRoleWatchers) {
    watcher_cap_logged_ = false;
  }
}

void AmlUsbPhyDevice::RolePortServer::RoleWatcherInstance::WatchRole(
    WatchRoleCompleter::Sync& completer) {
  if (pending_completer_.has_value()) {
    completer.Reply(zx::error(ZX_ERR_BAD_STATE));
    return;
  }
  const auto current_role = port_->ActiveDataRole();
  if (!last_sent_role_.has_value() || *last_sent_role_ != current_role) {
    last_sent_role_ = current_role;
    completer.Reply(zx::ok(fuchsia_hardware_usb_policy::RoleUpdate{{
        .data_role = current_role,
        .port_id = port_->port_id(),
        .fixed_role = port_->is_fixed_role(),
    }}));
    return;
  }
  pending_completer_ = completer.ToAsync();
}

void AmlUsbPhyDevice::RolePortServer::RoleWatcherInstance::NotifyRole(
    fuchsia_hardware_usb_connector::DataRole role) {
  if (!pending_completer_.has_value()) {
    return;
  }
  if (last_sent_role_.has_value() && *last_sent_role_ == role) {
    return;
  }
  last_sent_role_ = role;
  auto completer = std::move(*pending_completer_);
  pending_completer_.reset();
  completer.Reply(zx::ok(fuchsia_hardware_usb_policy::RoleUpdate{{
      .data_role = role,
      .port_id = port_->port_id(),
      .fixed_role = port_->is_fixed_role(),
  }}));
}

zx::result<> AmlUsbPhyDevice::ServeRoleServices(const std::optional<std::string>& host_port_id,
                                                const std::optional<std::string>& otg_port_id) {
  auto add_port = [this](RolePortKind kind, const std::string& port_id) -> zx::result<> {
    if (!IsValidPortId(port_id)) {
      fdf::error("Invalid RoleService port_id '{}'", port_id);
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    auto server = std::make_shared<RolePortServer>(this, kind, port_id);
    std::weak_ptr<RolePortServer> weak_server = server;
    zx::result result = outgoing()->AddService<fuchsia_hardware_usb_policy::RoleService>(
        fuchsia_hardware_usb_policy::RoleService::InstanceHandler({
            .watcher = [weak_server = std::move(weak_server)](
                           fidl::ServerEnd<fuchsia_hardware_usb_policy::RoleWatcher> server_end) {
              if (auto locked = weak_server.lock()) {
                locked->Connect(std::move(server_end));
              }
            },
        }),
        port_id);
    if (result.is_error()) {
      fdf::error("Failed to publish RoleService for port '{}': {}", port_id, result);
      return result.take_error();
    }
    role_ports_.push_back(std::move(server));
    return zx::ok();
  };

  if (otg_port_id.has_value()) {
    if (zx::result res = add_port(RolePortKind::kOtg, *otg_port_id); res.is_error()) {
      RemoveRoleServices();
      return res.take_error();
    }
  }
  if (host_port_id.has_value()) {
    if (zx::result res = add_port(RolePortKind::kHost, *host_port_id); res.is_error()) {
      RemoveRoleServices();
      return res.take_error();
    }
  }
  return zx::ok();
}

void AmlUsbPhyDevice::RemoveRoleServices() {
  for (const auto& port : role_ports_) {
    (void)outgoing()->RemoveService<fuchsia_hardware_usb_policy::RoleService>(port->port_id());
  }
  role_ports_.clear();
}

void AmlUsbPhyDevice::NotifyRolesChanged() {
  for (auto& port : role_ports_) {
    port->NotifyRole();
  }
}

size_t AmlUsbPhyDevice::role_watcher_count(std::string_view port_id) const {
  for (const auto& port : role_ports_) {
    if (port->port_id() == port_id) {
      return port->watcher_count();
    }
  }
  return 0;
}

size_t AmlUsbPhyDevice::role_pending_watcher_count(std::string_view port_id) const {
  for (const auto& port : role_ports_) {
    if (port->port_id() == port_id) {
      return port->pending_watcher_count();
    }
  }
  return 0;
}

zx::result<> AmlUsbPhyDevice::CreateNode() {
  // Add node for aml-usb-phy.
  fidl::Arena arena;
  auto args =
      fuchsia_driver_framework::wire::NodeAddArgs::Builder(arena).name(arena, kDeviceName).Build();

  auto controller_endpoints = fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();
  zx::result node_endpoints = fidl::CreateEndpoints<fuchsia_driver_framework::Node>();
  if (node_endpoints.is_error()) {
    fdf::error("Failed to create node endpoints: {}", node_endpoints);
    return node_endpoints.take_error();
  }

  {
    fidl::WireResult result = fidl::WireCall(node())->AddChild(
        args, std::move(controller_endpoints.server), std::move(node_endpoints->server));
    if (!result.ok()) {
      fdf::error("Failed to add child {}", result.FormatDescription().c_str());
      return zx::error(result.status());
    }
  }
  controller_.Bind(std::move(controller_endpoints.client), dispatcher());
  node_client_ = std::move(node_endpoints->client);

  return zx::ok();
}

zx::result<> AmlUsbPhyDevice::ChildNode::Publish() {
  std::lock_guard<std::mutex> _(lock_);
  count_++;
  if (count_ != 1) {
    return zx::ok();
  }

  // Serve fuchsia_hardware_usb_phy.
  {
    auto result = parent_->outgoing()->AddService<fuchsia_hardware_usb_phy::Service>(
        fuchsia_hardware_usb_phy::Service::InstanceHandler({
            .device = parent_->bindings_.CreateHandler(
                this, fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                fidl::kIgnoreBindingClosure),
        }),
        name_);
    if (result.is_error()) {
      fdf::error("Failed to add Device service: {} for device {}", result, name_);
      return result.take_error();
    }
  }

  fuchsia_driver_framework::Offer offers[]{
      fdf::MakeOffer2<fuchsia_hardware_usb_phy::Service>(name_)};
  auto properties = std::vector{
      fdf::MakeProperty2(bind_fuchsia::NAME, name_),
      fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.usb.phy.Service"),
  };
  if (global_id_.has_value()) {
    properties.push_back(fdf::MakeProperty2(bind_fuchsia::ID, *global_id_));
  }
  zx::result child = fdf::AddChild(parent_->node_client_.borrow(), *fdf::Logger::GlobalInstance(),
                                   name_, properties, offers);
  if (child.is_error()) {
    fdf::error("Failed to add child: {} for device {}", child, name_);
    return child.take_error();
  }
  child_controller_.Bind(std::move(child.value()), parent_->dispatcher(), this);
  fdf::info("Add {} completed", name_.data());
  return zx::ok();
}

void AmlUsbPhyDevice::ChildNode::UnPublish(UnPublishCompleter completer) {
  std::lock_guard<std::mutex> _(lock_);
  if (count_ == 0) {
    // Nothing to remove.
    completer(zx::ok());
    return;
  }
  count_--;
  if (count_ != 0) {
    // Has more instances.
    completer(zx::ok());
    return;
  }

  // Reset.
  if (child_controller_.is_valid()) {
    completer_ = std::move(completer);
    auto result = child_controller_->Remove();
    if (!result.ok()) {
      fdf::error("Failed to remove {}. Status: {}", name_.data(), result.status_string());
      child_controller_ = {};
      UnPublishCompleter c = std::move(completer_);
      if (c) {
        c(zx::error(result.status()));
      }
    }
  } else {
    completer(zx::ok());
  }

  {
    zx::result result =
        parent_->outgoing()->RemoveService<fuchsia_hardware_usb_phy::Service>(name_);
    if (result.is_error()) {
      fdf::error("Failed to remove device service for {}:{}", name_.data(), result);
    }
  }
}

void AmlUsbPhyDevice::ChildNode::ConnectStatusChanged(
    ConnectStatusChangedRequest& request, ConnectStatusChangedCompleter::Sync& completer) {
  if (this == &parent_->dwc2_) {
    parent_->device_->SetDwc2Connected(request.connected());
  }
  completer.Reply(fit::ok());
}

void AmlUsbPhyDevice::ChildNode::on_fidl_error(fidl::UnbindInfo info) {
  UnPublishCompleter completer;
  {
    std::lock_guard<std::mutex> _(lock_);
    completer = std::move(completer_);
    child_controller_ = {};
  }
  if (completer) {
    if (info.is_peer_closed()) {
      completer(zx::ok());
    } else {
      completer(zx::error(info.status()));
    }
  }
  fdf::info("Remove {} completed", name_.data());
}

void AmlUsbPhyDevice::Stop(fdf::StopCompleter completer) {
  RemoveRoleServices();
  if (controller_.is_valid()) {
    (void)controller_->Remove();
  }
  completer(zx::ok());
}

zx::result<fdf::MmioBuffer> AmlUsbPhyDevice::MapMmio(fdf::PDev& pdev, uint32_t idx) {
  return pdev.MapMmio(idx);
}

void AmlUsbPhyDevice::UnbindOnFailure() {
  if (controller_.is_valid()) {
    (void)controller_->Remove();
  }
}

}  // namespace aml_usb_phy

FUCHSIA_DRIVER_EXPORT2(aml_usb_phy::AmlUsbPhyDevice);
