// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/dwc3/dwc3.h"

#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <fidl/fuchsia.hardware.clock/cpp/fidl.h>
#include <fidl/fuchsia.hardware.interconnect/cpp/fidl.h>
#include <fidl/fuchsia.hardware.platform.device/cpp/fidl.h>
#include <fidl/fuchsia.hardware.reset/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.dci/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/natural_ostream.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.phy/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.policy/cpp/common_types_format.h>
#include <fidl/fuchsia.hardware.usb.policy/cpp/fidl.h>
#include <fidl/fuchsia.hardware.vreg/cpp/fidl.h>
#include <fidl/fuchsia.inspect/cpp/fidl.h>
#include <fidl/fuchsia.power.broker/cpp/fidl.h>
#include <lib/async_patterns/cpp/dispatcher_bound.h>
#include <lib/ddk/metadata.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/platform-device/cpp/pdev.h>
#include <lib/fdio/directory.h>
#include <lib/fit/defer.h>
#include <lib/inspect/component/cpp/component.h>
#include <lib/sync/completion.h>
#include <lib/trace/event.h>
#include <lib/zx/clock.h>
#include <zircon/syscalls.h>
#include <zircon/threads.h>

#include <format>
#include <limits>
#include <sstream>
#include <string>

#include <bind/fuchsia/cpp/bind.h>
#include <fbl/auto_lock.h>
#include <hwreg/bitfields.h>

#include "src/devices/usb/drivers/dwc3/dwc3-regs.h"
#include "src/devices/usb/drivers/dwc3/dwc3_parser.h"

namespace dwc3 {

namespace fclock = fuchsia_hardware_clock;
namespace fdci = fuchsia_hardware_usb_dci;
namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace fhi = fuchsia_hardware_interconnect;
namespace fpdev = fuchsia_hardware_platform_device;
namespace fphy = fuchsia_hardware_usb_phy;
namespace fpolicy = fuchsia_hardware_usb_policy;
namespace freset = fuchsia_hardware_reset;
namespace fvreg = fuchsia_hardware_vreg;

namespace {

class QualcommExtension final : public PlatformExtension {
  enum class BusPath : uint8_t { kUsbDdr, kUsbIpa, kDdrUsb };
  enum class State : uint8_t { kNone, kNominal, kSvs, kMin };

  class InterconnectHandler {
   public:
    explicit InterconnectHandler(
        std::unordered_map<BusPath, fidl::ClientEnd<fhi::Path>> interconnect_clients) {
      for (auto& [path, client_end] : interconnect_clients) {
        interconnect_clients_.emplace(
            path, fidl::Client<fhi::Path>(std::move(client_end),
                                          fdf::Dispatcher::GetCurrent()->async_dispatcher()));
      }
    }

    void SetBandwidth(BusPath path, uint32_t average, uint32_t peak,
                      fit::callback<void()> callback) {
      interconnect_clients_.at(path)
          ->SetBandwidth({{.average_bandwidth_bps = average, .peak_bandwidth_bps = peak}})
          .Then([path = path, callback = std::move(callback)](
                    fidl::Result<fhi::Path::SetBandwidth>& result) mutable {
            if (result.is_error()) {
              fdf::error("Failed to set bandwidth for path {}: {}", static_cast<uint8_t>(path),
                         result.error_value().FormatDescription());
            }
            callback();
          });
    }

   private:
    std::unordered_map<BusPath, fidl::Client<fhi::Path>> interconnect_clients_;
  };

 public:
  class HsPhyCtrl : public hwreg::RegisterBase<HsPhyCtrl, uint32_t> {
   public:
    DEF_BIT(20, utmi_otg_vbus_valid);

