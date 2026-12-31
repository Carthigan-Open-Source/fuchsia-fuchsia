// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.driver.framework/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.hci/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.phy/cpp/fidl.h>
#include <fidl/fuchsia.power.system/cpp/fidl.h>
#include <fidl/fuchsia.power.system/cpp/test_base.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/fake-mmio-reg/cpp/fake-mmio-reg.h>
#include <lib/driver/fake-platform-device/cpp/fake-pdev.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/clock.h>
#include <lib/zx/eventpair.h>
#include <lib/zx/interrupt.h>
#include <lib/zx/port.h>
#include <zircon/availability.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <array>
#include <atomic>
#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <variant>
#include <vector>

#include <fbl/auto_lock.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/ref_ptr.h>
#include <gtest/gtest.h>

#include "src/devices/usb/drivers/xhci/registers.h"
#include "src/devices/usb/drivers/xhci/usb-xhci.h"
#include "src/devices/usb/drivers/xhci/xhci-context.h"
#include "src/devices/usb/drivers/xhci/xhci-device-state.h"
#include "src/devices/usb/drivers/xhci/xhci-endpoint.h"
#include "src/lib/testing/predicates/status.h"

namespace usb_xhci {
namespace {

constexpr uint8_t kCapLength = 0x1c;
constexpr uint32_t kDoorbellOffset = 0x1000;
constexpr uint32_t kRuntimeOffset = 0x700;
constexpr uint8_t kMaxPorts = 4;
constexpr uint8_t kMaxSlots = 32;

uint32_t GetInterruptHandleCount(zx::unowned_interrupt irq) {
  zx_info_handle_count_t info{};
  EXPECT_OK(irq->get_info(ZX_INFO_HANDLE_COUNT, &info, sizeof(info), nullptr, nullptr));
  return info.handle_count;
}

bool IsInterruptBound(zx::unowned_interrupt irq) {
  // zx_interrupt_ack() returns ZX_ERR_BAD_STATE while unbound and ZX_OK once bound to a port,
  // with no packet side effect on an idle virtual interrupt.
  const zx_status_t status = irq->ack();
  if (status == ZX_ERR_BAD_STATE) {
    return false;
  }
  EXPECT_OK(status);
  return status == ZX_OK;
}

void SetTestConfig(fdf::DriverStartArgs& args, bool enable_suspend) {
  xhci_config::Config fake_config;
  fake_config.enable_suspend() = enable_suspend;
  args.config(fake_config.ToVmo());
}

class FakeXhciHardware {
 public:
  FakeXhciHardware() : region_(sizeof(uint32_t), 2048) {
    region_[0x00].SetReadCallback([] { return kCapLength; });
    region_[HCSPARAMS1::Get().addr()].SetReadCallback([this] {
      return HCSPARAMS1::Get()
          .FromValue(0)
          .set_MaxIntrs(max_intrs_)
          .set_MaxPorts(kMaxPorts)
          .set_MaxSlots(kMaxSlots)
          .reg_value();
    });
    region_[HCSPARAMS2::Get().addr()].SetReadCallback([this] {
      return HCSPARAMS2::Get()
          .FromValue(0)
          .set_ERST_MAX(4)
          .set_MAX_SCRATCHPAD_BUFFERS_LOW(max_scratchpad_low_)
          .set_MAX_SCRATCHPAD_BUFFERS_HIGH(max_scratchpad_high_)
          .reg_value();
    });
    region_[HCCPARAMS1::Get().addr()].SetReadCallback([] {
      return HCCPARAMS1::Get().FromValue(0).set_AC64(true).set_CSZ(true).set_xECP(0).reg_value();
    });
    region_[DoorbellOffset::Get().addr()].SetReadCallback([] { return kDoorbellOffset; });
    region_[RuntimeRegisterOffset::Get().addr()].SetReadCallback([] { return kRuntimeOffset; });

    const zx_off_t usb_cmd = USBCMD::Get(kCapLength).addr();
    const zx_off_t usb_sts = USBSTS::Get(kCapLength).addr();
    const zx_off_t page_size = USB_PAGESIZE::Get(kCapLength).addr();
    const auto rt_offset = RuntimeRegisterOffset::Get().FromValue(kRuntimeOffset);

    region_[usb_cmd].SetReadCallback([this] {
      RecordMmioAccess();
      return USBCMD::Get(kCapLength)
          .FromValue(0)
          .set_ENABLE(enabled_.load(std::memory_order_acquire) ? 1 : 0)
          .set_INTE(inte_.load(std::memory_order_acquire) ? 1 : 0)
          .set_HSEE(hsee_.load(std::memory_order_acquire) ? 1 : 0)
          .set_RESET(0)
          .reg_value();
    });
    region_[usb_cmd].SetWriteCallback([this](uint64_t value) {
      RecordMmioAccess();
      auto cmd = USBCMD::Get(kCapLength).FromValue(static_cast<uint32_t>(value));
      if (cmd.RESET()) {
        EXPECT_FALSE(reset_completed_.load(std::memory_order_acquire))
            << "USBCMD.RESET must not be written outside ResetController()";
        reset_completed_.store(true, std::memory_order_release);
      }
      enabled_.store(cmd.ENABLE() != 0, std::memory_order_release);
      inte_.store(cmd.INTE() != 0, std::memory_order_release);
      hsee_.store(cmd.HSEE() != 0, std::memory_order_release);
    });
    region_[usb_sts].SetReadCallback([this] {
      RecordMmioAccess();
      uint32_t remaining = unhalted_reads_remaining_.load(std::memory_order_acquire);
      while (remaining > 0 &&
             !unhalted_reads_remaining_.compare_exchange_weak(
                 remaining, remaining - 1, std::memory_order_acq_rel, std::memory_order_acquire)) {
      }
      const bool halted = !enabled_.load(std::memory_order_acquire) &&
                          !force_not_halted_.load(std::memory_order_acquire) && remaining == 0;
      return USBSTS::Get(kCapLength).FromValue(0).set_HCHalted(halted).set_CNR(0).reg_value();
    });
    region_[page_size].SetReadCallback([] {
      return USB_PAGESIZE::Get(kCapLength)
          .FromValue(0)
          .set_PageSize(static_cast<uint32_t>(zx_system_get_page_size() >> 12))
          .reg_value();
    });

    for (uint32_t i = 0; i < iman_.size(); i++) {
      const zx_off_t iman_addr = IMAN::Get(rt_offset, i).addr();
      region_[iman_addr].SetReadCallback([this, i] {
        RecordMmioAccess();
        return iman_.at(i).load(std::memory_order_acquire);
      });
      region_[iman_addr].SetWriteCallback([this, i](uint64_t value) {
        RecordMmioAccess();
        const uint32_t written = static_cast<uint32_t>(value);
        if (i == 0) {
          iman0_writes_.fetch_add(1, std::memory_order_acq_rel);
          if (const uint32_t reassert =
                  iman0_reassert_once_value_.exchange(0, std::memory_order_acq_rel);
              reassert != 0u) {
            iman_.at(0).store(reassert, std::memory_order_release);
            return;
          }
        }
        StoreImanRw1c(&iman_.at(i), written);
      });
    }
  }