    static auto Get() { return hwreg::RegisterAddr<HsPhyCtrl>(0xf'8810); }
  };

  static std::unique_ptr<QualcommExtension> Create(Dwc3* parent, const fdf::MmioView& mmio);

  QualcommExtension(const fdf::MmioView& mmio,
                    std::unordered_map<BusPath, fidl::ClientEnd<fhi::Path>> interconnect_clients,
                    std::unordered_map<std::string, fidl::ClientEnd<fclock::Clock>> clock_clients,
                    fidl::ClientEnd<freset::Reset> reset_client,
                    fidl::ClientEnd<fvreg::Vreg> regulator_client,
                    fdf::Dispatcher interconnect_dispatcher)
      : mmio_(mmio),
        clock_clients_{std::move(clock_clients)},
        reset_client_(std::move(reset_client)),
        regulator_client_(std::move(regulator_client)),
        interconnect_dispatcher_(std::move(interconnect_dispatcher)),
        interconnect_handler_(interconnect_dispatcher_.async_dispatcher(), std::in_place,
                              std::move(interconnect_clients)) {}

  // PlatformExtension interface implementation.
  zx::result<> Start() override {
    TRACE_DURATION("dwc3", "QualcommExtension::Start");
    return PowerOn(true);
  }
  void Stop() override {
    TRACE_DURATION("dwc3", "QualcommExtension::Stop");
    if (power_on_) {
      // Keep clocks and regulator enabled here because Dwc3::~Dwc3() calls
      // ReleaseResources() after Dwc3::Stop() to reset HW over MMIO.
      HsPhyCtrl::Get().ReadFrom(&mmio_).set_utmi_otg_vbus_valid(false).WriteTo(&mmio_);
    }
  }
  zx::result<> Suspend() override {
    TRACE_DURATION("dwc3", "QualcommExtension::Suspend");
    HsPhyCtrl::Get().ReadFrom(&mmio_).set_utmi_otg_vbus_valid(false).WriteTo(&mmio_);
    return PowerOff();
  }
  zx::result<> Resume() override {
    TRACE_DURATION("dwc3", "QualcommExtension::Resume");
    if (zx::result<> result = PowerOn(false); result.is_error()) {
      return result;
    }
    HsPhyCtrl::Get().ReadFrom(&mmio_).set_utmi_otg_vbus_valid(true).WriteTo(&mmio_);
    return zx::ok();
  }

 private:
  zx::result<> PowerOn(bool driver_start) {
    TRACE_DURATION("dwc3", "QualcommExtension::PowerOn", "driver_start", driver_start);
    if (power_on_) {
      return zx::ok();
    }

    if (zx::result<> result = VoteBandwidth(State::kSvs); result.is_error()) {
      return result.take_error();
    }

    if (zx::result<> result = VoteVoltage(true); result.is_error()) {
      return result.take_error();
    }

    // Only reset after being powered down, not during driver start.
    if (!driver_start) {
      if (fidl::Result result = fidl::Call(reset_client_)->ToggleWithTimeout(zx::usec(1500).get());
          result.is_error()) {
        fdf::error("Failed to toggle reset {}", result.error_value().FormatDescription().c_str());
        return zx::error(result.error_value().is_domain_error()
                             ? result.error_value().domain_error()
                             : result.error_value().framework_error().status());
      }
    }

    if (zx::result<> result = VoteClocks(true); result.is_error()) {
      return result;
    }

    fdf::info("Qualcomm extension: dwc3 core powered on");

    power_on_ = true;
    return zx::ok();
  }

  zx::result<> PowerOff() {
    TRACE_DURATION("dwc3", "QualcommExtension::PowerOff");
    if (!power_on_) {
      return zx::ok();
    }

    if (zx::result<> result = VoteClocks(false); result.is_error()) {
      return result.take_error();
    }

    if (zx::result<> result = VoteVoltage(false); result.is_error()) {
      return result.take_error();
    }

    if (zx::result<> result = VoteBandwidth(State::kNone); result.is_error()) {
      return result.take_error();
    }

    fdf::info("Qualcomm extension: dwc3 core powered off");

    power_on_ = false;
    return zx::ok();
  }

  zx::result<> VoteBandwidth(State state);
  void SetInterconnectBandwidths(State state);
  zx::result<> VoteVoltage(bool on);
  zx::result<> VoteClocks(bool on);

  State state_ = State::kNone;
  fdf::MmioView mmio_;
  std::unordered_map<std::string, fidl::ClientEnd<fclock::Clock>> clock_clients_;
  fidl::ClientEnd<freset::Reset> reset_client_;
  fidl::ClientEnd<fvreg::Vreg> regulator_client_;
  fdf::Dispatcher interconnect_dispatcher_;
  async_patterns::DispatcherBound<InterconnectHandler> interconnect_handler_;
  bool power_on_{false};
};

std::unique_ptr<QualcommExtension> QualcommExtension::Create(Dwc3* parent,
                                                             const fdf::MmioView& mmio) {
  TRACE_DURATION("dwc3", "QualcommExtension::Create");
  // Get all resources.
  static const std::unordered_map<BusPath, const std::string> kBusPathNames{
      {BusPath::kUsbDdr, "usb-ddr"}, {BusPath::kUsbIpa, "usb-ipa"}, {BusPath::kDdrUsb, "ddr-usb"}};

  static const std::vector<std::string> kClockNames{"core-clk", "iface-clk", "bus-aggr-clk",
                                                    "xo",       "sleep-clk", "utmi-clk"};

  if (mmio.get_size() < HsPhyCtrl::Get().addr() + sizeof(HsPhyCtrl::ValueType)) {
    fdf::info("MMIO is too small to be qualcomm chipset");
    return nullptr;
  }

  std::unordered_map<BusPath, fidl::ClientEnd<fhi::Path>> interconnect_clients;
  for (const auto& [path, node_name] : kBusPathNames) {
    auto interconnect_result = parent->incoming()->OpenService<fhi::PathService>(node_name);
    if (interconnect_result.is_error()) {
      fdf::info("Failed to open interconnect service {}, assuming not qualcomm chipset", node_name);
      return nullptr;
    }
    auto interconnect_client = interconnect_result->connect_path();
    if (interconnect_client.is_error()) {
      fdf::info("Failed to connect to interconnect {}, assuming not qualcomm chipset", node_name);
      return nullptr;
    }
    interconnect_clients[path] = std::move(*interconnect_client);
  }

  std::unordered_map<std::string, fidl::ClientEnd<fclock::Clock>> clock_clients;
  for (const auto& name : kClockNames) {
    auto clock_result = parent->incoming()->OpenService<fclock::Service>(name);
    if (clock_result.is_error()) {
      fdf::info("Failed to open clock service {}, assuming not qualcomm chipset", name);
      return nullptr;
    }
    auto clock_client = clock_result->connect_clock();
    if (clock_client.is_error()) {
      fdf::info("Failed to connect to clock {}, assuming not qualcomm chipset", name);
      return nullptr;
    }
    clock_clients[name] = std::move(*clock_client);
  }

  auto reset_result = parent->incoming()->OpenService<freset::Service>("core_reset");
  if (reset_result.is_error()) {
    fdf::info("Failed to open reset service, assuming not qualcomm chipset");
    return nullptr;
  }
  auto reset_client = reset_result->connect_reset();
  if (reset_client.is_error()) {
    fdf::info("Failed to connect to reset, assuming not qualcomm chipset");
    return nullptr;
  }

  auto regulator_result = parent->incoming()->OpenService<fvreg::Service>("dwc3-regulator");
  if (regulator_result.is_error()) {
    fdf::info("Failed to open regulator service, assuming not qualcomm chipset");
    return nullptr;
  }
  auto regulator_client = regulator_result->connect_vreg();
  if (regulator_client.is_error()) {
    fdf::info("Failed to connect to regulator, assuming not qualcomm chipset");
    return nullptr;
  }

  // Verify that the regulator is reachable before creating the platform extension.
  // A domain error (e.g. ZX_ERR_NOT_SUPPORTED from GDSC) indicates that the regulator
  // driver is present and responded. Only a framework error (such as ZX_ERR_PEER_CLOSED)
  // indicates the service is not present.
  if (fidl::Result result = fidl::Call(*regulator_client)->GetVoltageStep();
      result.is_error() && result.error_value().is_framework_error()) {
    fdf::info("Failed to query regulator, assuming not qualcomm chipset: {}", result.error_value());
    return nullptr;
  }

  auto dispatcher =
      fdf::SynchronizedDispatcher::Create(fdf::SynchronizedDispatcher::Options::kAllowSyncCalls,
                                          "dwc3-interconnect", [](fdf_dispatcher_t*) {});
  if (dispatcher.is_error()) {
    fdf::error("Failed to create interconnect dispatcher: {}", dispatcher);
    return nullptr;
  }

  return std::make_unique<QualcommExtension>(mmio, std::move(interconnect_clients),
                                             std::move(clock_clients), std::move(*reset_client),
                                             std::move(*regulator_client), std::move(*dispatcher));
}

zx::result<> QualcommExtension::VoteBandwidth(State state) {
  TRACE_DURATION("dwc3", "QualcommExtension::VoteBandwidth", "state", static_cast<uint8_t>(state));
  if (state_ == state) {
    // Already in the correct state
    return zx::ok();
  }
  state_ = state;
  SetInterconnectBandwidths(state_);
  return zx::ok();
}

void QualcommExtension::SetInterconnectBandwidths(State state) {
  TRACE_DURATION("dwc3", "QualcommExtension::SetInterconnectBandwidths", "state",
                 static_cast<uint8_t>(state));
  static const std::unordered_map<State, std::unordered_map<BusPath, std::pair<uint32_t, uint32_t>>>
      kVoteMap = {
          {
              State::kNone,
              {
                  {BusPath::kUsbDdr, {0, 0}},
                  {BusPath::kUsbIpa, {0, 0}},
                  {BusPath::kDdrUsb, {0, 0}},
              },
          },
          {
              State::kNominal,
              {
                  {BusPath::kUsbDdr, {1'000'000, 1'250'000}},
                  {BusPath::kUsbIpa, {0, 2'400'000}},
                  {BusPath::kDdrUsb, {0, 40'000'000}},
              },
          },
          {
              State::kSvs,
              {
                  {BusPath::kUsbDdr, {240'000'000, 700'000'000}},
                  {BusPath::kUsbIpa, {0, 2'400'000}},
                  {BusPath::kDdrUsb, {0, 40'000'000}},
              },
          },
          {
              State::kMin,
              {
                  {BusPath::kUsbDdr, {1'000, 1'000}},
                  {BusPath::kUsbIpa, {1'000, 1'000}},
                  {BusPath::kDdrUsb, {1'000, 1'000}},
              },
          },
  };

  const auto& votes = kVoteMap.at(state);
  sync_completion_t completion;
  auto count = std::make_shared<std::atomic_size_t>(votes.size());

  for (const auto& [path, vote] : votes) {
    const auto& [average, peak] = vote;
    interconnect_handler_.AsyncCall(&InterconnectHandler::SetBandwidth, path, average, peak,
                                    [count, &completion]() {
                                      if (count->fetch_sub(1) == 1) {
                                        sync_completion_signal(&completion);
                                      }
                                    });
  }

  sync_completion_wait(&completion, ZX_TIME_INFINITE);
}

zx::result<> QualcommExtension::VoteVoltage(bool on) {
  TRACE_DURATION("dwc3", "QualcommExtension::VoteVoltage", "on", on);
  if (on) {
    fidl::Result enable = fidl::Call(regulator_client_)->Enable();
    if (enable.is_error()) {
      fdf::error("failed to enable regulator: {}", enable.error_value());
      return zx::error(enable.error_value().is_domain_error()
                           ? enable.error_value().domain_error()
                           : enable.error_value().framework_error().status());
    }
  } else {
    fidl::Result disable = fidl::Call(regulator_client_)->Disable();
    if (disable.is_error()) {
      fdf::error("failed to disable regulator: {}", disable.error_value());
      return zx::error(disable.error_value().is_domain_error()
                           ? disable.error_value().domain_error()
                           : disable.error_value().framework_error().status());
    }
  }

  return zx::ok();
}

zx::result<> QualcommExtension::VoteClocks(bool on) {
  TRACE_DURATION("dwc3", "QualcommExtension::VoteClocks", "on", on);
  constexpr std::array<std::string, 6> kClockNames{
      "xo", "sleep-clk", "iface-clk", "core-clk", "utmi-clk", "bus-aggr-clk",
  };

  if (on) {
    for (const std::string& name : kClockNames) {
      fidl::Result enable = fidl::Call(clock_clients_.at(name))->Enable();
      if (enable.is_error()) {
        fdf::error("could not enable clk {}: {}", name, enable.error_value());
        return zx::error(enable.error_value().is_domain_error()
                             ? enable.error_value().domain_error()
                             : enable.error_value().framework_error().status());
      }
    }
  } else {
    // Disable clocks in the opposite order.
    for (const std::string& name : kClockNames | std::views::reverse) {
      fidl::Result disable = fidl::Call(clock_clients_.at(name))->Disable();
      if (disable.is_error()) {
        fdf::error("could not disable clk {}: {}", name, disable.error_value());
        return zx::error(disable.error_value().is_domain_error()
                             ? disable.error_value().domain_error()
                             : disable.error_value().framework_error().status());
      }
    }
  }

  return zx::ok();
}

}  // namespace

zx::eventpair Dwc3::AcquireWakeLease() {
  TRACE_DURATION("dwc3", "AcquireWakeLease");
  if (!config_ || !config_->enable_suspend()) {
    return {};
  }

  auto sag_client = incoming_->Connect<fuchsia_power_system::ActivityGovernor>();
  if (sag_client.is_error()) {
    fdf::warn("Failed to connect to SystemActivityGovernor: {}.", sag_client.status_string());
    return {};
  }

  zx::eventpair client_end, server_end;
  zx_status_t status = zx::eventpair::create(0, &client_end, &server_end);
  if (status != ZX_OK) {
    fdf::error("Failed to create eventpair: {}", zx_status_get_string(status));
    return {};
  }

  auto result =
      fidl::Call(sag_client.value())
          ->AcquireWakeLeaseWithToken({{.name = "dwc3", .server_token = std::move(server_end)}});
  if (result.is_ok()) {
    return client_end;
  }

  if (result.error_value().is_framework_error()) {
    fdf::warn("Failed to acquire wake lease: {}", result.error_value());
    return {};
  }

  switch (result.error_value().domain_error()) {
    case fuchsia_power_system::AcquireWakeLeaseError::kInternal:
      fdf::warn("Failed to acquire wake lease: Internal");
      break;
    case fuchsia_power_system::AcquireWakeLeaseError::kInvalidName:
      fdf::warn("Failed to acquire wake lease: Invalid name");
      break;
    default:
      ZX_PANIC("Unknown AcquireWakeLeaseError value: %u",
               static_cast<uint32_t>(result.error_value().domain_error()));
      break;
  }

  return {};
}

zx::result<> Dwc3::Start(fdf::DriverContext context) {
  TRACE_DURATION("dwc3", "Dwc3::Start");
  config_ = context.take_config<dwc3_config::Config>();
  inspector_ = context.CreateInspector(this);
  incoming_ = context.take_incoming();

  auto phy_result = incoming()->Connect<fphy::Service::Device>("dwc3-phy");
  if (phy_result.is_ok()) {
    phy_ =
        fidl::Client<fuchsia_hardware_usb_phy::UsbPhy>(std::move(phy_result.value()), dispatcher());
  }

  // Set up Inspect data.
  metrics_.Init();
  dwc3_root_ = inspector().root().CreateLazyNode("dwc3", [this] {
    return fpromise::make_ok_promise(this->metrics_.RecordMetrics(get_mmio(), this));
  });

  if (zx_status_t status = AcquirePDevResources(); status != ZX_OK) {
    fdf::error("AcquirePDevResources: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  // Platform extensions require platform-specific hardware mocks. Gating this on
  // bypass_platform_extension allows generic DWC3 tests to skip platform mocks.
  if (!config_->bypass_platform_extension()) {
    std::unique_ptr<PlatformExtension> extension =
        QualcommExtension::Create(this, get_mmio()->View(0));

    if (extension) {
      if (zx::result result = extension->Start(); result.is_error()) {
        fdf::error("Failed platform extension start: {}", result);
        return result.take_error();
      }
      platform_extension_ = std::move(extension);
    }
  }

  auto watcher_result = incoming()->Connect<fphy::ConnectionWatcherService::Watcher>("dwc3-phy");
  if (watcher_result.is_ok()) {
    connection_watcher_ = fidl::Client<fuchsia_hardware_usb_phy::ConnectionWatcher>(
        std::move(watcher_result.value()), dispatcher());
    connection_watcher_state_ = ConnectionWatcherState::kProbing;
  }

  // Start the hanging-get call loop. Every later call is issued by RearmConnectionWatcher() once
  // the previous status has been fully applied.
  RearmConnectionWatcher(AcquireWakeLease());

  if (zx_status_t status = Init(); status != ZX_OK) {
    return zx::error(status);
  }

  auto dci_handler = dci_bindings_.CreateHandler(this, dispatcher(), fidl::kIgnoreBindingClosure);

  auto serve_dci_result =
      outgoing()->AddService<fdci::UsbDciService>(fdci::UsbDciService::InstanceHandler({
          .device = std::move(dci_handler),
      }));

  if (serve_dci_result.is_error()) {
    fdf::error("Failed to add UsbDci service: {}", serve_dci_result.status_value());
    return serve_dci_result.take_error();
  }

  auto policy_handler =
      policy_bindings_.CreateHandler(this, dispatcher(), fidl::kIgnoreBindingClosure);

  auto serve_policy_result =
      outgoing()->AddService<fpolicy::Service>(fpolicy::Service::InstanceHandler({
          .controller = std::move(policy_handler),
      }));

  if (serve_policy_result.is_error()) {
    fdf::error("Failed to add UsbPolicy service: {}", serve_policy_result.status_value());
    return serve_policy_result.take_error();
  }

  auto properties = std::vector{
      fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.usb.dci.UsbDciService"),
  };

  std::vector offers = {
      fdf::MakeOffer2<fdci::UsbDciService>(),
      fdf::MakeOffer2<fpolicy::Service>(),
  };
  std::optional mac_address_offer = mac_address_metadata_server_.CreateOffer();
  if (mac_address_offer.has_value()) {
    offers.push_back(std::move(mac_address_offer.value()));
  }
  std::optional serial_number_offer = serial_number_metadata_server_.CreateOffer();
  if (serial_number_offer.has_value()) {
    offers.push_back(std::move(serial_number_offer.value()));
  }

  auto child = AddChild("dwc3", properties, offers);
  if (child.is_error()) {
    fdf::error("Failed to add child: {}", child.status_value());
    return child.take_error();
  }
  child_ = fidl::SyncClient<fuchsia_driver_framework::NodeController>(std::move(*child));

  return zx::ok();
}

namespace {

constexpr std::string_view kDwc3ConfigId = "fuchsia.hardware.usb.dwc3.Config";

}  // namespace

zx::result<> Dwc3::LoadMetadata(fdf::PDev& pdev) {
  zx::result phy_meta = fdf_metadata::GetMetadataIfExists<fphy::Metadata>(incoming(), "dwc3-phy");
  if (phy_meta.is_error()) {
    fdf::error("Failed to retrieve usb-phy metadata: {}", phy_meta.status_string());
    return phy_meta.take_error();
  }
  if (phy_meta.value().has_value() && phy_meta.value()->usb_phy_modes().has_value()) {
    bool has_usb3 = false;
    bool has_usb2 = false;
    for (const auto& mode : *phy_meta.value()->usb_phy_modes()) {
      if (mode.protocol() == fphy::ProtocolVersion::kUsb30) {
        has_usb3 = true;
      } else if (mode.protocol() == fphy::ProtocolVersion::kUsb20) {
        has_usb2 = true;
      }
    }
    if (has_usb2 && !has_usb3) {
      max_speed_ = fdescriptor::UsbSpeed::kHigh;
    }
  }

  zx::result dict = pdev.GetFidlMetadata<fuchsia_driver_metadata::Dictionary>(kDwc3ConfigId);
  if (dict.is_error()) {
    if (dict.error_value() != ZX_ERR_NOT_FOUND) {
      fdf::error("Failed to retrieve {} metadata: {}", kDwc3ConfigId, dict.status_string());
      return dict.take_error();
    }
    return zx::ok();
  }

  std::optional config = dwc3_metadata::Config::Parse(*dict);
  ZX_ASSERT(config.has_value());

  if (config->interrupt_moderation_us.has_value()) {
    uint32_t value = *config->interrupt_moderation_us;
    if (value > std::numeric_limits<uint16_t>::max() / 4) {
      fdf::error("interrupt_moderation_us value {} out of range for 16-bit IMODI register", value);
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }
    interrupt_moderation_ = value * 4;  // units of 250ns.
  } else {
    interrupt_moderation_ = 0;
  }

  fladj_ = config->quirk_frame_length_adjustment;
  if (fladj_.has_value() && *fladj_ > 0x3fu) {
    fdf::info(
        "quirk_frame_length_adjustment value {:#x} exceeds maximum of 0x3f and will be masked",
        *fladj_);
  }

  fladj_refclk_lpm_sel_ = config->gfladj_refclk_lpm_sel_quirk.value_or(false);
  io_coherent_dma_ = config->io_coherent_dma.value_or(false);

  fdf::info(
      "Loaded dwc3 config: interrupt_moderation={} (250ns units), fladj={}, "
      "gfladj_refclk_lpm_sel={}, io_coherent_dma={}",
      interrupt_moderation_,
      fladj_.has_value() ? std::format("{:#x}", *fladj_) : std::string("none"),
      fladj_refclk_lpm_sel_, io_coherent_dma_);

  return zx::ok();
}

zx_status_t Dwc3::AcquirePDevResources() {
  TRACE_DURATION("dwc3", "Dwc3::AcquirePDevResources");
  auto pdev_result = incoming()->OpenService<fpdev::Service>("pdev");
  if (pdev_result.is_error()) {
    fdf::error("incoming()->OpenService<fpdev::Service>(): {}", pdev_result.status_value());
    return pdev_result.error_value();
  }
  auto pdev_client_end = pdev_result->connect_device();
  if (pdev_client_end.is_error()) {
    fdf::error("pdev_result->connect_device(): {}", pdev_client_end.status_value());
    return pdev_client_end.error_value();
  }
  pdev_ = fdf::PDev{std::move(pdev_client_end.value())};

  if (zx::result result = LoadMetadata(pdev_); result.is_error()) {
    return result.status_value();
  }

  if (zx::result result = mac_address_metadata_server_.ForwardAndServe(*outgoing(), dispatcher(),
                                                                       incoming(), "pdev");
      result.is_error()) {
    fdf::error("Failed to forward mac address metadata: {}", result);
    return result.status_value();
  }

  if (zx::result result = serial_number_metadata_server_.ForwardAndServe(*outgoing(), dispatcher(),
                                                                         incoming(), "pdev");
      result.is_error()) {
    fdf::error("Failed to forward serial number metadata: {}", result);
    return result.status_value();
  }

  auto mmio = pdev_.MapMmio(0);
  if (mmio.is_error()) {
    fdf::error("MapMmio failed: {}", mmio);
    return mmio.error_value();
  }
  mmio_ = std::move(*mmio);

  auto bti = pdev_.GetBti(0);
  if (bti.is_error()) {
    fdf::error("GetBti failed: {}", bti);
    return bti.error_value();
  }
  bti_ = std::move(*bti);

  auto irq = pdev_.GetInterrupt(0);
  if (irq.is_error()) {
    fdf::error("GetInterrupt failed: {}", irq);
    return irq.error_value();
  }
  irq_ = std::move(*irq);

  return ZX_OK;
}

zx_status_t Dwc3::Init() {
  TRACE_DURATION("dwc3", "Dwc3::Init");
  // Start by identifying our hardware and making sure that we recognize it, and
  // it is a version that we know we can support.  Then, reset the hardware so
  // that we know it is in a good state.
  // Now that we have our registers, check to make sure that we are running on
  // a version of the hardware that we support.
  if (zx_status_t status = CheckHwVersion(); status != ZX_OK) {
    fdf::error("CheckHwVersion failed: {}", zx_status_get_string(status));
    return status;
  }

  // Now that we have our registers, reset the hardware.  This will ensure that
  // we are starting from a known state moving forward.
  if (zx_status_t status = ResetHw(); status != ZX_OK) {
    fdf::error("HW Reset Failed: {}", zx_status_get_string(status));
    return status;
  }

  // Finally, figure out the number of endpoints that this version of the
  // controller supports.
  auto hwparams3 = GHWPARAMS3::Get().ReadFrom(get_mmio());
  uint32_t total_eps = hwparams3.DWC_USB31_NUM_EPS();
  uint32_t num_in_eps = hwparams3.DWC_USB31_NUM_IN_EPS();

  if (total_eps < num_in_eps || total_eps < 2 || num_in_eps == 0 || (total_eps - num_in_eps) == 0 ||
      num_in_eps > 16 || (total_eps - num_in_eps) > 16 || total_eps > 32) {
    fdf::error("dwc3: Invalid hardware parameters: total_eps={}, num_in_eps={}", total_eps,
               num_in_eps);
    return ZX_ERR_NOT_SUPPORTED;
  }

  num_in_eps_ = num_in_eps;
  num_out_eps_ = total_eps - num_in_eps;

  uint32_t ep_count = total_eps;
  if (ep_count < (kUserEndpointStartNum + 1)) {
    fdf::error("HW supports only {} physical endpoints, but at least {} are needed to operate.",
               ep_count, (kUserEndpointStartNum + 1));
    return ZX_ERR_NOT_SUPPORTED;
  }

  InitHardwareInfo();

  // Now go ahead and allocate the user endpoint storage and uep servers.
  user_endpoints_.Init(ep_count - kUserEndpointStartNum, bti_, this);

  // Now that we have our BTI, and have reset our hardware, we can go ahead and
  // release the quarantine on any pages which may have been previously pinned
  // by this BTI.
  if (zx_status_t status = bti_.release_quarantine(); status != ZX_OK) {
    fdf::error("Release quarantine failed: {}", zx_status_get_string(status));
    return status;
  }

  // If something goes wrong after this point, make sure to release any of our
  // allocated dma buffers.
  auto cleanup = fit::defer([this]() { ReleaseResources(); });

  zx::result result = event_fifo_.Init(bti_, CachedFifoMode());
  if (result.is_error()) {
    fdf::error("Event FIFO init failed: {}", result);
    return result.error_value();
  }

  // Now that we have allocated our event buffer, we have at least one region
  // pinned.  We need to be sure to place the hardware into reset before
  // unpinning the memory during shutdown.
  has_pinned_memory_ = true;

  const dma_buffer::CacheOptions ep0_cache_options =
      io_coherent_dma_ ? dma_buffer::CacheOptions::kEnabled : dma_buffer::CacheOptions::kDisabled;
  zx_status_t status = dma_buffer::CreateBufferFactory()->CreateContiguous(
      bti_, kEp0BufferSize, kAlignmentLog2, ep0_cache_options, &ep0_.buffer);
  if (status != ZX_OK) {
    fdf::error("ep0_buffer init failed: {}", zx_status_get_string(status));
    return status;
  }

  if (zx_status_t status = Ep0Init(); status != ZX_OK) {
    fdf::error("Ep0Init init failed: {}", zx_status_get_string(status));
    return status;
  }

  irq_handler_.set_object(irq_.get());
  irq_handler_.Begin(fdf::Dispatcher::GetCurrent()->async_dispatcher());
  // Ack IRQ in case previous ack was hanging
  irq_.ack();

  // Things went well.  Cancel our cleanup routine.
  cleanup.cancel();
  return ZX_OK;
}

void Dwc3::ReleaseResources() {
  TRACE_DURATION("dwc3", "Dwc3::ReleaseResources");
  // If we managed to get our registers mapped, place the device into reset so
  // we are certain that there is no DMA going on in the background.
  if (mmio_.has_value() && power_on_) {
    // While the core can still execute commands, end whatever is still running and return the
    // requests; nothing may rely on an endpoint event once the core is in reset.
    StopActiveTransfers();

    if (zx_status_t status = ResetHw(); status != ZX_OK) {
      // Deliberately panic and terminate this driver if we fail to place the
      // hardware into reset at this point and we have any pinned memory..  We do this
      // deliberately because, if we cannot put the hardware into reset, it may still be accessing
      // pages we previously pinned using DMA.  If we are on a system with no
      // IOMMU, deliberately terminating the process will ensure that our
      // pinned pages are quarantined instead of being returned to the page
      // pool.
      if (has_pinned_memory_ || HasUncertainDma()) {
        fdf::error(
            "Failed to place HW into reset during shutdown ({}), self-terminating in order "
            "to ensure quarantine",
            zx_status_get_string(status));
        ZX_ASSERT(false);
      }
    }
  }
  if (HasUncertainDma()) {
    fdf::error(
        "Endpoint DMA quiescence remains uncertain during shutdown, self-terminating in order "
        "to ensure quarantine");
    ZX_ASSERT(false);
  }

  // Now go ahead and release any buffers we may have pinned.
  ep0_.buffer.reset();
  ep0_.shared_fifo.Release();
  ep0_.out.queued_trbs = 0;
  ep0_.in.queued_trbs = 0;

  for (UserEndpoint& uep : user_endpoints_) {
    uep.fifo.Release();
    uep.ep.queued_trbs = 0;
  }

  event_fifo_.Release();
  has_pinned_memory_ = false;
}

zx_status_t Dwc3::CheckHwVersion() {
  TRACE_DURATION("dwc3", "Dwc3::CheckHwVersion");
  auto* mmio = get_mmio();
  auto gsnpsid = GSNPSID::Get().ReadFrom(mmio);

  auto core_id = static_cast<uint16_t>(gsnpsid.core_id());

  if (core_id == 0x5533) {
    // Major and minor versioning is in nibble-packed binary-coded-decimal format with the revision
    // encoded in hex (e.g. 0x330a decodes to 3.30a).
    const uint8_t n1 = (gsnpsid.release_number() & 0xf000) >> 12;
    const uint8_t n2 = (gsnpsid.release_number() & 0x0f00) >> 8;
    const uint8_t n3 = (gsnpsid.release_number() & 0x00f0) >> 4;
    const uint8_t n4 = (gsnpsid.release_number() & 0x000f) >> 0;

    const uint8_t major = n1;
    const uint8_t minor = n2 * 10 + n3;
    const uint8_t rev = n4;

    // GFLADJ is supported on core versions 2.50a+
    // clang-format off
    supports_gfladj_ = (
        major > 2
        || (major == 2 && minor >= 50));
    // clang-format on

    // DEPCMD.CLEARPENDIN (STAR 9000614252) is supported on core versions 2.60a+.
    supports_clear_pend_in_ = major > 2 || (major == 2 && minor >= 60);

    fdf::info("Detected Synopsys DWC_usb3 core version {}.{:02d}{:x}", major, minor, rev);
    return ZX_OK;
  }

  if (core_id == 0x3331) {
    auto ver_num = USB31_VER_NUMBER::Get().ReadFrom(mmio);
    auto ver_type = USB31_VER_TYPE::Get().ReadFrom(mmio);

    supports_gfladj_ = true;
    supports_clear_pend_in_ = true;

    fdf::info("Detected Synopsys DWC_usb31 core version number 0x{:08x} type 0x{:08x}",
              ver_num.reg_value(), ver_type.reg_value());
    return ZX_OK;
  }

  fdf::error("Unsupported Synopsys core id 0x{:04x}", core_id);
  return ZX_ERR_NOT_SUPPORTED;
}

zx_status_t Dwc3::ResetHw() {
  TRACE_DURATION("dwc3", "Dwc3::ResetHw");
  auto* mmio = get_mmio();

  // In High-Speed only mode, the SuperSpeed PIPE3 clock is unpowered; force internal 3.0 logic
  // domains onto the USB 2.0 UTMI clock before issuing a core reset so DCTL.CSFTRST can complete.
  if (max_speed_ == fdescriptor::UsbSpeed::kHigh) {
    GUCTL1::Get().ReadFrom(mmio).set_DEV_FORCE_20_CLK_FOR_30_CLK(1).WriteTo(mmio);
  }

  // Clear the run/stop bit and request a software reset. Mask write-trigger ULSTCHNGREQ and
  // KeepConnect bits to 0 so RMW does not trigger unintended link-state transitions.
  peripheral_started_ = false;
  DCTL::Get()
      .ReadFrom(mmio)
      .set_ULSTCHNGREQ(0)
      .set_KeepConnect(0)
      .set_RUN_STOP(0)
      .set_CSFTRST(1)
      .WriteTo(mmio);

  // HW will clear the software reset bit when it is finished with the reset
  // process.
  zx::time start = zx::clock::get_monotonic();
  while (DCTL::Get().ReadFrom(mmio).CSFTRST()) {
    if ((zx::clock::get_monotonic() - start) >= kHwResetTimeout) {
      metrics_.RecordResetTimeout();
      metrics_.RecordEvent("Error: Hardware reset timed out!");
      for (const UserEndpoint& uep : user_endpoints_) {
        if (uep.server.has_value() && uep.server->HasDeferredUnpinVmos()) {
          fdf::warn(
              "Dwc3::ResetHw ep {}: hardware reset timed out; keeping {} bytes of deferred VMOs "
              "pinned (bounded by {} bytes/ep) to prevent DMA use-after-unpin until the next "
              "successful ResetHw() or PowerDownCore() (or BTI quarantine on "
              "Stop()/ReleaseResources())",
              uep.ep.ep_num, uep.server->GetTotalPinnedBytes(),
              usb::EndpointServer::kMaxTotalPinnedBytes);
        }
      }
      return ZX_ERR_TIMED_OUT;
    }
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }

  // Fuchsia's dwc3.cc currently only supports device/peripheral mode.
  // Restore controller mode to device after software reset.
  GCTL::Get().ReadFrom(mmio).set_PRTCAPDIR(GCTL::PRTCAPDIR_DEVICE).WriteTo(mmio);

  // Mask event interrupts immediately after reset to prevent level interrupt storms
  // while the controller is unconfigured or stopped.
  GEVNTSIZ::Get(0).FromValue(0).set_EVNTINTRPTMASK(1).WriteTo(mmio);

  ConfigureCoreRegisters();

  for (Endpoint* ep : {&ep0_.out, &ep0_.in}) {
    ep->ClearStallState();
    ep->stale_starts_to_end = 0;
    ep->sync_failed_start_events = 0;
    if (ep0_.shared_fifo.TotalSlots() > 0 && ep->queued_trbs > 0) {
      ep0_.shared_fifo.SkipTrbs(ep->queued_trbs);
      ep->queued_trbs = 0;
    }
  }
  for (UserEndpoint& uep : user_endpoints_) {
    uep.ep.ClearStallState();
    uep.ep.stale_starts_to_end = 0;
    uep.ep.stale_cancels_to_ignore = 0;
    uep.ep.sync_failed_start_events = 0;
    uep.ep.dma_quiesce_uncertain = false;
    if (uep.server.has_value()) {
      uep.server->OnEndpointIdle();
    }
  }
  CancelAllEndpointIdleCallbacks();
  FlushAllHardwareIdleCallbacks();

  return ZX_OK;
}

void Dwc3::ConfigureCoreRegisters() {
  auto* mmio = get_mmio();

  // Clear burst bits [7:0] (including reset default INCRBRSTENA) before enabling fixed INCR4
  // bursts, while preserving upper SoC AXI cache/endianness bits [31:8].
  auto gsbuscfg0 = GSBUSCFG0::Get().ReadFrom(mmio);
  gsbuscfg0.set_reg_value(gsbuscfg0.reg_value() & ~0xffu).set_INCR4BRSTENA(1).WriteTo(mmio);

  // Enable TRB_SRP bit reporting.
  auto guctl1 = GUCTL1::Get().ReadFrom(mmio);
  guctl1.set_DEV_TRB_OUT_SPR_IND(1).WriteTo(mmio);

  // Leave GUCTL2.Rst_actbitlater cleared (0): when Rst_actbitlater is set on DWC_usb3 3.10a+,
  // hardware stalls DEPCMD.CMDACT on non-EP0 DEPENDXFER whenever EP0 is not armed in Setup phase,
  // deadlocking single-threaded dispatchers that also service EP0 setup interrupts. Runtime
  // endpoint cancels synchronize via DEPEVT_CMD_CMPLT (CMDIOC=1) instead.

  // In High-Speed only mode, the SuperSpeed PIPE3 clock is unpowered; force internal 3.0 logic
  // domains onto the USB 2.0 UTMI clock so core operations and soft resets succeed.
  if (max_speed_ == fdescriptor::UsbSpeed::kHigh) {
    GUCTL1::Get().ReadFrom(mmio).set_DEV_FORCE_20_CLK_FOR_30_CLK(1).WriteTo(mmio);
  }

  if (supports_gfladj_ && (fladj_.has_value() || fladj_refclk_lpm_sel_)) {
    auto gfladj = GFLADJ::Get().ReadFrom(mmio);
    if (fladj_.has_value()) {
      gfladj.set_GFLADJ_30MHZ(*fladj_ & 0x3f);
      gfladj.set_GFLADJ_30MHZ_SDBND_SEL(1);
    }
    if (fladj_refclk_lpm_sel_) {
      gfladj.set_GFLADJ_REFCLK_LPM_SEL(1);
    }
    gfladj.WriteTo(mmio);
  }
}

void Dwc3::SetDeviceAddress(uint32_t address) {
  TRACE_DURATION("dwc3", "Dwc3::SetDeviceAddress", "address", address);
  auto* mmio = get_mmio();

  DCFG::Get().ReadFrom(mmio).set_DEVADDR(address).WriteTo(mmio);

  if (address > 0) {
    SetDeviceState(fpolicy::DeviceState::kAddress, static_cast<uint8_t>(address));
  } else {
    SetDeviceState(fpolicy::DeviceState::kDefault, 0);
  }
}

zx_status_t Dwc3::StartPeripheralMode() {
  TRACE_DURATION("dwc3", "Dwc3::StartPeripheralMode");
  ZX_DEBUG_ASSERT(!peripheral_started_);
  auto* mmio = get_mmio();

  ConfigureCoreRegisters();

  if (interrupt_moderation_ != 0) {
    // Enable interrupt moderation.
    DEVIMOD::Get(0).FromValue(0).set_IMODI(interrupt_moderation_).WriteTo(mmio);
  }

  // configure and enable PHYs
  GUSB2PHYCFG::Get(0)
      .ReadFrom(mmio)
      .set_USBTRDTIM(9)    // USB2.0 Turn-around time == 9 phy clocks
      .set_ULPIAUTORES(0)  // No auto resume
      .set_ENBLSLPM(0)     // Disable PHY suspend for stability
      .set_SUSPENDUSB20(0)
      .WriteTo(mmio);

  GUSB3PIPECTL::Get(0)
      .ReadFrom(mmio)
      .set_DELAYP1TRANS(0)
      .set_SUSPENDENABLE(0)
      .set_LFPSFILTER(1)
      .set_SS_TX_DE_EMPHASIS(1)
      .WriteTo(mmio);

  // In High-Speed only mode, the SuperSpeed PIPE3 clock is unpowered; force internal 3.0 logic
  // domains onto the USB 2.0 UTMI clock so core operations and soft resets succeed.
  if (max_speed_ == fdescriptor::UsbSpeed::kHigh) {
    GUCTL1::Get().ReadFrom(mmio).set_DEV_FORCE_20_CLK_FOR_30_CLK(1).WriteTo(mmio);
  }

  // Maximum SuperSpeed OUT burst size (NumP, max 16) advertised in USB 3.x ACK/ERDY headers;
  // ignored by hardware when operating in USB 2.0 High-Speed mode.
  constexpr uint32_t nump = 16;
  const uint32_t devspd =
      (max_speed_ == fdescriptor::UsbSpeed::kHigh) ? DCFG::DEVSPD_HIGH : DCFG::DEVSPD_SUPER;
  DCFG::Get()
      .ReadFrom(mmio)
      .set_NUMP(nump)      // number of SuperSpeed receive burst buffers
      .set_DEVSPD(devspd)  // max speed based on PHY metadata
      .set_DEVADDR(0)      // device address is 0
      .WriteTo(mmio);

  // Program the location of the event buffer, then enable event delivery.
  if (zx_status_t status = StartEvents(); status != ZX_OK) {
    fdf::error("StartPeripheralMode: StartEvents failed ({}); refusing to assert DCTL.RUN_STOP",
               zx_status_get_string(status));
    StopEvents();
    return status;
  }

  if (zx_status_t status = Ep0Start(); status != ZX_OK) {
    fdf::error("StartPeripheralMode: Ep0Start failed ({}); refusing to assert DCTL.RUN_STOP",
               zx_status_get_string(status));
    StopEvents();
    Ep0Reset();
    return status;
  }

  // Per Synopsys DWC_usb31 Databook §4.1.1 / §8.1.1, never assert DCTL.RUN_STOP unless EP0 OUT
  // has an armed SETUP TRB.
  if (ep0_.state != Ep0::State::Setup ||
      ep0_.out.transfer_state != Endpoint::TransferState::kStartingSingle) {
    fdf::error(
        "StartPeripheralMode: EP0 not armed after Ep0Start (state={}, xfer_state={}); "
        "refusing to assert DCTL.RUN_STOP",
        ep0_.state, ep0_.out.transfer_state);
    StopEvents();
    Ep0Reset();
    return ZX_ERR_BAD_STATE;
  }

  // Set the run/stop bit to start the controller, masking write-trigger ULSTCHNGREQ and KeepConnect
  // bits to 0 so RMW does not trigger unintended link-state transitions.
  peripheral_started_ = true;
  DCTL::Get().ReadFrom(mmio).set_ULSTCHNGREQ(0).set_KeepConnect(0).set_RUN_STOP(1).WriteTo(mmio);
  return ZX_OK;
}

zx_status_t Dwc3::StartPeripheralModeWithRetry() {
  zx_status_t status = StartPeripheralMode();
  if (status == ZX_OK) {
    return ZX_OK;
  }
  fdf::warn("StartPeripheralMode failed ({}); resetting controller and retrying once",
            zx_status_get_string(status));
  metrics_.RecordEvent("StartPeripheralMode failed; resetting controller and retrying once");
  if (zx_status_t reset_status = ResetHw(); reset_status != ZX_OK) {
    fdf::error("ResetHw failed during StartPeripheralMode retry: {}",
               zx_status_get_string(reset_status));
    return reset_status;
  }
  status = StartPeripheralMode();
  if (status != ZX_OK) {
    static_cast<void>(ResetHw());
  }
  return status;
}

void Dwc3::FailConnect() {
  metrics_.RecordConnectFailure();
  link_connected_ = false;
  connection_speed_ = fdescriptor::UsbSpeed::kUndefined;
  // PowerDownCore() returns early without suspending the platform extension when !power_on_.
  // Ensure it runs full teardown if ApplyConnectStatusChanged(true) failed during ResetHw() before
  // setting power_on_ = true.
  power_on_ = true;
  PowerDownCore();
  SetDeviceState(fpolicy::DeviceState::kNotAttached, 0);
  if (dci_intf_.is_valid()) {
    fidl::Arena arena;
    dci_intf_.buffer(arena)->SetConnected(false).Then(
        [](fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDciInterface::SetConnected>&
               result) {
          if (!result.ok()) {
            fdf::error("(framework) SetConnected(false) (FailConnect): {}",
                       result.FormatDescription());
          } else if (result->is_error()) {
            fdf::error("SetConnected(false) (FailConnect): {}",
                       zx_status_get_string(result->error_value()));
          }
        });
  }
  NotifyPhyConnectStatus(false);
}

void Dwc3::ResetConfiguration() {
  TRACE_DURATION("dwc3", "Dwc3::ResetConfiguration");
  ResetUserEndpoints();

  if (dci_intf_.is_valid()) {
    fidl::Arena arena;
    dci_intf_.buffer(arena)->SetConnected(true).Then(
        [](fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDciInterface::SetConnected>&
               result) {
          if (!result.ok()) {
            fdf::error("(framework) SetConnected() (ResetConfiguration): {}",
                       result.FormatDescription());
          } else if (result->is_error()) {
            fdf::error("SetConnected(): {}", zx_status_get_string(result->error_value()));
          }
        });
  }

  NotifyPhyConnectStatus(true);
}

void Dwc3::HandleResetEvent() {
  TRACE_DURATION("dwc3", "Dwc3::HandleResetEvent");
  fdf::info("Dwc3::HandleResetEvent");

  // Clear any active USB 2.0 test mode in DCTL.TSTCTL on bus reset, masking ULSTCHNGREQ to
  // avoid triggering an unintended link state change.
  if (auto dctl = DCTL::Get().ReadFrom(get_mmio()); dctl.TSTCTL() != 0) {
    dctl.set_ULSTCHNGREQ(0).set_TSTCTL(0).WriteTo(get_mmio());
  }
  ResetEndpointsForBusTransition();
  SetDeviceAddress(0);
  connection_speed_ = fdescriptor::UsbSpeed::kUndefined;
  SetDeviceState(fpolicy::DeviceState::kDefault);

  if (dci_intf_.is_valid()) {
    fidl::Arena arena;
    dci_intf_.buffer(arena)->SetConnected(false).Then(
        [](fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDciInterface::SetConnected>&
               result) {
          if (!result.ok()) {
            fdf::error("(framework) SetConnected() (HandleResetEvent): {}",
                       result.FormatDescription());
          } else if (result->is_error()) {
            fdf::error("SetConnected(): {}", zx_status_get_string(result->error_value()));
          }
        });
  }
}

void Dwc3::HandleConnectionDoneEvent() {
  TRACE_DURATION("dwc3", "Dwc3::HandleConnectionDoneEvent");
  uint16_t ep0_max_packet = 0;
  fdescriptor::wire::UsbSpeed new_speed{fdescriptor::UsbSpeed::kUndefined};
  metrics_.RecordEvent("USB Reset Complete. Setting up control endpoint.");

  auto* mmio = get_mmio();

  uint32_t speed = DSTS::Get().ReadFrom(mmio).CONNECTSPD();

  switch (speed) {
    case DSTS::CONNECTSPD_HIGH:
      new_speed = fdescriptor::UsbSpeed::kHigh;
      ep0_max_packet = 64;
      break;
    case DSTS::CONNECTSPD_FULL:
      new_speed = fdescriptor::UsbSpeed::kFull;
      ep0_max_packet = 64;
      break;
    case DSTS::CONNECTSPD_SUPER:
      new_speed = fdescriptor::UsbSpeed::kSuper;
      ep0_max_packet = 512;
      break;
    case DSTS::CONNECTSPD_ENHANCED_SUPER:
      new_speed = fdescriptor::UsbSpeed::kEnhancedSuper;
      ep0_max_packet = 512;
      break;
    default:
      fdf::error("unsupported speed {}", speed);
      break;
  }

  if (ep0_max_packet) {
    ep0_.cur_speed = new_speed;
    connection_speed_ = new_speed;
    if (platform_extension_) {
      if (zx::result result = platform_extension_->SetConnectionSpeed(connection_speed_);
          result.is_error()) {
        fdf::error("platform_extension_->SetConnectionSpeed failed: {}", result.status_string());
      }
    }
  }

  auto apply_ep0_max_packet = [this, ep0_max_packet]() {
    if (ep0_max_packet && ep0_.out.enabled && ep0_.in.enabled) {
      std::array eps{&ep0_.out, &ep0_.in};
      for (Endpoint* ep : eps) {
        ep->type = fdescriptor::EndpointType::kControl;
        ep->interval = 0;
        ep->max_packet_size = ep0_max_packet;
        if (zx_status_t status = CmdEpSetConfig(*ep, true); status != ZX_OK) {
          fdf::error("HandleConnectionDoneEvent: CmdEpSetConfig(ep{}) failed: {}", ep->ep_num,
                     zx_status_get_string(status));
        }
      }
    }
  };
  if (ep0_.out.enabled && ep0_.in.enabled) {
    // EP0 remains enabled across bus resets; update its max packet size immediately via
    // DEPCFG(ACTION_MODIFY) without waiting for user endpoints to finish draining.
    apply_ep0_max_packet();
    if (ep0_.state == Ep0::State::None &&
        ep0_.out.transfer_state == Endpoint::TransferState::kIdle &&
        ep0_.in.transfer_state == Endpoint::TransferState::kIdle &&
        ep0_.out.stale_starts_to_end == 0 && ep0_.in.stale_starts_to_end == 0) {
      if (zx_status_t status = Ep0QueueSetup(); status != ZX_OK) {
        fdf::error("HandleConnectionDoneEvent: recovery Ep0QueueSetup failed: {}",
                   zx_status_get_string(status));
      }
    }
  } else {
    // Defensive fallback if EP0 was disabled (requires DEPSTARTCFG(0) after user EPs idle).
    WaitForAllUserEndpointsIdle([this, apply_ep0_max_packet, new_speed, ep0_max_packet](bool idle) {
      if (!idle || !power_on_) {
        return;
      }
      if (!ep0_.out.enabled || !ep0_.in.enabled) {
        auto* mmio = get_mmio();
        if (DEPCMD::Get(kEp0Out).ReadFrom(mmio).CMDACT() ||
            DEPCMD::Get(kEp0In).ReadFrom(mmio).CMDACT()) {
          fdf::error(
              "HandleConnectionDoneEvent: skipping fallback Ep0Start while EP0 CMDACT is set");
          return;
        }
        if (zx_status_t status = Ep0Start(); status != ZX_OK) {
          fdf::error("HandleConnectionDoneEvent: fallback Ep0Start failed: {}",
                     zx_status_get_string(status));
          return;
        }
        if (ep0_max_packet) {
          ep0_.cur_speed = new_speed;
        }
      }
      apply_ep0_max_packet();
    });
  }

  std::ostringstream buf;
  buf << "USB Connection Done (Speed: "
      << fidl::ostream::Formatted<fdescriptor::UsbSpeed>(new_speed) << ")";
  metrics_.RecordEvent(buf.str());

  if (dci_intf_.is_valid()) {
    fidl::Arena arena;
    dci_intf_.buffer(arena)->SetSpeed(new_speed).Then(
        [](fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDciInterface::SetSpeed>& result) {
          if (!result.ok()) {
            fdf::error("(framework) SetSpeed(): {}", result.FormatDescription());
          } else if (result->is_error()) {
            fdf::error("SetSpeed(): {}", zx_status_get_string(result->error_value()));
          }
        });
  }
}

void Dwc3::HandleDisconnectedEvent() {
  TRACE_DURATION("dwc3", "Dwc3::HandleDisconnectedEvent");
  fdf::info("Dwc3::HandleDisconnectedEvent");

  // Reset endpoints before SetConnected(false) so any Control() reply triggered by the disconnect
  // sees the incremented setup_generation.
  ResetEndpointsForBusTransition();

  if (dci_intf_.is_valid()) {
    fidl::Arena arena;
    dci_intf_.buffer(arena)->SetConnected(false).Then(
        [](fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDciInterface::SetConnected>&
               result) {
          if (!result.ok()) {
            fdf::error("(framework) SetConnected() (HandleDisconnect): {}",
                       result.FormatDescription());
          } else if (result->is_error()) {
            fdf::error("SetConnected(): {}", zx_status_get_string(result->error_value()));
          }
        });
  }

  connection_speed_ = fdescriptor::UsbSpeed::kUndefined;
  if (platform_extension_) {
    if (zx::result result = platform_extension_->SetConnectionSpeed(connection_speed_);
        result.is_error()) {
      fdf::warn("Failed to set connection speed on disconnect event: {}", result.status_string());
    }
  }

  // Deliberately no NotifyPhyConnectStatus(false) here: the PHY treats a disconnect report as
  // permission to remove the core's clocks, resets and power, which is only safe once
  // ApplyConnectStatusChanged(false) has quiesced the core and the DCI disconnect has drained
  // (PowerDownCore()). On platforms where the PHY drives VBUS valid, this event is merely the
  // core observing the PHY's own disconnect.
}

Dwc3::~Dwc3() {
  fdf::debug("~Dwc3()");
  irq_handler_.Cancel();
  ReleaseResources();

  // The OnUnbound() handler for each endpoint server should have already called zx_bti_unpin() for
  // each registered VMO. To guard against a crashed or stalled dispatcher, release all page
  // quarantines. The hardware is stopped and no further DMA transactions are scheduled.
  if (bti_.is_valid()) {
    zx_status_t status = bti_.release_quarantine();
    if (status != ZX_OK) {
      fdf::error("Failed to release page quarantine ({})", zx_status_get_string(status));
    }
  }

  controller_started_ = false;
}

void Dwc3::Stop(fdf::StopCompleter completer) {
  TRACE_DURATION("dwc3", "Dwc3::Stop");
  fdf::info("Dwc3::Stop called");
  stopping_ = true;
  // A DCI disconnect drain still in flight is abandoned: dropping dci_intf_ below discards its
  // SetConnected(false) callback, so the power-down it deferred happens here instead.
  disconnect_in_flight_ = false;
  dci_disconnect_drain_watchdog_.Cancel();

  // Bring the core down while the driver dispatcher and the PHY are still up. Requests are returned
  // to the function drivers here, before dispatcher shutdown unbinds their endpoint channels and
  // unpins their VMOs, and the core is reset and powered down before the PHY channels below are
  // dropped, after which the PHY may remove clocks and power.
  if (mmio_.has_value() && power_on_) {
    QuiesceCore();
    if (zx_status_t status = ResetHw();
        status != ZX_OK && (has_pinned_memory_ || HasUncertainDma())) {
      fdf::error(
          "Failed to place HW into reset during stop ({}), self-terminating in order to ensure "
          "quarantine",
          zx_status_get_string(status));
      ZX_ASSERT(false);
    }
  }
  controller_started_ = false;
  if (platform_extension_) {
    platform_extension_->Stop();
  }
  PowerDownCore();
  if (HasUncertainDma()) {
    fdf::error(
        "Endpoint DMA quiescence remains uncertain during stop, self-terminating in order to "
        "ensure quarantine");
    ZX_ASSERT(false);
  }
  FlushAllHardwareIdleCallbacks();

  dwc3_root_ = {};
  phy_ = {};
  connection_watcher_ = {};
  connection_watcher_state_ = ConnectionWatcherState::kLost;
  dci_intf_ = {};
  dci_bindings_.RemoveAll();
  policy_bindings_.RemoveAll();
  completer(zx::ok());
}

bool Dwc3::HasUncertainDma() const {
  return std::ranges::any_of(user_endpoints_,
                             [](const UserEndpoint& uep) { return uep.ep.dma_quiesce_uncertain; });
}

void Dwc3::QuiesceCore() {
  TRACE_DURATION("dwc3", "Dwc3::QuiesceCore");
  // Last step before the core stops delivering endpoint events: on a soft disconnect
  // (StopController()) usb-peripheral has already unconfigured the function drivers over the live
  // event ring, so this normally finds the endpoints idle. On a physical unplug
  // (ApplyConnectStatusChanged(false)) the link is already gone: whatever is still running is ended
  // synchronously here, before usb-peripheral is told, so that the function drivers' CancelAll /
  // DisableEndpoint calls during the DCI drain complete immediately against idle endpoints instead
  // of waiting for an event the dead link can no longer deliver.
  StopActiveTransfers();
  StopEvents();
}

void Dwc3::StopActiveTransfers() {
  TRACE_DURATION("dwc3", "Dwc3::StopActiveTransfers");
  if (power_on_) {
    auto* mmio = get_mmio();
    // Ensure USB2 PHY clocks remain active while endpoint commands execute (DWC_usb3 Guide 3.2.2).
    GUSB2PHYCFG::Get(0).ReadFrom(mmio).set_SUSPENDUSB20(0).set_ENBLSLPM(0).WriteTo(mmio);
  }
  CancelAllEndpointIdleCallbacks();
  // User endpoints first and EP0 last: per the Synopsys databook, a DEPENDXFER on another endpoint
  // is only guaranteed to complete while EP0 still has its SETUP TRB armed.
  for (UserEndpoint& uep : user_endpoints_) {
    ++uep.configure_generation;
    if (uep.server.has_value()) {
      uep.server->RemoveRequests(ZX_ERR_IO_NOT_PRESENT);
    }
    EpReset(uep.ep);
  }
  Ep0Reset();
}

void Dwc3::PowerDownCore() {
  TRACE_DURATION("dwc3", "Dwc3::PowerDownCore");
  if (!power_on_) {
    connection_lease_.reset();
    return;
  }
  bool core_powered_down = false;
  bool suspend_failed = false;
  if (platform_extension_) {
    if (zx::result result = platform_extension_->Suspend(); result.is_error()) {
      fdf::error("platform_extension_->Suspend() failed: {}", result.status_string());
      metrics_.RecordPlatformExtensionError();
      suspend_failed = true;
    } else if (platform_extension_->PowersDownCoreOnDisconnect()) {
      core_powered_down = true;
    }
  }
  power_on_ = false;
  peripheral_started_ = false;
  // Clear dma_quiesce_uncertain only when platform_extension_->Suspend() succeeded and
  // PowersDownCoreOnDisconnect() guarantees hardware power removal. If Suspend() failed or the
  // core stays powered, retain deferred pinned VMOs (bounded by
  // usb::EndpointServer::kMaxTotalPinnedBytes per endpoint) to prevent DMA use-after-unpin until
  // the next successful ResetHw() or PowerDownCore() (or BTI quarantine on
  // Stop()/ReleaseResources()).
  ep0_.out.ClearStallState();
  ep0_.in.ClearStallState();
  for (UserEndpoint& uep : user_endpoints_) {
    uep.ep.ClearStallState();
    uep.ep.stale_starts_to_end = 0;
    uep.ep.stale_cancels_to_ignore = 0;
    if (core_powered_down) {
      uep.ep.dma_quiesce_uncertain = false;
    }
    if (uep.server.has_value()) {
      uep.server->OnEndpointIdle();
      if (suspend_failed && uep.ep.dma_quiesce_uncertain && uep.server->HasDeferredUnpinVmos()) {
        fdf::warn(
            "Dwc3::PowerDownCore ep {}: platform_extension_->Suspend() failed; keeping {} bytes "
            "of deferred VMOs pinned (bounded by {} bytes/ep) to prevent DMA use-after-unpin until "
            "the next successful ResetHw() or PowerDownCore() (or BTI quarantine on "
            "Stop()/ReleaseResources())",
            uep.ep.ep_num, uep.server->GetTotalPinnedBytes(),
            usb::EndpointServer::kMaxTotalPinnedBytes);
      }
    }
  }
  FlushAllHardwareIdleCallbacks();
  metrics_.RecordEvent("Power Off / Suspend (PHY Suspended)");
  metrics_.RecordCorePowerDown();
  connection_lease_.reset();
}

void Dwc3::NotifyPhyConnectStatus(bool connected) {
  if (!phy_.is_valid()) {
    return;
  }
  phy_->ConnectStatusChanged({{.connected = connected, .wake_lease = {}}})
      .ThenExactlyOnce(
          [this,
           connected](fidl::Result<fuchsia_hardware_usb_phy::UsbPhy::ConnectStatusChanged>& res) {
            if (res.is_error() && !(res.error_value().is_framework_error() &&
                                    res.error_value().framework_error().is_dispatcher_shutdown())) {
              fdf::warn("Failed to notify PHY of connect={}: {}", connected,
                        res.error_value().FormatDescription());
              metrics_.RecordPhyRpcError();
            }
          });
}

void Dwc3::NotifyDciDisconnectedThen(fit::callback<void()> on_done) {
  TRACE_DURATION("dwc3", "Dwc3::NotifyDciDisconnectedThen");
  if (!dci_intf_.is_valid()) {
    on_done();
    return;
  }

  disconnect_in_flight_ = true;
  fidl::Arena arena;
  const zx_time_t start_time = zx_clock_get_boot();
  // Diagnostic only: usb-peripheral replies once every function driver has answered
  // SetConfigured(false), and nothing bounds that. Make a stalled drain visible rather than
  // leaving the core powered and the connection watcher disarmed in silence.
  dci_disconnect_drain_watchdog_.set_handler([this, start_time]() {
    const zx_duration_t elapsed = zx_clock_get_boot() - start_time;
    fdf::error(
        "DCI disconnect drain still in flight after {} ms: usb-peripheral has not replied to "
        "SetConnected(false), so a function driver has not finished SetConfigured(false). Until it "
        "does the core stays powered, the connection wake lease is held, the PHY is not told the "
        "core is disconnected and the connection watcher is not re-armed.",
        elapsed / ZX_MSEC(1));
    metrics_.RecordDciDisconnectStall();
    metrics_.RecordEvent("DCI disconnect drain stalled");
  });
  dci_disconnect_drain_watchdog_.PostDelayed(dispatcher(), dci_disconnect_drain_stall_delay_);
  dci_intf_.buffer(arena)->SetConnected(false).Then(
      [this, start_time, on_done = std::move(on_done)](
          fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDciInterface::SetConnected>&
              result) mutable {
        dci_disconnect_drain_watchdog_.Cancel();
        const zx_duration_t duration = zx_clock_get_boot() - start_time;
        metrics_.RecordDciDisconnectDuration(duration);
        if (duration >= dci_disconnect_drain_stall_delay_.get()) {
          fdf::warn("DCI disconnect drain completed after {} ms", duration / ZX_MSEC(1));
        }
        if (!result.ok()) {
          if (!result.is_canceled() && !result.is_dispatcher_shutdown()) {
            fdf::error("(framework) SetConnected(false): {}", result.FormatDescription());
          }
        } else if (result->is_error()) {
          fdf::error("SetConnected(false): {}", zx_status_get_string(result->error_value()));
        }
        disconnect_in_flight_ = false;
        if (stopping_) {
          return;
        }
        if (on_done) {
          on_done();
        }
      });
}

void Dwc3::ConnectToEndpoint(ConnectToEndpointRequest& request,
                             ConnectToEndpointCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::ConnectToEndpoint");
  UserEndpoint* uep{get_user_endpoint(UsbAddressToEpNum(request.ep_addr()))};
  if (uep == nullptr || !uep->server.has_value()) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }

  if (!request.ep().is_valid()) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }

  if (uep->server->IsBound() || uep->connect_pending) {
    completer.Reply(fit::as_error(ZX_ERR_ALREADY_BOUND));
    return;
  }

  uep->server->CancelAll(ZX_ERR_IO_NOT_PRESENT);
  uep->server->FlushCancelCompleters(ZX_ERR_CANCELED);
  uep->server->OnEndpointIdle();

  auto* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
  if (IsEndpointHardwareIdle(*uep)) {
    if (stopping_) {
      completer.Reply(fit::as_error(ZX_ERR_CANCELED));
      return;
    }
    if (uep->ep.dma_quiesce_uncertain) {
      completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
      return;
    }
    zx_status_t status = uep->server->TryConnect(dispatcher, std::move(request.ep()));
    completer.Reply(zx::make_result(status));
    return;
  }

  uep->connect_pending = true;
  const uint64_t connect_gen = ++uep->connect_generation;
  WaitForEndpointHardwareIdle(*uep, [this, uep, dispatcher, ep = std::move(request.ep()),
                                     connect_gen, async_completer = completer.ToAsync()] mutable {
    if (uep->connect_generation == connect_gen) {
      uep->connect_pending = false;
    }
    if (stopping_ || uep->connect_generation != connect_gen) {
      async_completer.Reply(fit::as_error(ZX_ERR_CANCELED));
      return;
    }
    if (uep->ep.dma_quiesce_uncertain) {
      async_completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
      return;
    }
    zx_status_t status = uep->server->TryConnect(dispatcher, std::move(ep));
    async_completer.Reply(zx::make_result(status));
  });
}

void Dwc3::DisconnectEndpoint(DisconnectEndpointRequest& request,
                              DisconnectEndpointCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::DisconnectEndpoint");
  if ((request.ep_address() & ~0x8Fu) != 0) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }
  UserEndpoint* const uep{get_user_endpoint(UsbAddressToEpNum(request.ep_address()))};
  if (uep == nullptr || !uep->server.has_value()) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    return;
  }