  fdf::MmioBuffer mmio() { return region_.GetMmioBuffer(); }

  void set_max_intrs(uint16_t max_intrs) { max_intrs_ = max_intrs; }
  void set_max_scratchpad_buffers(uint8_t low, uint8_t high) {
    max_scratchpad_low_ = low;
    max_scratchpad_high_ = high;
  }
  void set_force_not_halted(bool force_not_halted) {
    force_not_halted_.store(force_not_halted, std::memory_order_release);
  }
  void set_unhalted_reads_remaining(uint32_t count) {
    unhalted_reads_remaining_.store(count, std::memory_order_release);
  }
  uint32_t unhalted_reads_remaining() const {
    return unhalted_reads_remaining_.load(std::memory_order_acquire);
  }
  void set_iman0_reassert_once(uint32_t value) {
    iman0_reassert_once_value_.store(value, std::memory_order_release);
  }
  void reset_iman0_writes() { iman0_writes_.store(0, std::memory_order_release); }
  size_t iman0_writes() const { return iman0_writes_.load(std::memory_order_acquire); }

  void MarkPhyClosed() { phy_closed_.store(true, std::memory_order_release); }
  std::shared_ptr<std::atomic<size_t>> post_phy_close_mmio_accesses() const {
    return post_phy_close_mmio_accesses_;
  }
  uint32_t iman(size_t index) const { return iman_.at(index).load(std::memory_order_acquire); }

 private:
  // xHCI Section 5.5.2.1: IMAN.IP (bit 0) is RW1C (write 1 clears, write 0 preserves).
  static void StoreImanRw1c(std::atomic<uint32_t>* reg, uint32_t written) {
    uint32_t expected = reg->load(std::memory_order_acquire);
    uint32_t next;
    do {
      next = (written & ~1u) | (expected & ~written & 1u);
    } while (!reg->compare_exchange_weak(expected, next, std::memory_order_acq_rel,
                                         std::memory_order_acquire));
  }

  void RecordMmioAccess() {
    if (phy_closed_.load(std::memory_order_acquire)) {
      post_phy_close_mmio_accesses_->fetch_add(1, std::memory_order_relaxed);
    }
  }

  fake_mmio::FakeMmioRegRegion region_;
  uint16_t max_intrs_ = 1;
  uint8_t max_scratchpad_low_ = 1;
  uint8_t max_scratchpad_high_ = 0;
  std::atomic<bool> reset_completed_{false};
  std::atomic<bool> enabled_{false};
  std::atomic<bool> inte_{false};
  std::atomic<bool> hsee_{false};
  std::atomic<bool> force_not_halted_{false};
  std::atomic<uint32_t> unhalted_reads_remaining_{0};
  std::array<std::atomic<uint32_t>, 2> iman_{{0, 0}};
  std::atomic<size_t> iman0_writes_{0};
  std::atomic<uint32_t> iman0_reassert_once_value_{0};
  std::atomic<bool> phy_closed_{false};
  std::shared_ptr<std::atomic<size_t>> post_phy_close_mmio_accesses_ =
      std::make_shared<std::atomic<size_t>>(0);
};

class FakeUsbPhy : public fidl::Server<fuchsia_hardware_usb_phy::UsbPhy> {
 public:
  explicit FakeUsbPhy(FakeXhciHardware* hw) : hw_(hw) {}

  void ConnectStatusChanged(ConnectStatusChangedRequest& request,
                            ConnectStatusChangedCompleter::Sync& completer) override {
    connect_calls_.fetch_add(1, std::memory_order_relaxed);
    completer.Reply(fit::ok());
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_usb_phy::UsbPhy> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

  fuchsia_hardware_usb_phy::Service::InstanceHandler GetInstanceHandler(
      async_dispatcher_t* dispatcher) {
    bindings_.set_empty_set_handler([hw = hw_, empty = bindings_empty_] {
      hw->MarkPhyClosed();
      empty->Signal();
    });
    return fuchsia_hardware_usb_phy::Service::InstanceHandler({
        .device = bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure),
    });
  }

  size_t connect_calls() const { return connect_calls_.load(std::memory_order_relaxed); }
  std::shared_ptr<libsync::Completion> bindings_empty() const { return bindings_empty_; }

 private:
  FakeXhciHardware* hw_;
  std::atomic<size_t> connect_calls_{0};
  std::shared_ptr<libsync::Completion> bindings_empty_ = std::make_shared<libsync::Completion>();
  fidl::ServerBindingGroup<fuchsia_hardware_usb_phy::UsbPhy> bindings_;
};

class FakeActivityGovernor
    : public fidl::testing::TestBase<fuchsia_power_system::ActivityGovernor> {
 public:
  fidl::ProtocolHandler<fuchsia_power_system::ActivityGovernor> CreateHandler(
      async_dispatcher_t* dispatcher) {
    return [this, dispatcher](fidl::ServerEnd<fuchsia_power_system::ActivityGovernor> server_end) {
      connect_count_.fetch_add(1, std::memory_order_release);
      bindings_.AddBinding(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
    };
  }

  void RegisterSuspendBlocker(RegisterSuspendBlockerRequest& request,
                              RegisterSuspendBlockerCompleter::Sync& completer) override {
    if (auto& blocker = request.suspend_blocker(); blocker.has_value()) {
      suspend_blockers_.push_back(std::move(*blocker));
    }
    register_count_.fetch_add(1, std::memory_order_release);
    zx::eventpair client_token;
    zx::eventpair server_token;
    if (zx_status_t status = zx::eventpair::create(0, &client_token, &server_token);
        status != ZX_OK) {
      ADD_FAILURE() << "zx::eventpair::create failed: " << zx_status_get_string(status);
      completer.Close(status);
      return;
    }
    server_tokens_.push_back(std::move(server_token));
    fuchsia_power_system::ActivityGovernorRegisterSuspendBlockerResponse response;
    response.token() = std::move(client_token);
    completer.Reply(fit::ok(std::move(response)));
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << name << " is not implemented";
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_power_system::ActivityGovernor> md,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

  size_t connect_count() const { return connect_count_.load(std::memory_order_acquire); }
  size_t register_count() const { return register_count_.load(std::memory_order_acquire); }

 private:
  std::atomic<size_t> connect_count_{0};
  std::atomic<size_t> register_count_{0};
  std::vector<zx::eventpair> server_tokens_;
  std::vector<fidl::ClientEnd<fuchsia_power_system::SuspendBlocker>> suspend_blockers_;
  fidl::ServerBindingGroup<fuchsia_power_system::ActivityGovernor> bindings_;
};

class FailingNodeServer : public fidl::WireServer<fuchsia_driver_framework::Node> {
 public:
  FailingNodeServer(async_dispatcher_t* dispatcher, fit::function<bool()> ready_to_reply,
                    fit::function<void()> on_before_reply)
      : dispatcher_(dispatcher),
        ready_to_reply_(std::move(ready_to_reply)),
        on_before_reply_(std::move(on_before_reply)) {}

  void AddChild(AddChildRequestView request, AddChildCompleter::Sync& completer) override {
    completer_.emplace(completer.ToAsync());
    PollReady();
  }

#if FUCHSIA_API_LEVEL_AT_LEAST(HEAD)
  void ProvideResource(ProvideResourceRequestView request,
                       ProvideResourceCompleter::Sync& completer) override {
    completer.ReplyError(fuchsia_driver_framework::NodeError::kInternal);
  }
#endif

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_driver_framework::Node> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

 private:
  void PollReady() {
    if (!completer_.has_value()) {
      return;
    }
    if (!ready_to_reply_ || ready_to_reply_()) {
      if (on_before_reply_) {
        on_before_reply_();
      }
      completer_->ReplyError(fuchsia_driver_framework::NodeError::kNodeRemoved);
      completer_.reset();
      return;
    }
    // Poll via an owned TaskClosure so destruction cancels any pending callback and sibling FIDL
    // servers (e.g. ActivityGovernor) continue processing on |dispatcher_| without busy-spinning.
    const zx_status_t status = reply_task_.PostDelayed(dispatcher_, zx::msec(1));
    if (status != ZX_OK) {
      ADD_FAILURE() << "Failed to schedule FailingNodeServer reply poll: "
                    << zx_status_get_string(status);
      completer_->ReplyError(fuchsia_driver_framework::NodeError::kInternal);
      completer_.reset();
    }
  }

  async_dispatcher_t* dispatcher_;
  fit::function<bool()> ready_to_reply_;
  fit::function<void()> on_before_reply_;
  std::optional<AddChildCompleter::Async> completer_;
  async::TaskClosure reply_task_{[this] { PollReady(); }};
};

class XhciLifecycleEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    device_server_.Initialize(component::kDefaultInstance);
    EXPECT_OK(device_server_.Serve(dispatcher, &to_driver_vfs));

    zx::result sag_res =
        to_driver_vfs.component().AddUnmanagedProtocol<fuchsia_power_system::ActivityGovernor>(
            activity_governor_.CreateHandler(dispatcher));
    if (sag_res.is_error()) {
      return sag_res;
    }

    if (!serve_pdev_) {
      return zx::ok();
    }

    fdf_fake::FakePDev::Config config;
    config.mmios[0] = hw_.mmio();
    config.use_fake_bti = true;
    irqs_.clear();
    for (uint32_t i = 0; i < populated_irq_count_; i++) {
      zx::interrupt irq;
      if (external_irq0_.is_valid() && i == 0) {
        irq = std::move(external_irq0_);
      } else {
        EXPECT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &irq));
      }
      irqs_.push_back(irq.borrow());
      config.irqs[i] = std::move(irq);
    }
    if (reported_irq_count_.has_value()) {
      config.device_info = fdf::PDev::DeviceInfo{.irq_count = *reported_irq_count_};
    }
    pdev_.SetConfig(std::move(config));

    zx::result pdev_res = to_driver_vfs.AddService<fuchsia_hardware_platform_device::Service>(
        pdev_.GetInstanceHandler(dispatcher), "pdev");
    if (pdev_res.is_error()) {
      return pdev_res;
    }
    return to_driver_vfs.AddService<fuchsia_hardware_usb_phy::Service>(
        phy_.GetInstanceHandler(dispatcher), "xhci");
  }

  fidl::ClientEnd<fuchsia_driver_framework::Node> BindFailingNode(
      fit::function<bool()> ready_to_reply, fit::function<void()> on_before_reply = nullptr) {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    auto [client, server] = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();
    failing_node_.emplace(dispatcher, std::move(ready_to_reply), std::move(on_before_reply));
    failing_node_binding_.emplace(dispatcher, std::move(server), &*failing_node_,
                                  fidl::kIgnoreBindingClosure);
    return std::move(client);
  }

  void set_serve_pdev(bool serve) { serve_pdev_ = serve; }
  void set_populated_irq_count(uint32_t count) { populated_irq_count_ = count; }
  void set_reported_irq_count(uint32_t count) { reported_irq_count_ = count; }
  void set_external_irq0(zx::interrupt irq) { external_irq0_ = std::move(irq); }

  FakeXhciHardware& hw() { return hw_; }
  FakeUsbPhy& phy() { return phy_; }
  FakeActivityGovernor& activity_governor() { return activity_governor_; }
  zx::unowned_interrupt irq(size_t index) const { return zx::unowned_interrupt(irqs_.at(index)); }

 private:
  bool serve_pdev_ = true;
  uint32_t populated_irq_count_ = 1;
  std::optional<uint32_t> reported_irq_count_;
  zx::interrupt external_irq0_;
  std::vector<zx::unowned_interrupt> irqs_;
  compat::DeviceServer device_server_;
  fdf_fake::FakePDev pdev_;
  FakeXhciHardware hw_;
  FakeUsbPhy phy_{&hw_};
  FakeActivityGovernor activity_governor_;
  std::optional<FailingNodeServer> failing_node_;
  std::optional<fidl::ServerBinding<fuchsia_driver_framework::Node>> failing_node_binding_;
};

class XhciLifecycleConfig final {
 public:
  using DriverType = usb_xhci::UsbXhci;
  using EnvironmentType = XhciLifecycleEnvironment;
};