  ++uep->connect_generation;
  uep->connect_pending = false;
  uep->server->Disconnect();
  uep->server->CancelAll(ZX_ERR_IO_NOT_PRESENT);
  uep->server->FlushCancelCompleters(ZX_ERR_CANCELED);
  uep->server->OnEndpointIdle();

  if (IsEndpointHardwareIdle(*uep)) {
    if (stopping_) {
      completer.Reply(fit::as_error(ZX_ERR_CANCELED));
      return;
    }
    completer.Reply(zx::ok());
    return;
  }

  WaitForEndpointHardwareIdle(*uep, [this, async_completer = completer.ToAsync()] mutable {
    if (stopping_) {
      async_completer.Reply(fit::as_error(ZX_ERR_CANCELED));
      return;
    }
    async_completer.Reply(zx::ok());
  });
}

void Dwc3::SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::SetInterface");
  if (!request.interface().is_valid()) {
    fdf::error("Interface should be valid");
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  if (dci_intf_.is_valid()) {
    fdf::error("{}: DCI Interface already set", __func__);
    completer.Reply(zx::error(ZX_ERR_BAD_STATE));
    return;
  }

  dci_intf_.Bind(std::move(request.interface()), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  completer.Reply(zx::ok());
}

void Dwc3::StartController(StartControllerCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::StartController");
  controller_started_ = true;

  // Defer peripheral start while awaiting the initial ConnectionWatcher status (link_connected_ is
  // false) or while a disconnect drain is in flight (`is_active() == false`), and never re-enter
  // `StartPeripheralMode()` if already started. A connect that arrives later starts it through
  // `ApplyConnectStatusChanged(true)`.
  if (CanStartPeripheralMode()) {
    if (zx_status_t status = StartPeripheralModeWithRetry(); status != ZX_OK) {
      fdf::error("StartController: StartPeripheralMode failed after retry: {}",
                 zx_status_get_string(status));
      if (connection_watcher_state_ == ConnectionWatcherState::kActive) {
        FailConnect();
        completer.Reply(zx::ok());
        return;
      }
      // Without a ConnectionWatcher to drive a future power-up, keep power_on_ intact and surface
      // the failure directly to usb-peripheral.
      controller_started_ = false;
      metrics_.RecordConnectFailure();
      completer.Reply(zx::error(status));
      return;
    }
  }

  completer.Reply(zx::ok());
}

void Dwc3::StopController(StopControllerCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::StopController");
  // Device-initiated disconnect: usb-peripheral has unconfigured its functions; end anything left,
  // stop events and reset.
  QuiesceCore();
  controller_started_ = false;

  if (power_on_ && !disconnect_in_flight_) {
    zx_status_t status = ResetHw();
    if (status != ZX_OK) {
      fdf::error("Failed to reset hardware {}", zx_status_get_string(status));
      completer.Reply(zx::error(status));
      return;
    }
    zx::nanosleep(zx::deadline_after(zx::msec(50)));
  }

  SetDeviceState((power_on_ && link_connected_) ? fpolicy::DeviceState::kPowered
                                                : fpolicy::DeviceState::kNotAttached,
                 0);

  completer.Reply(zx::ok());
}

void Dwc3::ConfigureEndpoint(ConfigureEndpointRequest& request,
                             ConfigureEndpointCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::ConfigureEndpoint");
  if (!power_on_ || disconnect_in_flight_) {
    completer.Reply(zx::error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }

  const uint8_t ep_num = UsbAddressToEpNum(request.ep_descriptor().b_endpoint_address());
  UserEndpoint* const uep = get_user_endpoint(ep_num);

  if (uep == nullptr) {
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  auto ep_type = usb_ep_type(request.ep_descriptor());
  if (usb_ep_is_isoch(request.ep_descriptor())) {
    fdf::error("isochronous endpoints are not supported");
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
    return;
  }

  // EpServer::QueueRequests() and QueueNextRequest() compute request lengths modulo the max packet
  // size, so it must not be 0. USB 2.0 and 3.x cap the base wMaxPacketSize at 1024, even though the
  // 11-bit DEPCFG field would accept up to 2047. Validate before the already-configured check so an
  // invalid descriptor is never acknowledged with ZX_OK.
  const uint16_t max_packet_size = usb_ep_max_packet(request.ep_descriptor());
  if (max_packet_size == 0 || max_packet_size > kMaxPacketSizeLimit) {
    fdf::error("dwc3: endpoint {} has invalid max packet size {}", ep_num, max_packet_size);
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  if (uep->ep.enabled) {
    // Endpoint already configured, nothing to do.
    fdf::error("Endpoint({}) already configured!", uep->ep.ep_num);
    completer.Reply(zx::ok());
    return;
  }

  auto* const mmio = get_mmio();
  const uint32_t mdwidth = GHWPARAMS0::Get().ReadFrom(mmio).DWC_USB31_MDWIDTH();
  const uint32_t ram_width_bytes = 4 << mdwidth;
  uint32_t depth = 0;

  const bool is_in = usb_ep_is_in(request.ep_descriptor());
  if (is_in) {
    // IN endpoint.
    const uint8_t fifo_num = ep_num >> 1;
    const uint32_t num_in_eps = GHWPARAMS3::Get().ReadFrom(mmio).DWC_USB31_NUM_IN_EPS();
    if (fifo_num >= num_in_eps) {
      fdf::error("dwc3: endpoint {} mapped to invalid FIFO {}", ep_num, fifo_num);
      completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
      return;
    }
    depth = GTXFIFOSIZ::Get(fifo_num).ReadFrom(mmio).TXFDEP();
  } else {
    // OUT endpoint.
    depth = GRXFIFOSIZ::Get(0).ReadFrom(mmio).RXFDEP();
  }

  const uint64_t fifo_size = static_cast<uint64_t>(depth) * ram_width_bytes;
  if (max_packet_size > fifo_size) {
    fdf::error("dwc3: endpoint {} max packet size {} exceeds {} FIFO size {}", ep_num,
               max_packet_size, is_in ? "TX" : "RX", fifo_size);
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  if (uep->server.has_value() && (!uep->server->active_reqs.empty() || !IsEndpointIdle(*uep))) {
    uep->server->CancelAll(ZX_ERR_CANCELED);
  }

  const uint8_t b_interval = request.ep_descriptor().b_interval();
  const uint8_t b_endpoint_address = request.ep_descriptor().b_endpoint_address();
  const uint64_t config_gen = ++uep->configure_generation;
  WaitForEndpointIdle(*uep, [this, uep, ep_type, max_packet_size, b_interval, b_endpoint_address,
                             config_gen, async_completer = completer.ToAsync()](bool idle) mutable {
    if (!idle || !power_on_ || disconnect_in_flight_ || uep->configure_generation != config_gen) {
      async_completer.Reply(zx::error(ZX_ERR_IO_NOT_PRESENT));
      return;
    }
    if (uep->ep.enabled) {
      fdf::error("Endpoint({}) already configured!", uep->ep.ep_num);
      async_completer.Reply(zx::ok());
      return;
    }

    // TODO(https://fxbug.dev/527137302): On non-coherent platforms, when queuing many TRBs we need
    // to use uncached memory because we don't currently have a way to align TRB flushes to cache
    // line sizes. On hardware IO-coherent platforms, all TRB rings must be mapped cached so CPU
    // and controller DMA share matching cacheable memory attributes.
    const DmaCacheMode cache_mode =
        io_coherent_dma_ ? DmaCacheMode::kCachedCoherent
                         : (AllowEnqueueManyTRBs(ep_type) ? DmaCacheMode::kUncached
                                                          : DmaCacheMode::kCachedNonCoherent);
    if (zx::result result = uep->fifo.Init(bti_, cache_mode); result.is_error()) {
      fdf::error("fifo init failed {}", result);
      async_completer.Reply(result.take_error());
      return;
    }
    uep->ep.queued_trbs = 0;

    uep->ep.max_packet_size = max_packet_size;
    uep->ep.type = ep_type;
    uep->ep.interval = b_interval;
    uep->ep.usb_endpoint_address = b_endpoint_address;
    uep->ep.ClearStallState();
    uep->ep.got_not_ready = false;
    // TODO(voydanoff) USB3 support

    if (zx_status_t status = EpSetConfig(uep->ep, true); status != ZX_OK) {
      fdf::error("ConfigureEndpoint ep {} EpSetConfig failed: {}", uep->ep.ep_num,
                 zx_status_get_string(status));
      async_completer.Reply(zx::error(status));
      return;
    }
    UserEpQueueNext(*uep);

    async_completer.Reply(zx::ok());
  });
}

void Dwc3::DisableEndpoint(DisableEndpointRequest& request,
                           DisableEndpointCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::DisableEndpoint");
  const uint8_t ep_num = UsbAddressToEpNum(request.ep_address());
  UserEndpoint* const uep = get_user_endpoint(ep_num);

  if (uep == nullptr) {
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  ++uep->configure_generation;
  uep->server->CancelAll(ZX_ERR_IO_NOT_PRESENT);
  uep->ep.got_not_ready = false;
  if (!power_on_) {
    uep->ep.enabled = false;
    uep->ep.ClearStallState();
    completer.Reply(zx::error(ZX_ERR_IO_NOT_PRESENT));
    return;
  }

  if (!disconnect_in_flight_) {
    EpSetConfig(uep->ep, false);
  } else {
    uep->ep.enabled = false;
    uep->ep.ClearStallState();
  }

  if (IsEndpointHardwareIdle(*uep)) {
    uep->ep.ClearStallState();
    completer.Reply(zx::ok());
    return;
  }

  WaitForEndpointHardwareIdle(
      *uep, [async_completer = completer.ToAsync()] mutable { async_completer.Reply(zx::ok()); });
}

zx::result<Dwc3::UserEndpoint*> Dwc3::ValidateEnabledUserEndpoint(uint8_t ep_address) {
  if (!power_on_ || disconnect_in_flight_) {
    return zx::error(ZX_ERR_IO_NOT_PRESENT);
  }

  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  UserEndpoint* const uep = get_user_endpoint(ep_num);

  if (uep == nullptr) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  if (!uep->ep.enabled) {
    return zx::error(ZX_ERR_BAD_STATE);
  }

  return zx::ok(uep);
}

zx_status_t Dwc3::ApplyEndpointStall(Endpoint& ep, bool stall) {
  if (stall) {
    if (!ep.stalled) {
      if (zx_status_t status = CmdEpSetStall(ep); status != ZX_OK) {
        return status;
      }
    }
  } else {
    if (zx_status_t status = CmdEpClearStall(ep); status != ZX_OK) {
      return status;
    }
  }
  if (stall) {
    ep.stalled = true;
    ep.deferred_clear_pend_in = false;
  } else {
    ep.ClearStallState();
  }
  return ZX_OK;
}

void Dwc3::EndpointSetStall(EndpointSetStallRequest& request,
                            EndpointSetStallCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::EndpointSetStall");
  zx::result<UserEndpoint*> uep_res = ValidateEnabledUserEndpoint(request.ep_address());
  if (uep_res.is_error()) {
    completer.Reply(zx::error(uep_res.error_value()));
    return;
  }
  UserEndpoint* const uep = *uep_res;

  // Per the Synopsys DWC3 Databook and the UsbDci contract, DEPSSTALL takes effect
  // immediately without ending active transfers: in-flight TRBs remain held while stalled and new
  // QueueRequests calls park in queued_reqs until EndpointClearStall. UsbDci does not distinguish
  // host SET_FEATURE(ENDPOINT_HALT) from function-initiated UsbFunction::EndpointSetStall, so busy
  // endpoints are stalled immediately for both; function drivers that must flush in-flight
  // transfers before halting wait for completion before calling EndpointSetStall. Snapshot the
  // current queued_reqs watermark so pre-halt requests still sitting in queued_reqs (e.g., before
  // first XferNotReady, on single-transfer/Interrupt endpoints, during kStartingOngoing, or when
  // the TRB FIFO is full) are moved to halted_reqs and aborted on EndpointClearStall, while
  // requests queued after EndpointSetStall stay parked. Only wait when a transfer end (DEPENDXFER)
  // or stale-start drain is already in flight on this endpoint (such as a pipelined
  // EndpointClearStall -> EndpointSetStall) so DEPSSTALL runs in issue order after the prior
  // operation finishes.
  const uint64_t halt_seq = uep->server.has_value() ? uep->server->next_queued_seq : 0;
  auto finish_set_stall = [this, uep, halt_seq]() -> zx_status_t {
    const bool was_stalled = uep->ep.stalled;
    if (zx_status_t status = ApplyEndpointStall(uep->ep, /*stall=*/true); status != ZX_OK) {
      return status;
    }
    if (!was_stalled && uep->server.has_value()) {
      uep->server->HoldPreHaltRequests(halt_seq);
    }
    return ZX_OK;
  };
  const bool cancel_or_drain_in_flight =
      !IsEndpointIdle(*uep) && (uep->ep.transfer_state == Endpoint::TransferState::kCanceling ||
                                uep->ep.transfer_state == Endpoint::TransferState::kPendingCancel ||
                                uep->ep.stale_starts_to_end > 0);
  if (cancel_or_drain_in_flight) {
    const uint64_t config_gen = uep->configure_generation;
    WaitForEndpointIdle(*uep, [this, uep, config_gen, finish_set_stall,
                               async_completer = completer.ToAsync()](bool idle) mutable {
      if (!idle || !power_on_ || disconnect_in_flight_ || uep->configure_generation != config_gen) {
        async_completer.Reply(zx::error(ZX_ERR_IO_NOT_PRESENT));
        return;
      }
      // Setting ep.stalled = true inside NotifyEndpointIdle() guarantees UserEpQueueNext() will
      // not start a new transfer once all on_idle_callbacks complete.
      async_completer.Reply(zx::make_result(finish_set_stall()));
    });
    return;
  }

  completer.Reply(zx::make_result(finish_set_stall()));
}

void Dwc3::EndpointClearStall(EndpointClearStallRequest& request,
                              EndpointClearStallCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::EndpointClearStall");
  zx::result<UserEndpoint*> uep_res = ValidateEnabledUserEndpoint(request.ep_address());
  if (uep_res.is_error()) {
    completer.Reply(zx::error(uep_res.error_value()));
    return;
  }
  UserEndpoint* const uep = *uep_res;

  // Per USB 2.0 §9.4.5 and the Synopsys DWC3 Databook, always issue DEPCSTALL (even when
  // !ep.stalled) to reset the hardware data toggle / sequence number to 0. If a transfer is active
  // or starting on the endpoint, end only the active hardware transfer (completing active_reqs
  // with ZX_ERR_IO_REFUSED while preserving requests parked in queued_reqs) and wait for
  // DEPENDXFER to finish before issuing DEPCSTALL and completing any held pre-halt queued
  // requests (halted_reqs).
  auto finish_clear_stall = [this, uep]() -> zx_status_t {
    if (uep->ep.dma_quiesce_uncertain) {
      fdf::warn(
          "Dwc3::EndpointClearStall ep {}: skipping DEPCSTALL because DMA quiescence is uncertain",
          uep->ep.ep_num);
      return ZX_ERR_IO;
    }
    if (zx_status_t status = ApplyEndpointStall(uep->ep, /*stall=*/false); status != ZX_OK) {
      return status;
    }
    if (uep->server.has_value()) {
      uep->server->AbortPreHaltRequests(ZX_ERR_IO_REFUSED);
    }
    return ZX_OK;
  };
  if (!IsEndpointIdle(*uep)) {
    if (uep->server.has_value()) {
      uep->server->CancelActive(ZX_ERR_IO_REFUSED);
    }
    const uint64_t config_gen = uep->configure_generation;
    WaitForEndpointIdle(*uep, [this, uep, config_gen, finish_clear_stall,
                               async_completer = completer.ToAsync()](bool idle) mutable {
      if (!idle || !power_on_ || disconnect_in_flight_ || uep->configure_generation != config_gen) {
        async_completer.Reply(zx::error(ZX_ERR_IO_NOT_PRESENT));
        return;
      }
      // FinishCancelledTransfer / HandleEpTransferCompleteEvent / HandleEpTransferStartedEvent
      // invokes UserEpQueueNext() after all NotifyEndpointIdle() callbacks complete so subsequent
      // callbacks (such as a pipelined EndpointSetStall) still observe kIdle.
      async_completer.Reply(zx::make_result(finish_clear_stall()));
    });
    return;
  }

  const zx_status_t status = finish_clear_stall();
  if (status == ZX_OK) {
    UserEpQueueNext(*uep);
  }
  completer.Reply(zx::make_result(status));
}

void Dwc3::CancelAll(CancelAllRequest& request, CancelAllCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::CancelAll");
  const uint8_t ep_num = UsbAddressToEpNum(request.ep_address());
  UserEndpoint* const uep = get_user_endpoint(ep_num);

  if (uep == nullptr) {
    completer.Reply(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  if (uep->server.has_value()) {
    uep->server->CancelAll(ZX_ERR_IO_REFUSED);
  }
  if (IsEndpointIdle(*uep)) {
    completer.Reply(zx::ok());
    return;
  }

  WaitForEndpointIdle(*uep, [async_completer = completer.ToAsync()](bool idle) mutable {
    if (!idle) {
      async_completer.Reply(zx::error(ZX_ERR_IO_NOT_PRESENT));
      return;
    }
    async_completer.Reply(zx::ok());
  });
}

void Dwc3::EpServer::GetInfo(GetInfoCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::EpServer::GetInfo");
  auto info{fendpoint::EndpointInfo::WithControl(fendpoint::ControlEndpointInfo{})};

  switch (uep_->ep.type) {
    case fdescriptor::EndpointType::kControl:
      // Set up above.
      break;
    case fdescriptor::EndpointType::kIsochronous: {
      fendpoint::IsochronousEndpointInfo isoc;
      isoc.lead_time(1);
      isoc.supports_scatter_gather(false);
      info.isochronous(std::move(isoc));
      break;
    }
    case fdescriptor::EndpointType::kBulk:
      info.bulk(fendpoint::BulkEndpointInfo().supports_scatter_gather(true));
      break;
    case fdescriptor::EndpointType::kInterrupt:
      info.interrupt(fendpoint::InterruptEndpointInfo().supports_scatter_gather(true));
      break;
    default:
      // In theory, this should never happen unless a new EP type is added to the spec.
      fdf::error("unknown usb endpoint type: 0x{:x}", static_cast<uint8_t>(uep_->ep.type));
      completer.Reply(zx::error(ZX_ERR_BAD_STATE));
  }

  completer.Reply(zx::ok(std::move(info)));
}

void Dwc3::EpServer::QueueRequests(QueueRequestsRequest& request,
                                   QueueRequestsCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::EpServer::QueueRequests");
  if (!uep_->ep.enabled || !dwc3_->power_on()) {
    // If the device is powered on, the rejection must be due to the endpoint being disabled.
    if (dwc3_->power_on()) {
      fdf::debug(
          "Dwc3: ep({}) QueueRequests rejected: endpoint disabled (expected during teardown or stack reset)",
          uep_->ep.ep_num);
    } else {
      fdf::debug("Dwc3: ep({}) QueueRequests rejected: power off", uep_->ep.ep_num);
    }
    for (auto& req : request.req()) {
      RequestComplete(ZX_ERR_IO_NOT_PRESENT, 0, usb::FidlRequest{std::move(req)},
                      /*send_now=*/false);
    }
    SendCompletions();
    return;
  }

  bool rejected = false;
  for (auto& req : request.req()) {
    usb::FidlRequest freq{std::move(req)};

    if (uep_->ep.IsOutput()) {
      // Dig the total length out of the request data blocks.
      size_t length = 0;
      bool length_overflow = false;
      if (freq->data().has_value()) {
        for (const auto& region : *freq->data()) {
          if (add_overflow(length, region.size().value_or(0), &length)) {
            length_overflow = true;
            break;
          }
        }
      }

      if (length_overflow) {
        fdf::error("Dwc3: ep({}) OUT transfer length overflow", uep_->ep.ep_num);
        RequestComplete(ZX_ERR_INVALID_ARGS, 0, std::move(freq), /*send_now=*/false);
        rejected = true;
        continue;
      }

      if (length == 0 || (length % uep_->ep.max_packet_size) != 0) {
        fdf::error("Dwc3: OUT transfers must be multiple of max packet size (len {} mps {})",
                   length, uep_->ep.max_packet_size);
        RequestComplete(ZX_ERR_INVALID_ARGS, 0, std::move(freq), /*send_now=*/false);
        rejected = true;
        continue;
      }
    }

    queued_reqs.push(QueuedRequest{.request = std::move(freq), .seq = next_queued_seq++});
  }

  if (rejected) {
    SendCompletions();
  }

  dwc3_->UserEpQueueNext(*uep_);
}

void Dwc3::EpServer::CancelAll(CancelAllCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "Dwc3::EpServer::CancelAll");
  CancelAll(ZX_ERR_CANCELED);
  if (!dwc3_->is_active() ||
      (uep_->ep.transfer_state == Endpoint::TransferState::kIdle && active_reqs.empty())) {
    completer.Reply(zx::ok());
  } else {
    cancel_completers.push_back(completer.ToAsync());
  }
}

void Dwc3::EpReset(Endpoint& ep) {
  TRACE_DURATION("dwc3", "Dwc3::EpReset", "ep_num", ep.ep_num);
  if (power_on_) {
    EpSetConfig(ep, false);
    if (ep.ep_num <= kEp0In || disconnect_in_flight_ || !ep.HasTransferDrainInFlight()) {
      ep.ClearStallState();
    }
  } else {
    ep.ClearStallState();
  }
  ep.enabled = false;
  ep.got_not_ready = false;
}

void Dwc3::UserEpReset(UserEndpoint& uep) {
  TRACE_DURATION("dwc3", "Dwc3::UserEpReset", "ep_num", uep.ep.ep_num);
  ++uep.configure_generation;
  if (uep.server.has_value()) {
    uep.server->CancelAll(ZX_ERR_IO_NOT_PRESENT);
  }
  EpReset(uep.ep);
}

void Dwc3::Ep0Reset() {
  TRACE_DURATION("dwc3", "Dwc3::Ep0Reset");
  ep0_.setup_generation++;
  ep0_.control_in_flight = false;
  Ep0CancelTransfers();
  EpReset(ep0_.out);
  EpReset(ep0_.in);
  ep0_.cur_setup = {};
  ep0_.cur_speed = fdescriptor::wire::UsbSpeed::kUndefined;
  ep0_.test_mode = 0;
  ep0_.state = Ep0::State::None;
}

void Dwc3::Ep0ResetToSetup() {
  TRACE_DURATION("dwc3", "Dwc3::Ep0ResetToSetup");
  if (!power_on_) {
    Ep0Reset();
    return;
  }

  ep0_.setup_generation++;
  ep0_.control_in_flight = false;
  ep0_.cur_setup = {};
  ep0_.cur_speed = fdescriptor::wire::UsbSpeed::kUndefined;
  ep0_.test_mode = 0;
  // DWC3 hardware clears control endpoint stalls automatically on bus reset / next SETUP.
  ep0_.out.ClearStallState();
  ep0_.in.ClearStallState();
  ep0_.out.got_not_ready = false;
  ep0_.in.got_not_ready = false;

  if (!ep0_.out.enabled || !ep0_.in.enabled) {
    if (zx_status_t status = Ep0Start(); status != ZX_OK) {
      fdf::error("Ep0ResetToSetup: fallback Ep0Start failed: {}", zx_status_get_string(status));
    }
    return;
  }

  // If EP0 is already armed in Setup phase with no stale starts pending, preserve the live SETUP
  // TRB without issuing DEPENDXFER or disabling DALEPENA[1:0].
  if (ep0_.state == Ep0::State::Setup &&
      (ep0_.out.transfer_state == Endpoint::TransferState::kActiveSingle ||
       ep0_.out.transfer_state == Endpoint::TransferState::kStartingSingle) &&
      ep0_.in.transfer_state == Endpoint::TransferState::kIdle &&
      ep0_.out.stale_starts_to_end == 0 && ep0_.in.stale_starts_to_end == 0) {
    return;
  }

  // Mid-transfer (Data/Status/WaitFidl/etc.) or idle: cancel any active EP0 transfer without
  // disabling DALEPENA[1:0] and immediately re-arm the SETUP TRB (or defer via stale_starts_to_end
  // if a prior DEPSTRTXFER completion is still in flight).
  if (zx_status_t status = Ep0QueueSetup(); status != ZX_OK) {
    fdf::error("Ep0ResetToSetup: Ep0QueueSetup failed: {}", zx_status_get_string(status));
  }
}

bool Dwc3::IsEndpointIdle(const UserEndpoint& uep) const {
  return !power_on_ || !controller_started_ ||
         (uep.ep.transfer_state == Endpoint::TransferState::kIdle &&
          uep.ep.stale_starts_to_end == 0);
}

bool Dwc3::IsEndpointHardwareIdle(const UserEndpoint& uep) const {
  return !power_on_ || !controller_started_ ||
         (uep.ep.transfer_state == Endpoint::TransferState::kIdle &&
          uep.ep.stale_starts_to_end == 0 && uep.ep.stale_cancels_to_ignore == 0);
}

void Dwc3::WaitForEndpointIdle(UserEndpoint& uep, fit::callback<void(bool)> callback) {
  if (IsEndpointIdle(uep)) {
    callback(true);
    return;
  }
  uep.on_idle_callbacks.push_back(std::move(callback));
}

void Dwc3::WaitForEndpointHardwareIdle(UserEndpoint& uep, fit::callback<void()> callback) {
  if (IsEndpointHardwareIdle(uep)) {
    callback();
    return;
  }
  uep.on_hardware_idle_callbacks.push_back(std::move(callback));
}

void Dwc3::WaitForAllUserEndpointsIdle(fit::callback<void(bool)> callback) {
  struct Barrier {
    explicit Barrier(fit::callback<void(bool)> cb) : callback(std::move(cb)) {}
    void CompleteOne(bool idle) {
      if (!idle) {
        aborted = true;
      }
      if (--pending == 0 && callback) {
        callback(!aborted);
      }
    }
    fit::callback<void(bool)> callback;
    size_t pending = 1;
    bool aborted = false;
  };
  auto barrier = std::make_shared<Barrier>(std::move(callback));
  for (UserEndpoint& uep : user_endpoints_) {
    if (!IsEndpointIdle(uep)) {
      ++barrier->pending;
      WaitForEndpointIdle(uep, [barrier](bool idle) { barrier->CompleteOne(idle); });
    }
  }
  barrier->CompleteOne(true);
}

void Dwc3::NotifyEndpointIdle(UserEndpoint& uep) {
  if (!IsEndpointIdle(uep)) {
    return;
  }
  if (uep.server.has_value()) {
    uep.server->OnEndpointIdle();
  }
  if (IsEndpointHardwareIdle(uep) && !uep.on_hardware_idle_callbacks.empty()) {
    auto hw_callbacks = std::move(uep.on_hardware_idle_callbacks);
    for (auto& cb : hw_callbacks) {
      cb();
    }
  }
  if (!uep.on_idle_callbacks.empty()) {
    auto callbacks = std::move(uep.on_idle_callbacks);
    for (auto& cb : callbacks) {
      cb(true);
    }
  }
}

void Dwc3::CancelAllEndpointIdleCallbacks() {
  for (UserEndpoint& uep : user_endpoints_) {
    if (!uep.on_idle_callbacks.empty()) {
      auto callbacks = std::move(uep.on_idle_callbacks);
      for (auto& cb : callbacks) {
        cb(false);
      }
    }
  }
}

void Dwc3::FlushAllHardwareIdleCallbacks() {
  for (UserEndpoint& uep : user_endpoints_) {
    if (!uep.on_hardware_idle_callbacks.empty()) {
      auto callbacks = std::move(uep.on_hardware_idle_callbacks);
      for (auto& cb : callbacks) {
        cb();
      }
    }
  }
}

void Dwc3::ResetUserEndpoints() {
  TRACE_DURATION("dwc3", "Dwc3::ResetUserEndpoints");
  CancelAllEndpointIdleCallbacks();
  for (UserEndpoint& uep : user_endpoints_) {
    UserEpReset(uep);
  }
}

void Dwc3::ResetEndpoints() {
  TRACE_DURATION("dwc3", "Dwc3::ResetEndpoints");
  ResetUserEndpoints();
  Ep0Reset();
}

void Dwc3::ResetEndpointsForBusTransition() {
  TRACE_DURATION("dwc3", "Dwc3::ResetEndpointsForBusTransition");
  // Per Synopsys DWC_usb31 Databook §8.1.2 and §4.1.2 Table 4-2, keep EP0 enabled and ensure a
  // SETUP TRB is armed BEFORE ending user endpoint transfers so incoming SETUP packets cannot
  // block user-EP DEPENDXFER commands or find EP0 unarmed while DCTL.RUN_STOP == 1. If EP0 is
  // unexpectedly disabled, reset EP0 software state synchronously (matching ResetEndpoints()) and
  // defer only Ep0Start() (DEPSTARTCFG(0)) until all user endpoints are idle so a subsequent
  // HandleConnectionDoneEvent() cannot have its ep0_.cur_speed clobbered.
  if (!power_on_) {
    ResetEndpoints();
    return;
  }
  if (ep0_.out.enabled && ep0_.in.enabled) {
    Ep0ResetToSetup();
    ResetUserEndpoints();
  } else {
    ResetUserEndpoints();
    Ep0Reset();
    WaitForAllUserEndpointsIdle([this](bool idle) {
      if (idle && power_on_ && (!ep0_.out.enabled || !ep0_.in.enabled)) {
        if (zx_status_t status = Ep0Start(); status != ZX_OK) {
          fdf::error("ResetEndpointsForBusTransition: Ep0Start failed: {}",
                     zx_status_get_string(status));
        }
      }
    });
  }
}

void Dwc3::RearmConnectionWatcher(zx::eventpair setup_wake_lease) {
  TRACE_DURATION("dwc3", "WatchConnectStatusChanged");
  if (!connection_watcher_.is_valid() ||
      connection_watcher_state_ == ConnectionWatcherState::kLost) {
    return;
  }
  connection_watcher_->WatchConnectStatusChanged({std::move(setup_wake_lease)})
      .Then(fit::bind_member<&Dwc3::OnConnectStatusChanged>(this));
}

void Dwc3::OnConnectStatusChanged(
    fidl::Result<fuchsia_hardware_usb_phy::ConnectionWatcher::WatchConnectStatusChanged>& result) {
  TRACE_DURATION("dwc3", "Dwc3::OnConnectStatusChanged");

  if (result.is_error()) {
    if (result.error_value().is_framework_error()) {
      const auto& err = result.error_value().framework_error();
      const bool shutting_down = stopping_ || err.is_dispatcher_shutdown() || err.is_canceled();
      if (!shutting_down) {
        fdf::warn("WatchConnectStatusChanged failed: {}", err.FormatDescription());
      }
      const bool was_probing = connection_watcher_state_ == ConnectionWatcherState::kProbing;
      connection_watcher_ = {};
      if (!shutting_down && was_probing) {
        // Initial probe failed before any reply (for example, ConnectionWatcherService is not
        // implemented); fall back to unwatched peripheral startup.
        connection_watcher_state_ = ConnectionWatcherState::kAbsent;
        if (CanStartPeripheralMode()) {
          if (zx_status_t status = StartPeripheralModeWithRetry(); status != ZX_OK) {
            fdf::error("OnConnectStatusChanged: StartPeripheralMode failed after retry: {}",
                       zx_status_get_string(status));
            controller_started_ = false;
            metrics_.RecordConnectFailure();
          }
        }
      } else {
        // Once a PHY watcher has replied (or during shutdown), losing the channel must not fall
        // back to unwatched StartPeripheralMode() against a potentially unpowered core.
        connection_watcher_state_ = ConnectionWatcherState::kLost;
      }
      return;
    }
    const zx_status_t status = result.error_value().domain_error();
    if (status == ZX_ERR_CANCELED) {
      fdf::info("WatchConnectStatusChanged canceled by PHY; stopping watcher");
      connection_watcher_state_ = ConnectionWatcherState::kLost;
      connection_watcher_ = {};
      return;
    }
    fdf::error("WatchConnectStatusChanged returned {}", zx_status_get_string(status));
    if (connection_watcher_state_ == ConnectionWatcherState::kProbing) {
      connection_watcher_state_ = ConnectionWatcherState::kActive;
    }
    // Best-effort error recovery for transient domain errors.
    RearmConnectionWatcher(AcquireWakeLease());
    return;
  }

  if (connection_watcher_state_ == ConnectionWatcherState::kProbing) {
    connection_watcher_state_ = ConnectionWatcherState::kActive;
  }

  // TODO: b/550476536 to revert this workaround
  // Workaround: max77779 PMIC does not yet provide wake lease via USB PHY driver on connection
  // This hack comments the assert message to bypass the same.
  // ZX_DEBUG_ASSERT_MSG(!config_->enable_suspend() || result->wake_lease().is_valid(),
  //                    "USB phy driver did not provide a wake lease");
  zx::eventpair wake_lease = std::move(result->wake_lease());
  const bool connected = result->connected();
  // TODO: b/550476536 to revert this workaround
  // Workaround: max77779 PMIC does not yet provide wake lease via USB PHY driver on connection
  // This hack forces Dwc3 to generate its own lease to prevent suspends while plugged in.
  if (connected && !wake_lease.is_valid()) {
    wake_lease = AcquireWakeLease();
  }

  if (connected && wake_lease.is_valid()) {
    zx_status_t status = wake_lease.duplicate(ZX_RIGHT_SAME_RIGHTS, &connection_lease_);
    if (status != ZX_OK) {
      fdf::error("Failed to duplicate wake lease: {}", zx_status_get_string(status));
    }
  }

  // Re-arm the hanging get only once this status has been fully applied. For a disconnect that is
  // after the DCI disconnect has drained and the core has been powered down, so the PHY can take
  // the next WatchConnectStatusChanged call as the point from which DWC3 no longer touches the
  // core (and may remove its clocks, resets and power). `wake_lease` keeps the system awake until
  // then; it is handed back to the PHY as the setup lease of the next call.
  ApplyConnectStatusChanged(connected, [this, wake_lease = std::move(wake_lease)]() mutable {
    RearmConnectionWatcher(std::move(wake_lease));
  });
}

void Dwc3::ApplyConnectStatusChanged(bool connected, fit::callback<void()> on_done) {
  TRACE_DURATION("dwc3", "Dwc3::ApplyConnectStatusChanged");
  // Statuses are applied one at a time (see OnConnectStatusChanged()), so a disconnect drain can
  // never still be in flight when the next status arrives.
  ZX_DEBUG_ASSERT(!disconnect_in_flight_);
  link_connected_ = connected;

  if (connected) {
    fdf::debug("ApplyConnectStatusChanged: now connected");

    if (platform_extension_) {
      if (zx::result result = platform_extension_->Resume(); result.is_error()) {
        metrics_.RecordPlatformExtensionError();
        metrics_.RecordConnectFailure();
        link_connected_ = false;
        PowerDownCore();
        NotifyPhyConnectStatus(false);
        if (on_done) {
          on_done();
        }
        return;
      }
      if (zx::result result = platform_extension_->SetConnectionSpeed(fdescriptor::UsbSpeed::kHigh);
          result.is_error()) {
        fdf::warn("Failed to set provisional speed on connect: {}", result.status_string());
        metrics_.RecordPlatformExtensionError();
      }
    }
    // Unless an external reset controller power-cycled the core on disconnect, the core (and its
    // register state) survived the disconnect and needs a software reset before restarting.
    const bool core_stayed_powered =
        !power_on_ && (!platform_extension_ || !platform_extension_->PowersDownCoreOnDisconnect());
    if (core_stayed_powered) {
      if (zx_status_t status = ResetHw(); status != ZX_OK) {
        fdf::error("Failed to reset hardware on connect: {}", zx_status_get_string(status));
        FailConnect();
        if (on_done) {
          on_done();
        }
        return;
      }
    }
    power_on_ = true;
    metrics_.RecordEvent("Power On / Resume (PHY Resumed)");
    metrics_.RecordCorePowerUp();

    SetDeviceState(fpolicy::DeviceState::kPowered);

    if (CanStartPeripheralMode()) {
      if (zx_status_t status = StartPeripheralModeWithRetry(); status != ZX_OK) {
        fdf::error("ApplyConnectStatusChanged: StartPeripheralMode failed after retry: {}",
                   zx_status_get_string(status));
        FailConnect();
        if (on_done) {
          on_done();
        }
        return;
      }
    }

    if (dci_intf_.is_valid()) {
      fidl::Arena arena;
      dci_intf_.buffer(arena)->SetConnected(true).Then(
          [](fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDciInterface::SetConnected>&
                 result) {
            if (!result.ok()) {
              fdf::error("(framework) SetConnected(true): {}", result.FormatDescription());
            } else if (result->is_error()) {
              fdf::error("SetConnected(true): {}", zx_status_get_string(result->error_value()));
            }
          });
    }
    NotifyPhyConnectStatus(true);
    if (on_done) {
      on_done();
    }
    return;
  }

  fdf::debug("ApplyConnectStatusChanged: now disconnected");
  if (!power_on_) {
    connection_speed_ = fdescriptor::UsbSpeed::kUndefined;
    SetDeviceState(fpolicy::DeviceState::kNotAttached, 0);
    NotifyPhyConnectStatus(false);
    if (on_done) {
      on_done();
    }
    return;
  }
  QuiesceCore();

  if (!platform_extension_ || !platform_extension_->PowersDownCoreOnDisconnect()) {
    // For platforms that do not power down the core via external reset controller,
    // perform a software core reset on disconnect while still powered to safely halt
    // active DMA transfers and deassert level-triggered interrupts.
    if (zx_status_t status = ResetHw(); status != ZX_OK) {
      fdf::warn("Failed to reset hardware on disconnect: {}", zx_status_get_string(status));
    }
    // As defensive cleanup, ensure event queue is stopped and masked even if
    // ResetHw() hit an error or timeout before masking GEVNTSIZ.
    StopEvents();
  }

  connection_speed_ = fdescriptor::UsbSpeed::kUndefined;
  if (platform_extension_) {
    if (zx::result result = platform_extension_->SetConnectionSpeed(connection_speed_);
        result.is_error()) {
      fdf::warn("Failed to set connection speed on disconnect: {}", result.status_string());
      metrics_.RecordPlatformExtensionError();
    }
  }

  SetDeviceState(fpolicy::DeviceState::kNotAttached, 0);

  // Keep the core powered until usb-peripheral has unconfigured the function drivers: their
  // DisableEndpoint calls would otherwise fail with ZX_ERR_IO_NOT_PRESENT against a powered-down
  // core. Once SetConnected(false) finishes, PowerDownCore() powers off the core and releases the
  // connection lease; only then is the PHY told the core is disconnected and (via on_done) the
  // hanging get re-armed, so neither signal can reach the PHY while the core is still in use.
  NotifyDciDisconnectedThen([this, on_done = std::move(on_done)]() mutable {
    PowerDownCore();
    NotifyPhyConnectStatus(false);
    if (on_done) {
      on_done();
    }
  });
}

void Dwc3::WatchDeviceState(WatchDeviceStateCompleter::Sync& completer) {
  TRACE_DURATION("dwc3", "{}", __func__);

  if (has_new_device_state_) {
    // If new state is ready, reply immediately.
    fdf::info("{} New state is available. Replying with {}", __func__, device_state_);
    completer.Reply(
        zx::ok(fpolicy::DeviceStateUpdate{{.state = device_state_, .address = assigned_address_}}));
    has_new_device_state_ = false;
  } else {
    // Otherwise, "hang" the get.
    pending_completers_.push_back(completer.ToAsync());
  }
}

void Dwc3::SetDeviceState(fpolicy::DeviceState state) { SetDeviceState(state, assigned_address_); }

void Dwc3::SetDeviceState(fpolicy::DeviceState state, uint8_t address) {
  TRACE_DURATION("dwc3", "{}", __func__);

  if (state != fpolicy::DeviceState::kSuspended) {
    pre_suspend_state_ = state;
  }
  device_state_ = state;
  assigned_address_ = address;

  fdf::info("{}({}, {})", __func__, state, address);

  // Provide the state to the USB Policy Manager
  // Check if there is a hanging client waiting
  if (pending_completers_.size() > 0) {
    for (auto& completer : pending_completers_) {
      fdf::info("{} have a pending completer - sending {}", __func__, state);
      completer.Reply(zx::ok(fpolicy::DeviceStateUpdate{{.state = state, .address = address}}));
    }
    pending_completers_.clear();
    has_new_device_state_ = false;
  } else {
    fdf::info("{} no pending completer", __func__);
    has_new_device_state_ = true;
  }
}

void Dwc3::InitHardwareInfo() {
  auto* mmio = get_mmio();

  std::vector<fuchsia_hardware_usb_dci::EndpointInfo> endpoints;
  endpoints.reserve(num_in_eps_ + num_out_eps_ - 2);

  uint32_t mdwidth = GHWPARAMS0::Get().ReadFrom(mmio).DWC_USB31_MDWIDTH();
  uint32_t ram_width_bytes = 4 << mdwidth;

  // IN endpoints.
  // EP0 IN is not a user endpoint, so we start from 1.
  // TX FIFO i is used for EP i IN.
  for (uint32_t i = 1; i < num_in_eps_; i++) {
    fuchsia_hardware_usb_dci::EndpointInfo ep_info;
    ep_info.ep_address(static_cast<uint8_t>(0x80 | i));

    // Read FIFO size from register.
    uint32_t depth = GTXFIFOSIZ::Get(i).ReadFrom(mmio).TXFDEP();
    uint32_t max_ps = depth * ram_width_bytes;
    if (max_ps > UINT16_MAX) {
      max_ps = UINT16_MAX;
    }

    fuchsia_hardware_usb_dci::SupportedEndpointInfo bulk_info;
    bulk_info.endpoint_type(fuchsia_hardware_usb_descriptor::EndpointType::kBulk);
    bulk_info.max_packet_size_limit(static_cast<uint16_t>(max_ps));

    fuchsia_hardware_usb_dci::SupportedEndpointInfo intr_info;
    intr_info.endpoint_type(fuchsia_hardware_usb_descriptor::EndpointType::kInterrupt);
    intr_info.max_packet_size_limit(static_cast<uint16_t>(max_ps));

    ep_info.supported_types(std::vector<fuchsia_hardware_usb_dci::SupportedEndpointInfo>{
        std::move(bulk_info),
        std::move(intr_info),
    });
    endpoints.push_back(std::move(ep_info));
  }

  // OUT endpoints.
  // EP0 OUT is not a user endpoint, so we start from 1.
  // They share the RX FIFO, so we report a default limit of 1024.
  for (uint32_t i = 1; i < num_out_eps_; i++) {
    fuchsia_hardware_usb_dci::EndpointInfo ep_info;
    ep_info.ep_address(static_cast<uint8_t>(i));

    fuchsia_hardware_usb_dci::SupportedEndpointInfo bulk_info;
    bulk_info.endpoint_type(fuchsia_hardware_usb_descriptor::EndpointType::kBulk);
    bulk_info.max_packet_size_limit(1024);

    fuchsia_hardware_usb_dci::SupportedEndpointInfo intr_info;
    intr_info.endpoint_type(fuchsia_hardware_usb_descriptor::EndpointType::kInterrupt);
    intr_info.max_packet_size_limit(1024);

    ep_info.supported_types(std::vector<fuchsia_hardware_usb_dci::SupportedEndpointInfo>{
        std::move(bulk_info),
        std::move(intr_info),
    });
    endpoints.push_back(std::move(ep_info));
  }

  dci_hardware_info_.endpoints(std::move(endpoints));
  dci_hardware_info_.supports_dynamic_ep_sizing(false);
}

void Dwc3::GetHardwareInfo(GetHardwareInfoCompleter::Sync& completer) {
  fuchsia_hardware_usb_dci::UsbDciGetHardwareInfoResponse response;
  response.info(dci_hardware_info_);
  completer.Reply(zx::ok(std::move(response)));
}

void Dwc3::AllocEndpoint(AllocEndpointRequest& request, AllocEndpointCompleter::Sync& completer) {
  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

void Dwc3::FreeEndpoint(FreeEndpointRequest& request, FreeEndpointCompleter::Sync& completer) {
  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

}  // namespace dwc3

FUCHSIA_DRIVER_EXPORT2(dwc3::Dwc3);