TEST(XhciLifecycleTest, StartFailsOnNodeRemovedUnwindsInterrupterAndReleasesIrq) {
  std::shared_ptr<libsync::Completion> phy_empty;
  std::shared_ptr<std::atomic<size_t>> post_phy_mmio;
  std::atomic<uint32_t> irq_handles_during_add_child{0};
  const auto rt_offset = RuntimeRegisterOffset::Get().FromValue(kRuntimeOffset);

  {
    fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> driver_test;
    zx::result<> start_result =
        driver_test.StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
          SetTestConfig(args, /*enable_suspend=*/true);
          driver_test.RunInEnvironmentTypeContext([&](XhciLifecycleEnvironment& env) {
            phy_empty = env.phy().bindings_empty();
            post_phy_mmio = env.hw().post_phy_close_mmio_accesses();
            args.node(env.BindFailingNode(
                /*ready_to_reply=*/[&env] { return IsInterruptBound(env.irq(0)); },
                /*on_before_reply=*/
                [&env, &irq_handles_during_add_child] {
                  irq_handles_during_add_child.store(GetInterruptHandleCount(env.irq(0)),
                                                     std::memory_order_release);
                }));
          });
        });

    ASSERT_STATUS(start_result, ZX_ERR_INTERNAL);
    EXPECT_EQ(irq_handles_during_add_child.load(std::memory_order_acquire), 2u);
    EXPECT_FALSE(driver_test.driver()->Running());
    EXPECT_TRUE(driver_test.driver()->IsBringupSignaledForTesting());
    EXPECT_TRUE(driver_test.driver()->IsDdkInteractionShuttingDownForTesting());
    EXPECT_FALSE(driver_test.driver()->HasDeviceState());
    EXPECT_FALSE(driver_test.driver()->HasPhyClientForTesting());
    EXPECT_FALSE(driver_test.driver()->HasControllerNodeForTesting());

    if (zx::result hci_client =
            driver_test.Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
        hci_client.is_ok()) {
      driver_test.runtime().RunUntilIdle();
      zx_signals_t pending = 0;
      EXPECT_OK(
          hci_client->channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), &pending));
      EXPECT_NE(pending & ZX_CHANNEL_PEER_CLOSED, 0u);
    }

    phy_empty->Wait();
    driver_test.RunInEnvironmentTypeContext([&](XhciLifecycleEnvironment& env) {
      EXPECT_EQ(GetInterruptHandleCount(env.irq(0)), 1u);
      EXPECT_STATUS(env.irq(0)->ack(), ZX_ERR_BAD_STATE);
      EXPECT_EQ(IMAN::Get(rt_offset, 0).FromValue(env.hw().iman(0)).IE(), 0u);
      EXPECT_EQ(env.phy().connect_calls(), 1u);
      EXPECT_EQ(env.activity_governor().connect_count(), 0u);
      EXPECT_EQ(env.activity_governor().register_count(), 0u);
    });
  }
  EXPECT_EQ(post_phy_mmio->load(std::memory_order_relaxed), 0u);
}

TEST(XhciLifecycleTest, StartFailsOnNodeRemovedUnwindsMultiInterrupterBeforeWakeLease) {
  std::shared_ptr<libsync::Completion> phy_empty;
  std::shared_ptr<std::atomic<size_t>> post_phy_mmio;
  const auto rt_offset = RuntimeRegisterOffset::Get().FromValue(kRuntimeOffset);

  {
    fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext([&](XhciLifecycleEnvironment& env) {
      env.hw().set_max_intrs(2);
      env.set_populated_irq_count(2);
      env.set_reported_irq_count(2);
      phy_empty = env.phy().bindings_empty();
      post_phy_mmio = env.hw().post_phy_close_mmio_accesses();
    });

    zx::result<> start_result =
        driver_test.StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
          SetTestConfig(args, /*enable_suspend=*/true);
          driver_test.RunInEnvironmentTypeContext([&](XhciLifecycleEnvironment& env) {
            args.node(env.BindFailingNode(
                // Interrupters share a single-threaded scheduler-role pool (no kAllowSyncCalls),
                // so interrupter 0 blocks the pool thread in WaitForBringup() until bringup_ is
                // signaled. Wait for interrupter 0 to bind irq(0) before failing AddChild().
                /*ready_to_reply=*/[&env] { return IsInterruptBound(env.irq(0)); },
                /*on_before_reply=*/
                [&env, rt_offset] {
                  for (size_t i = 0; i < 2; i++) {
                    EXPECT_EQ(GetInterruptHandleCount(env.irq(i)), 2u) << "irq " << i;
                    EXPECT_EQ(IMAN::Get(rt_offset, static_cast<uint16_t>(i))
                                  .FromValue(env.hw().iman(i))
                                  .IE(),
                              1u)
                        << "iman " << i;
                  }
                }));
          });
        });

    ASSERT_STATUS(start_result, ZX_ERR_INTERNAL);
    EXPECT_FALSE(driver_test.driver()->Running());
    EXPECT_TRUE(driver_test.driver()->IsBringupSignaledForTesting());
    EXPECT_TRUE(driver_test.driver()->IsDdkInteractionShuttingDownForTesting());
    EXPECT_FALSE(driver_test.driver()->HasDeviceState());
    EXPECT_FALSE(driver_test.driver()->HasPhyClientForTesting());
    EXPECT_FALSE(driver_test.driver()->HasControllerNodeForTesting());

    phy_empty->Wait();
    driver_test.RunInEnvironmentTypeContext([&](XhciLifecycleEnvironment& env) {
      // Interrupter::StartIrqThread() checks !hci_->Running() before binding or connecting to
      // ActivityGovernor, so neither interrupter opens a SuspendBlocker during teardown.
      EXPECT_EQ(env.activity_governor().connect_count(), 0u);
      EXPECT_EQ(env.activity_governor().register_count(), 0u);
      for (size_t i = 0; i < 2; i++) {
        EXPECT_EQ(GetInterruptHandleCount(env.irq(i)), 1u) << "irq " << i;
        EXPECT_STATUS(env.irq(i)->ack(), ZX_ERR_BAD_STATE) << "irq " << i;
        EXPECT_EQ(IMAN::Get(rt_offset, static_cast<uint16_t>(i)).FromValue(env.hw().iman(i)).IE(),
                  0u)
            << "iman " << i;
      }
    });
  }
  EXPECT_EQ(post_phy_mmio->load(std::memory_order_relaxed), 0u);
}

TEST(XhciLifecycleTest, StartFailsWithTransientHaltPollsUntilHaltedAndRemasksIman) {
  constexpr uint32_t kImanRsvdPBit = 1u << 2;
  std::shared_ptr<libsync::Completion> phy_empty;
  std::shared_ptr<std::atomic<size_t>> post_phy_mmio;
  const auto rt_offset = RuntimeRegisterOffset::Get().FromValue(kRuntimeOffset);

  {
    fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext([&](XhciLifecycleEnvironment& env) {
      phy_empty = env.phy().bindings_empty();
      post_phy_mmio = env.hw().post_phy_close_mmio_accesses();
    });

    zx::result<> start_result =
        driver_test.StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
          SetTestConfig(args, /*enable_suspend=*/false);
          driver_test.RunInEnvironmentTypeContext([&](XhciLifecycleEnvironment& env) {
            args.node(env.BindFailingNode(
                /*ready_to_reply=*/[&env] { return IsInterruptBound(env.irq(0)); },
                /*on_before_reply=*/
                [&env, rt_offset] {
                  env.hw().set_unhalted_reads_remaining(2);
                  env.hw().reset_iman0_writes();
                  // Re-assert IMAN(0).IE = 1 (with IP = 1 and a RsvdP bit) after the first
                  // pre-interrupter-stop mask so TeardownHardwareAndDispatchers() must re-mask
                  // IE = 0 after stopping interrupters while preserving IP and RsvdP bits.
                  const uint32_t reassert =
                      IMAN::Get(rt_offset, 0).FromValue(0).set_IP(1).set_IE(1).reg_value() |
                      kImanRsvdPBit;
                  env.hw().set_iman0_reassert_once(reassert);
                }));
          });
        });

    ASSERT_STATUS(start_result, ZX_ERR_INTERNAL);
    EXPECT_FALSE(driver_test.driver()->Running());
    EXPECT_TRUE(driver_test.driver()->IsBringupSignaledForTesting());
    EXPECT_GT(driver_test.driver()->HaltWaitEntriesForTesting(), 0u);
    EXPECT_GT(driver_test.driver()->HaltPollEntriesForTesting(), 0u);
    EXPECT_TRUE(driver_test.driver()->IsDdkInteractionShuttingDownForTesting());
    EXPECT_FALSE(driver_test.driver()->HasDeviceState());
    EXPECT_FALSE(driver_test.driver()->HasPhyClientForTesting());
    EXPECT_FALSE(driver_test.driver()->HasControllerNodeForTesting());

    phy_empty->Wait();
    driver_test.RunInEnvironmentTypeContext([&](XhciLifecycleEnvironment& env) {
      EXPECT_EQ(env.hw().unhalted_reads_remaining(), 0u);
      EXPECT_EQ(env.hw().iman0_writes(), 2u);
      const auto iman0 = IMAN::Get(rt_offset, 0).FromValue(env.hw().iman(0));
      EXPECT_EQ(iman0.IE(), 0u);
      EXPECT_EQ(iman0.IP(), 1u);
      EXPECT_EQ(env.hw().iman(0) & kImanRsvdPBit, kImanRsvdPBit);
      EXPECT_EQ(GetInterruptHandleCount(env.irq(0)), 1u);
      EXPECT_STATUS(env.irq(0)->ack(), ZX_ERR_BAD_STATE);
    });
  }
  EXPECT_EQ(post_phy_mmio->load(std::memory_order_relaxed), 0u);
}

TEST(XhciLifecycleTest, StartFailsWithHaltTimeoutSelfTerminatesForQuarantine) {
  ASSERT_DEATH(
      {
        fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> driver_test;
        (void)driver_test.StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
          SetTestConfig(args, /*enable_suspend=*/false);
          driver_test.RunInEnvironmentTypeContext([&](XhciLifecycleEnvironment& env) {
            args.node(env.BindFailingNode(
                /*ready_to_reply=*/[&env] { return IsInterruptBound(env.irq(0)); },
                /*on_before_reply=*/
                [&env] { env.hw().set_force_not_halted(true); }));
          });
        });
      },
      "xHCI controller failed to halt with DMA buffers pinned");
}

TEST(XhciLifecycleTest, StartSucceedsAfterPreviousStartFailedWithNodeRemoved) {
  zx::interrupt shared_irq;
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &shared_irq));

  {
    zx::interrupt dup;
    ASSERT_OK(shared_irq.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup));
    fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> first_driver;
    first_driver.RunInEnvironmentTypeContext(
        [&](XhciLifecycleEnvironment& env) { env.set_external_irq0(std::move(dup)); });
    zx::result<> start_result =
        first_driver.StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
          SetTestConfig(args, /*enable_suspend=*/false);
          first_driver.RunInEnvironmentTypeContext([&](XhciLifecycleEnvironment& env) {
            args.node(env.BindFailingNode(
                /*ready_to_reply=*/[&env] { return IsInterruptBound(env.irq(0)); }));
          });
        });
    ASSERT_STATUS(start_result, ZX_ERR_INTERNAL);

    EXPECT_FALSE(first_driver.driver()->alive_token()->load(std::memory_order_acquire));

    // Verify the interrupt is already unbound and closed by CleanupFailedInit() before ~UsbXhci().
    EXPECT_STATUS(shared_irq.ack(), ZX_ERR_BAD_STATE);
    zx::port port;
    ASSERT_OK(zx::port::create(ZX_PORT_BIND_TO_INTERRUPT, &port));
    ASSERT_OK(shared_irq.bind(port, 0, ZX_INTERRUPT_BIND));
    ASSERT_OK(shared_irq.bind(port, 0, ZX_INTERRUPT_UNBIND));
    EXPECT_EQ(GetInterruptHandleCount(shared_irq.borrow()), 2u);
  }

  // Only our local |shared_irq| handle remains after the failed driver instance is destroyed.
  EXPECT_EQ(GetInterruptHandleCount(shared_irq.borrow()), 1u);

  {
    zx::interrupt dup;
    ASSERT_OK(shared_irq.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup));
    fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> second_driver;
    second_driver.RunInEnvironmentTypeContext(
        [&](XhciLifecycleEnvironment& env) { env.set_external_irq0(std::move(dup)); });
    ASSERT_OK(second_driver.StartDriverWithCustomStartArgs(
        [](fdf::DriverStartArgs& args) { SetTestConfig(args, /*enable_suspend=*/false); }));

    second_driver.driver()->SignalBringupForTesting();
    auto flushed = std::make_shared<libsync::Completion>();
    EXPECT_OK(second_driver.driver()->PostDelayedTask(
        0, zx::clock::get_monotonic(), [done = fit::defer([flushed] { flushed->Signal(); })] {}));
    flushed->Wait();
    EXPECT_TRUE(second_driver.driver()->interrupter(0).active());
    EXPECT_OK(shared_irq.ack());

    ASSERT_OK(second_driver.StopDriver());
  }

  EXPECT_EQ(GetInterruptHandleCount(shared_irq.borrow()), 1u);
}

TEST(XhciLifecycleTest, StartFailsOnScratchpadOverflowBeforeDeviceStateReleasesIrqAndPhy) {
  const size_t over_entries = (zx_system_get_page_size() / sizeof(uint64_t)) + 1;
  if (over_entries > 1023) {
    GTEST_SKIP() << "System page size exceeds 10-bit HCSPARAMS2 scratchpad count range";
  }
  const auto low = static_cast<uint8_t>(over_entries & 0x1fu);
  const auto high = static_cast<uint8_t>(over_entries >> 5u);

  std::shared_ptr<libsync::Completion> phy_empty;
  std::shared_ptr<std::atomic<size_t>> post_phy_mmio;
  {
    fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext([&](XhciLifecycleEnvironment& env) {
      env.hw().set_max_scratchpad_buffers(low, high);
      phy_empty = env.phy().bindings_empty();
      post_phy_mmio = env.hw().post_phy_close_mmio_accesses();
    });

    zx::result<> start_result = driver_test.StartDriverWithCustomStartArgs(
        [](fdf::DriverStartArgs& args) { SetTestConfig(args, /*enable_suspend=*/false); });
    ASSERT_STATUS(start_result, ZX_ERR_NOT_SUPPORTED);
    EXPECT_FALSE(driver_test.driver()->HasDeviceState());

    phy_empty->Wait();
    driver_test.RunInEnvironmentTypeContext(
        [](XhciLifecycleEnvironment& env) { EXPECT_EQ(GetInterruptHandleCount(env.irq(0)), 1u); });
  }
  EXPECT_EQ(post_phy_mmio->load(std::memory_order_relaxed), 0u);
}

TEST(XhciLifecycleTest, StartFailsOnPartialGetInterruptReleasesPriorIrq) {
  fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> driver_test;
  driver_test.RunInEnvironmentTypeContext([](XhciLifecycleEnvironment& env) {
    env.hw().set_max_intrs(2);
    env.set_populated_irq_count(1);
    env.set_reported_irq_count(2);
  });

  zx::result<> start_result = driver_test.StartDriverWithCustomStartArgs(
      [](fdf::DriverStartArgs& args) { SetTestConfig(args, /*enable_suspend=*/false); });
  ASSERT_STATUS(start_result, ZX_ERR_OUT_OF_RANGE);
  EXPECT_FALSE(driver_test.driver()->HasDeviceState());

  driver_test.RunInEnvironmentTypeContext(
      [](XhciLifecycleEnvironment& env) { EXPECT_EQ(GetInterruptHandleCount(env.irq(0)), 1u); });
}

TEST(XhciLifecycleTest, StartFailsWithoutPdevOrPciDoesNotStartDdkInteractionDispatcher) {
  std::shared_ptr<const std::atomic<bool>> alive_token;
  {
    fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> driver_test;
    // Validate outgoing/incoming service routing even when pdev and pci are
    // absent from the environment.
    driver_test.SetServiceValidator(true);
    driver_test.RunInEnvironmentTypeContext(
        [](XhciLifecycleEnvironment& env) { env.set_serve_pdev(false); });

    zx::result<> start_result = driver_test.StartDriverWithCustomStartArgs(
        [](fdf::DriverStartArgs& args) { SetTestConfig(args, /*enable_suspend=*/false); });
    ASSERT_STATUS(start_result, ZX_ERR_IO_INVALID);
    EXPECT_FALSE(driver_test.driver()->IsDdkInteractionStartedForTesting());
    EXPECT_FALSE(driver_test.driver()->IsDdkInteractionShuttingDownForTesting());
    alive_token = driver_test.driver()->alive_token();
    ASSERT_TRUE(alive_token);
    EXPECT_TRUE(alive_token->load(std::memory_order_acquire));
  }
  // ~UsbXhci() early return (!mmio_.has_value() || !HasPendingDma()) still
  // clears alive_token_.
  EXPECT_FALSE(alive_token->load(std::memory_order_acquire));
}

void RegisterBusInterface(
    fdf_testing::ForegroundDriverTest<XhciLifecycleConfig>& driver_test,
    fidl::ServerEnd<fuchsia_hardware_usb_hci::UsbHciInterface>* out_server_end) {
  zx::result hci_client_end =
      driver_test.Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);

  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHciInterface>::Create();

  // Call SetInterface from a background dispatcher so ForegroundDriverTest pumps
  // xhci's default dispatcher to service the request and signal bringup_.
  ASSERT_OK(driver_test.RunOnBackgroundDispatcherSync(
      [hci_client_end = std::move(*hci_client_end), client_end = std::move(client_end)]() mutable {
        fidl::SyncClient<fuchsia_hardware_usb_hci::UsbHci> hci_client(std::move(hci_client_end));
        auto res = hci_client->SetInterface({std::move(client_end)});
        ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
      }));

  *out_server_end = std::move(server_end);
}

void FlushInterrupter0(UsbXhci* driver) {
  // Synchronize past Ring0Bringup()'s initial root-port scan on interrupter 0
  // so HandlePortStatusChangeEvent(1) cannot race with synthetic slot 1 setup.
  auto bringup_flushed = std::make_shared<libsync::Completion>();
  ASSERT_OK(driver->PostDelayedTask(
      0, zx::clock::get_monotonic(),
      [done = fit::defer([bringup_flushed] { bringup_flushed->Signal(); })] {}));
  bringup_flushed->Wait();
}

void SetupAddressedStateWithActiveEndpoint(UsbXhci* driver, fbl::RefPtr<DeviceState>* out_state) {
  ASSERT_NO_FATAL_FAILURE(FlushInterrupter0(driver));

  driver->SetDeviceInformation(1, 1, std::nullopt);
  // AddressDeviceCommand() allocates input_context_, device_context_, and the
  // real EP0 TransferRing segment synchronously; keep address_promise alive so
  // its command bridge consumer stays owned until AbortPendingCommands() runs.
  auto address_promise = driver->AddressDeviceCommand(1, 1, std::nullopt, true);

  // Initialize a non-EP0 endpoint so both tr_ and rings_ segments are active.
  {
    fbl::RefPtr<DeviceState> state = driver->GetDeviceState(0);
    ASSERT_TRUE(state);
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_TRUE(state->GetEndpoint().transfer_ring().active());
    ASSERT_OK(state->InitEndpoint(0x81, &driver->interrupter(0).ring(), nullptr));
    ASSERT_TRUE(state->GetEndpoint(XhciEndpointIndex(0x81) - 1).transfer_ring().active());
  }

  driver->AbortPendingCommands();
  *out_state = driver->TakeDeviceState(0);
  ASSERT_TRUE(*out_state);
}

TEST(XhciLifecycleTest, DeviceStateWithActiveRingsOutlivingUsbXhciDetachesEventRingSafely) {
  fbl::RefPtr<DeviceState> external_state;
  std::shared_ptr<const std::atomic<bool>> alive_token;
  {
    fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> driver_test;
    ASSERT_OK(driver_test.StartDriverWithCustomStartArgs(
        [](fdf::DriverStartArgs& args) { SetTestConfig(args, /*enable_suspend=*/false); }));
    auto stop_driver = fit::defer([&driver_test] { (void)driver_test.StopDriver(); });

    UsbXhci* driver = driver_test.driver();
    alive_token = driver->alive_token();
    ASSERT_TRUE(alive_token);
    EXPECT_TRUE(alive_token->load(std::memory_order_acquire));

    fidl::ServerEnd<fuchsia_hardware_usb_hci::UsbHciInterface> bus_server_end;
    ASSERT_NO_FATAL_FAILURE(RegisterBusInterface(driver_test, &bus_server_end));

    ASSERT_NO_FATAL_FAILURE(SetupAddressedStateWithActiveEndpoint(driver, &external_state));

    bus_server_end.reset();
    stop_driver.cancel();
    ASSERT_OK(driver_test.StopDriver());
    {
      fbl::AutoLock _(&external_state->transaction_lock());
      EXPECT_TRUE(external_state->GetEndpoint().transfer_ring().active());
      EXPECT_TRUE(
          external_state->GetEndpoint(XhciEndpointIndex(0x81) - 1).transfer_ring().active());
    }
  }

  // ~ForegroundDriverTest() has destroyed UsbXhci (clearing alive_token_ and
  // destroying interrupters_); ~DeviceState() must detach real EP0/non-EP0
  // TransferRing::ring_ pointers before ~Endpoint() runs DeinitIfActive()
  // (ASan detects any UAF inside destroyed EventRing).
  EXPECT_FALSE(alive_token->load(std::memory_order_acquire));
  external_state.reset();
}

TEST(XhciLifecycleTest, DeviceStateDestructionWhileUsbXhciAliveRemovesEventRingPressure) {
  // Declare state before driver_test so an early ASSERT_* tears down UsbXhci
  // first and ~DeviceState() does not issue a blocking DisableSlotCommand().
  fbl::RefPtr<DeviceState> state;
  fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> driver_test;
  ASSERT_OK(driver_test.StartDriverWithCustomStartArgs(
      [](fdf::DriverStartArgs& args) { SetTestConfig(args, /*enable_suspend=*/false); }));
  auto stop_driver = fit::defer([&driver_test] { (void)driver_test.StopDriver(); });

  UsbXhci* driver = driver_test.driver();
  fidl::ServerEnd<fuchsia_hardware_usb_hci::UsbHciInterface> bus_server_end;
  ASSERT_NO_FATAL_FAILURE(RegisterBusInterface(driver_test, &bus_server_end));

  ASSERT_NO_FATAL_FAILURE(SetupAddressedStateWithActiveEndpoint(driver, &state));
  const size_t pressure_before_reset = driver->interrupter(0).ring().GetPressure();
  ASSERT_GE(pressure_before_reset, 2u);

  // StopDriver() halts hardware while keeping UsbXhci and interrupters_ alive.
  // Destroying DeviceState while alive_token_ is still true must keep
  // TransferRing::ring_ attached so DeinitIfActive() calls RemovePressure()
  // once for EP0 and once for the active non-EP0 ring.
  bus_server_end.reset();
  stop_driver.cancel();
  ASSERT_OK(driver_test.StopDriver());
  ASSERT_TRUE(driver->alive_token()->load(std::memory_order_acquire));
  state.reset();
  EXPECT_EQ(driver->interrupter(0).ring().GetPressure(), pressure_before_reset - 2u);
}

TEST(XhciLifecycleTest, Ep0QueueRejectsInactiveRingAndReplacedDeviceState) {
  // Declare external DeviceState refs before driver_test so an early ASSERT_*
  // tears down UsbXhci first and ~DeviceState() does not block on DisableSlot.
  fbl::RefPtr<DeviceState> inactive_old_state;
  fbl::RefPtr<DeviceState> active_old_state;
  fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> driver_test;
  ASSERT_OK(driver_test.StartDriverWithCustomStartArgs(
      [](fdf::DriverStartArgs& args) { SetTestConfig(args, /*enable_suspend=*/false); }));
  auto stop_driver = fit::defer([&driver_test] { (void)driver_test.StopDriver(); });

  UsbXhci* driver = driver_test.driver();
  fidl::ServerEnd<fuchsia_hardware_usb_hci::UsbHciInterface> bus_server_end;
  ASSERT_NO_FATAL_FAILURE(RegisterBusInterface(driver_test, &bus_server_end));
  ASSERT_NO_FATAL_FAILURE(FlushInterrupter0(driver));

  auto drain_and_expect_empty = [](const fbl::RefPtr<DeviceState>& state) {
    if (!state) {
      ADD_FAILURE() << "Expected non-null DeviceState when checking EP0 pending TRBs";
      return;
    }
    fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> pending;
    {
      fbl::AutoLock _(&state->transaction_lock());
      pending = state->GetEndpoint().transfer_ring().TakePendingTRBs();
    }
    EXPECT_TRUE(pending.is_empty());
    while (!pending.is_empty()) {
      std::unique_ptr<TRBContext> ctx = pending.pop_front();
      std::optional<usb::RequestVariant> req = std::move(ctx->request);
      ctx.reset();
      if (req.has_value()) {
        if (auto* banjo_req = std::get_if<Request>(&*req)) {
          banjo_req->Complete(ZX_ERR_IO_NOT_PRESENT, 0);
        }
      }
    }
  };

  auto expect_ep0_rejected = [&](auto&& queue_fn, zx_status_t expected,
                                 const fbl::RefPtr<DeviceState>& primary,
                                 const fbl::RefPtr<DeviceState>& secondary = nullptr) {
    std::optional<OwnedRequest> owned_req;
    ASSERT_OK(OwnedRequest::Alloc(&owned_req, 0, 0, driver->UsbHciGetRequestSize()));
    owned_req->request()->header.device_id = 0;
    owned_req->request()->header.ep_address = 0;
    owned_req->request()->header.length = 0;
    owned_req->request()->setup = {
        .bm_request_type = 0x80,
        .b_request = 0x06,
        .w_value = 0x0100,
        .w_index = 0,
        .w_length = 0,
    };
    struct CallbackState {
      bool called = false;
      zx_status_t status = ZX_ERR_INTERNAL;
    } cb_state;
    const usb_request_complete_callback_t cb = {
        .callback = [](void* ctx, usb_request_t* req) {
          auto* st = static_cast<CallbackState*>(ctx);
          st->called = true;
          st->status = req->response.status;
        },
        .ctx = &cb_state,
    };
    queue_fn(owned_req->request(), cb);
    EXPECT_TRUE(cb_state.called);
    if (cb_state.called) {
      EXPECT_STATUS(cb_state.status, expected);
    }
    // Drain before owned_req and cb_state leave scope so a regression cannot
    // leave dangling pointers on teardown.
    drain_and_expect_empty(primary);
    if (secondary) {
      drain_and_expect_empty(secondary);
    }
  };

  // 1. Pre-AddressDeviceCommand() window: slot installed, real EP0 ring
  // inactive (trbs_ == nullptr). Must reject without dereferencing null TRBs.
  driver->SetDeviceInformation(1, 1, std::nullopt);
  {
    auto state = driver->GetDeviceState(0);
    ASSERT_TRUE(state);
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_FALSE(state->GetEndpoint().transfer_ring().active());
  }
  ASSERT_NO_FATAL_FAILURE(expect_ep0_rejected(
      [driver](usb_request_t* req, const usb_request_complete_callback_t& cb) {
        driver->UsbHciRequestQueue(req, &cb);
      },
      ZX_ERR_IO_NOT_PRESENT, driver->GetDeviceState(0)));

  // 2. Slot reuse after ResetHci(): stale inactive EP0 rejected even though a
  // replacement DeviceState with active slot_ is installed at device_id 0.
  inactive_old_state = driver->TakeDeviceState(0);
  ASSERT_TRUE(inactive_old_state);
  inactive_old_state->ResetHci();
  driver->SetDeviceInformation(1, 1, std::nullopt);
  auto address_promise = driver->AddressDeviceCommand(1, 1, std::nullopt, true);
  Endpoint* inactive_ep0 = nullptr;
  {
    fbl::AutoLock _(&inactive_old_state->transaction_lock());
    inactive_ep0 = &inactive_old_state->GetEndpoint();
  }
  ASSERT_TRUE(driver->GetDeviceState(0));
  ASSERT_NO_FATAL_FAILURE(expect_ep0_rejected(
      [&](usb_request_t* req, const usb_request_complete_callback_t& cb) {
        EXPECT_FALSE(inactive_ep0->QueueRequestOnState(*inactive_old_state,
                                                       Request(req, cb, sizeof(usb_request_t))));
      },
      ZX_ERR_IO_NOT_PRESENT, inactive_old_state, driver->GetDeviceState(0)));

  // 3. Slot reuse while the previous DeviceState's EP0 ring is still active:
  // rejected by IsDeviceStateInstalled() without touching either ring.
  driver->AbortPendingCommands();
  address_promise = {};
  active_old_state = driver->TakeDeviceState(0);
  ASSERT_TRUE(active_old_state);
  Endpoint* active_ep0 = nullptr;
  {
    fbl::AutoLock _(&active_old_state->transaction_lock());
    active_ep0 = &active_old_state->GetEndpoint();
    ASSERT_TRUE(active_ep0->transfer_ring().active());
  }
  driver->SetDeviceInformation(1, 1, std::nullopt);
  ASSERT_TRUE(driver->GetDeviceState(0));
  ASSERT_NO_FATAL_FAILURE(expect_ep0_rejected(
      [&](usb_request_t* req, const usb_request_complete_callback_t& cb) {
        EXPECT_FALSE(active_ep0->QueueRequestOnState(*active_old_state,
                                                     Request(req, cb, sizeof(usb_request_t))));
      },
      ZX_ERR_IO_NOT_PRESENT, active_old_state, driver->GetDeviceState(0)));

  bus_server_end.reset();
  stop_driver.cancel();
  ASSERT_OK(driver_test.StopDriver());
  active_old_state.reset();
  inactive_old_state.reset();
}

TEST(XhciLifecycleTest, UnhaltedDeviceStateDestructionQuarantinesRingAndContextBuffersUntilStop) {
  // Declare device refs before driver_test so an early ASSERT_* tears down
  // UsbXhci first and ~DeviceState() does not block in DisableSlotCommand().
  fbl::RefPtr<DeviceState> state;
  fbl::RefPtr<DeviceState> ring_only_state;
  fdf_testing::ForegroundDriverTest<XhciLifecycleConfig> driver_test;
  ASSERT_OK(driver_test.StartDriverWithCustomStartArgs(
      [](fdf::DriverStartArgs& args) { SetTestConfig(args, /*enable_suspend=*/false); }));
  auto stop_driver = fit::defer([&driver_test] { (void)driver_test.StopDriver(); });

  UsbXhci* driver = driver_test.driver();
  // Register a FIDL bus interface so UsbXhci sets USBCMD.ENABLE = 1 (clearing
  // HCHalted) and signals bringup_.
  fidl::ServerEnd<fuchsia_hardware_usb_hci::UsbHciInterface> bus_server_end;
  ASSERT_NO_FATAL_FAILURE(RegisterBusInterface(driver_test, &bus_server_end));
  ASSERT_FALSE(driver->IsControllerHalted());

  auto get_pmo_count = [&] -> uint64_t {
    zx_info_bti_t info{};
    EXPECT_OK(driver->bti().get_info(ZX_INFO_BTI, &info, sizeof(info), nullptr, nullptr));
    return info.pmo_count;
  };
  const uint64_t pmo_baseline = get_pmo_count();

  ASSERT_NO_FATAL_FAILURE(SetupAddressedStateWithActiveEndpoint(driver, &state));
  const uint64_t pmo_with_slot = get_pmo_count();
  EXPECT_EQ(pmo_with_slot, pmo_baseline + 4u);

  // Mark the driver stopped while hardware stays unhalted (USBCMD.ENABLE == 1,
  // HCHalted == 0) so ~DeviceState() quarantines all 4 buffers on UsbXhci and
  // keeps all 4 real dma_buffer BTI PMOs pinned.
  {
    auto restore_running = fit::defer([driver] { driver->SetRunningForTesting(true); });
    driver->SetRunningForTesting(false);
    state.reset();
  }
  EXPECT_EQ(driver->QuarantinedEntryCountForTesting(), 4u);
  EXPECT_EQ(get_pmo_count(), pmo_with_slot);

  // Also verify a ring-buffers-only slot (no contexts, requests, or VMOs) is
  // quarantined and keeps its real BTI PMO pinned until StopDriver().
  driver->SetDeviceInformation(2, 2, std::nullopt);
  ring_only_state = driver->TakeDeviceState(UsbXhci::SlotIdToDeviceId(2));
  ASSERT_TRUE(ring_only_state);
  {
    fbl::AutoLock _(&ring_only_state->transaction_lock());
    ASSERT_OK(ring_only_state->InitEndpoint(0x81, &driver->interrupter(0).ring(), nullptr));
  }
  EXPECT_EQ(get_pmo_count(), pmo_with_slot + 1u);
  {
    auto restore_running = fit::defer([driver] { driver->SetRunningForTesting(true); });
    driver->SetRunningForTesting(false);
    ring_only_state.reset();
  }
  EXPECT_EQ(driver->QuarantinedEntryCountForTesting(), 5u);
  EXPECT_EQ(get_pmo_count(), pmo_with_slot + 1u);

  // StopDriver() halts the controller and releases/unpins quarantined buffers.
  bus_server_end.reset();
  stop_driver.cancel();
  ASSERT_OK(driver_test.StopDriver());
  EXPECT_EQ(driver->QuarantinedEntryCountForTesting(), 0u);
  EXPECT_EQ(get_pmo_count(), pmo_baseline);
}

}  // namespace
}  // namespace usb_xhci
