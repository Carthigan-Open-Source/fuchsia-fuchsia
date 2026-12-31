// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/xhci/usb-xhci.h"

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.hci/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.phy/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/async/cpp/task.h>
#include <lib/dma-buffer/buffer.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/fake-mmio-reg/cpp/fake-mmio-reg.h>
#include <lib/driver/fake-platform-device/cpp/fake-pdev.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/fpromise/promise.h>
#include <lib/sync/completion.h>
#include <lib/sync/cpp/completion.h>
#include <lib/synchronous-executor/executor.h>
#include <lib/zx/bti.h>
#include <lib/zx/clock.h>
#include <lib/zx/vmar.h>
#include <threads.h>
#include <unistd.h>
#include <zircon/assert.h>
#include <zircon/compiler.h>
#include <zircon/status.h>
#include <zircon/syscalls/object.h>

#include <atomic>
#include <cstdint>
#include <cstdio>
#include <limits>
#include <list>
#include <map>
#include <memory>
#include <optional>
#include <print>
#include <thread>
#include <utility>

#include <fake-dma-buffer/fake-dma-buffer.h>
#include <fbl/auto_lock.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/mutex.h>
#include <fbl/ref_ptr.h>
#include <gtest/gtest.h>

#include "src/devices/usb/drivers/xhci/tests/test-env.h"
#include "src/lib/testing/predicates/status.h"

namespace usb_xhci {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

struct FakeTRB;
// Align to 16 bytes so fake TRB physical addresses satisfy SetTRDequeuePointer.
struct alignas(16) FakePhysAddr {
  uint64_t magic;
  FakeTRB* value;
};

struct FakeTRB : TRB {
  FakeTRB() {
    phys_addr_ = std::make_unique<FakePhysAddr>();
    phys_addr_->magic = kMagicValue;
    phys_addr_->value = this;
  }

  zx_paddr_t phys() { return reinterpret_cast<zx_paddr_t>(phys_addr_.get()); }

  static bool is_valid_paddr(zx_paddr_t phys) {
    return *reinterpret_cast<uint64_t*>(phys) == kMagicValue;
  }

  static FakeTRB* get(zx_paddr_t phys) {
    if (!is_valid_paddr(phys)) {
      return nullptr;
    }
    FakePhysAddr* addr = reinterpret_cast<FakePhysAddr*>(phys);
    return addr->value;
  }

  ~FakeTRB() {
    // Cast to volatile to prevent the compiler
    // from optimizing out this zero operation.
    *reinterpret_cast<volatile uint64_t*>(phys_addr_.get()) = 0;
  }

  static std::unique_ptr<FakeTRB> FromTRB(TRB* trb) {
    return std::unique_ptr<FakeTRB>(static_cast<FakeTRB*>(trb));
  }

  // Magic value to use for determining if a physical address is valid or not.
  // ASAN builds should also trigger an error if we try dereferencing something
  // that isn't valid. This value is a fallback for cases where ASAN isn't being used.
  static constexpr uint64_t kMagicValue = 0x12345678901ABCDEU;
  std::unique_ptr<FakePhysAddr> phys_addr_;
  std::vector<TRB> contig;
  zx_paddr_t next = 0;
  zx_paddr_t prev = 0;
};

class FakeDevice {
 public:
  FakeDevice() {
    constexpr auto kHcsParams2 = 2 * sizeof(uint32_t);
    constexpr auto kHccParams1 = 4 * sizeof(uint32_t);
    constexpr auto kXecp = 320 * sizeof(uint32_t);
    constexpr auto kOffset = 0 * sizeof(uint32_t);
    constexpr auto kHcsParams1 = 1 * sizeof(uint32_t);
    constexpr auto kOffset1 = 5 * sizeof(uint32_t);
    constexpr auto kOffset2 = 6 * sizeof(uint32_t);
    constexpr auto kUsbCmd = 7 * sizeof(uint32_t);
    constexpr auto kUsbSts = 8 * sizeof(uint32_t);
    constexpr auto kUsbPageSize = 9 * sizeof(uint32_t);
    constexpr uint8_t kCapLength = 0x1c;
    const auto kConfig = CONFIG::Get(kCapLength).addr();
    const auto kCrCr = CRCR::Get(kCapLength).addr();
    const auto kDcbaa = DCBAAP::Get(kCapLength).addr();
    constexpr auto kDoorbellBase = 1024 * sizeof(uint32_t);
    constexpr auto kIman0 = 456 * sizeof(uint32_t);
    constexpr auto kImodi = 457 * sizeof(uint32_t);

    region_.emplace(sizeof(uint32_t), 2048);

    region()[kHcsParams2].SetReadCallback([this] {
      auto params = HCSPARAMS2::Get().FromValue(0);
      params.set_ERST_MAX(4);
      params.set_MAX_SCRATCHPAD_BUFFERS_LOW(max_scratchpad_buffers_low_);
      params.set_MAX_SCRATCHPAD_BUFFERS_HIGH(max_scratchpad_buffers_high_);
      return params.reg_value();
    });

    region()[kHccParams1].SetReadCallback([]() {
      auto params = HCCPARAMS1::Get().FromValue(0);
      params.set_AC64(true);
      params.set_CSZ(true);
      params.set_xECP(320);
      return params.reg_value();
    });

    region()[kXecp].SetReadCallback([=]() {
      auto xecp = (XECP::Get(HCCPARAMS1::Get().FromValue(
                                 static_cast<uint32_t>(region()[4 * sizeof(uint32_t)].Read())))
                       .FromValue(0));
      xecp.set_NEXT(0);
      xecp.set_ID(XECP::UsbLegacySupport);
      if (driver_owned_controller_.load(std::memory_order_relaxed)) {
        xecp.set_reg_value(xecp.reg_value() | 1 << 24);
      } else {
        xecp.set_reg_value(xecp.reg_value() | 1 << 16);
      }
      return xecp.reg_value();
    });

    region()[kXecp].SetWriteCallback([=](uint64_t value) {
      if (value & (1 << 24)) {
        driver_owned_controller_.store(true, std::memory_order_relaxed);
      }
    });
    region()[kOffset].SetReadCallback([=]() { return kCapLength; });

    region()[kHcsParams1].SetReadCallback([=]() {
      HCSPARAMS1 parms = HCSPARAMS1::Get().FromValue(0);
      parms.set_MaxIntrs(max_intrs_);
      parms.set_MaxPorts(4);
      parms.set_MaxSlots(max_slots_);
      return parms.reg_value();
    });

    region()[kOffset1].SetReadCallback([=]() { return 0x1000; });

    region()[kOffset2].SetReadCallback([=]() { return 0x700; });

    region()[kUsbCmd].SetReadCallback([=]() {
      cmd_or_sts_reads_.fetch_add(1, std::memory_order_acq_rel);
      USBCMD cmd = USBCMD::Get(static_cast<uint8_t>(region()[0].Read())).FromValue(0);
      cmd.set_ENABLE(controller_enabled_.load(std::memory_order_acquire));
      cmd.set_EWE(event_wrap_enable_.load(std::memory_order_acquire));
      cmd.set_HSEE(host_system_error_enable_.load(std::memory_order_acquire));
      cmd.set_INTE(irq_enable_.load(std::memory_order_acquire));
      const bool reset_in_progress = hold_reset_pending_.exchange(false, std::memory_order_acq_rel);
      cmd.set_RESET(reset_in_progress ? 1 : 0);
      if (!reset_in_progress && controller_was_reset_.load(std::memory_order_acquire)) {
        reset_observed_clear_.store(true, std::memory_order_release);
      }
      return cmd.reg_value();
    });

    region()[kUsbCmd].SetWriteCallback([=](uint64_t value) {
      usbcmd_writes_.fetch_add(1, std::memory_order_acq_rel);
      USBCMD cmd = USBCMD::Get(static_cast<uint8_t>(region()[0].Read()))
                       .FromValue(static_cast<uint32_t>(value));
      if (cmd.RESET()) {
        reset_observed_clear_.store(false, std::memory_order_release);
        cnr_observed_clear_.store(false, std::memory_order_release);
        if (hold_reset_and_cnr_once_.load(std::memory_order_acquire)) {
          hold_reset_pending_.store(true, std::memory_order_release);
          hold_cnr_pending_.store(true, std::memory_order_release);
        }
        controller_was_reset_.store(true, std::memory_order_release);
      }
      controller_enabled_.store(cmd.ENABLE(), std::memory_order_release);
      event_wrap_enable_.store(cmd.EWE(), std::memory_order_release);
      host_system_error_enable_.store(cmd.HSEE(), std::memory_order_release);
      irq_enable_.store(cmd.INTE(), std::memory_order_release);
    });

    region()[kUsbSts].SetReadCallback([=]() {
      cmd_or_sts_reads_.fetch_add(1, std::memory_order_acq_rel);
      auto sts = USBSTS::Get(kCapLength).FromValue(0);
      sts.set_HCHalted(!controller_enabled_.load(std::memory_order_acquire));
      const bool cnr_in_progress = hold_cnr_pending_.exchange(false, std::memory_order_acq_rel);
      sts.set_CNR(cnr_in_progress ? 1 : 0);
      if (!cnr_in_progress && controller_was_reset_.load(std::memory_order_acquire)) {
        cnr_observed_clear_.store(true, std::memory_order_release);
      }
      return sts.reg_value();
    });

    region()[kUsbPageSize].SetReadCallback([=]() {
      USB_PAGESIZE size = USB_PAGESIZE::Get(kCapLength).FromValue(0);
      size.set_PageSize(1);
      return size.reg_value();
    });

    region()[kConfig].SetReadCallback([=]() {
      CONFIG config = CONFIG::Get(kCapLength).FromValue(0);
      config.set_MaxSlotsEn(slots_enabled_);
      return config.reg_value();
    });

    region()[kConfig].SetWriteCallback([=](uint64_t value) {
      CONFIG config = CONFIG::Get(kCapLength).FromValue(static_cast<uint32_t>(value));
      slots_enabled_ = config.MaxSlotsEn();
    });

    BindSplit64Reg(region(), kCrCr, &crcr_reg_, [this](uint64_t full) {
      crcr_reg_.value = reinterpret_cast<zx_paddr_t>(CRCR::Get(kCapLength).FromValue(full).PTR());
    });
    BindSplit64Reg(region(), kDcbaa, &dcbaa_reg_, [this](uint64_t full) {
      const zx_paddr_t ptr = DCBAAP::Get(kCapLength).FromValue(full).PTR();
      dcbaa_reg_.value = ptr;
      dcbaa_.store(ptr, std::memory_order_release);
    });
    for (size_t i = 0; i <= 64; i++) {
      region()[kDoorbellBase + (i * sizeof(uint32_t))].SetWriteCallback([this, i](uint64_t value) {
        auto buffer = mmio();
        auto bell = DOORBELL::Get(DoorbellOffset::Get().ReadFrom(&buffer), 0)
                        .FromValue(static_cast<uint32_t>(value));
        std::shared_ptr<fit::function<void(uint8_t, uint8_t)>> callback;
        {
          fbl::AutoLock _(&doorbell_callback_lock_);
          callback = doorbell_callback_;
        }
        if (callback && *callback) {
          (*callback)(static_cast<uint8_t>(i), static_cast<uint8_t>(bell.Target()));
        }
      });
    }
    region()[kIman0].SetReadCallback([this] { return iman0_.load(std::memory_order_acquire); });
    region()[kIman0].SetWriteCallback([this](uint64_t value) {
      const uint32_t written = static_cast<uint32_t>(value);
      if ((written & 1u) != 0u) {
        iman0_ip_written_one_.store(true, std::memory_order_release);
      }
      iman0_writes_.fetch_add(1, std::memory_order_acq_rel);
      if (const uint32_t reassert =
              iman0_reassert_once_value_.exchange(0, std::memory_order_acq_rel);
          reassert != 0u) {
        iman0_.store(reassert, std::memory_order_release);
        return;
      }
      StoreImanRw1c(&iman0_, written);
    });
    region()[kImodi].SetWriteCallback([=](uint64_t value) {
      auto buffer = mmio();
      auto imodi = IMODI::Get(RuntimeRegisterOffset::Get().ReadFrom(&buffer), 0)
                       .FromValue(static_cast<uint32_t>(value));
      imodi_ = static_cast<uint16_t>(imodi.MODI());
    });
    for (uint8_t port = 1; port <= kMaxPorts; port++) {
      region()[PORTSC::Get(kCapLength, port).addr()].SetReadCallback([this, port]() {
        if (port_surprise_removed_[port - 1]) {
          return UINT32_MAX;
        }
        return PORTSC::Get(kCapLength, port)
            .FromValue(0)
            .set_PortSpeed(port_speeds_[port - 1])
            .reg_value();
      });
    }

    // Control register
  }

  fdf::MmioBuffer mmio() { return region_->GetMmioBuffer(); }
  fake_mmio::FakeMmioRegRegion& region() { return *region_; }

  void set_irq_signaller(zx::unowned_interrupt signaller) { irq_signaller_ = std::move(signaller); }

  void SetDoorbellCallback(fit::function<void(uint8_t, uint8_t)> callback) {
    auto shared = callback
                      ? std::make_shared<fit::function<void(uint8_t, uint8_t)>>(std::move(callback))
                      : nullptr;
    std::shared_ptr<fit::function<void(uint8_t, uint8_t)>> dropped;
    {
      fbl::AutoLock _(&doorbell_callback_lock_);
      dropped = std::exchange(doorbell_callback_, std::move(shared));
    }
  }

  void set_max_slots(uint8_t max_slots) { max_slots_ = max_slots; }
  void set_max_intrs(uint16_t max_intrs) { max_intrs_ = max_intrs; }

  zx_paddr_t dcbaa_phys() const { return dcbaa_.load(std::memory_order_acquire); }
  bool controller_enabled() const { return controller_enabled_.load(std::memory_order_acquire); }
  bool controller_was_reset() const {
    return controller_was_reset_.load(std::memory_order_acquire);
  }
  void set_hold_reset_and_cnr_once(bool hold) {
    hold_reset_and_cnr_once_.store(hold, std::memory_order_release);
  }
  bool reset_cleared() const { return reset_observed_clear_.load(std::memory_order_acquire); }
  bool cnr_cleared() const { return cnr_observed_clear_.load(std::memory_order_acquire); }
  size_t cmd_or_sts_reads() const { return cmd_or_sts_reads_.load(std::memory_order_acquire); }
  size_t usbcmd_writes() const { return usbcmd_writes_.load(std::memory_order_acquire); }
  void reset_usbcmd_writes() { usbcmd_writes_.store(0, std::memory_order_release); }
  uint32_t iman0() const { return iman0_.load(std::memory_order_acquire); }
  void set_iman0(uint32_t value) { iman0_.store(value, std::memory_order_release); }
  size_t iman0_writes() const { return iman0_writes_.load(std::memory_order_acquire); }
  bool iman0_ip_written_one() const {
    return iman0_ip_written_one_.load(std::memory_order_acquire);
  }
  void set_iman0_reassert_once(uint32_t value) {
    iman0_reassert_once_value_.store(value, std::memory_order_release);
  }
  void reset_iman0_tracking() {
    iman0_writes_.store(0, std::memory_order_release);
    iman0_ip_written_one_.store(false, std::memory_order_release);
    iman0_reassert_once_value_.store(0, std::memory_order_release);
  }
  zx_paddr_t crcr_phys() const { return crcr_reg_.value; }
  uint32_t dcbaa_hi() const { return dcbaa_reg_.hi; }
  uint32_t crcr_hi() const { return crcr_reg_.hi; }
  bool dcbaa_hi_pending() const { return dcbaa_reg_.hi_pending; }
  bool crcr_hi_pending() const { return crcr_reg_.hi_pending; }
  bool dcbaa_wrote_hi_before_lo() const { return dcbaa_reg_.wrote_hi_before_lo; }
  bool crcr_wrote_hi_before_lo() const { return crcr_reg_.wrote_hi_before_lo; }

  void Reset64BitWriteTracking() {
    crcr_reg_.ResetTracking();
    dcbaa_reg_.ResetTracking();
  }

  FakeTRB* crcr() const { return FakeTRB::get(crcr_reg_.value); }

  void set_max_scratchpad_buffers(uint8_t low, uint8_t high) {
    max_scratchpad_buffers_low_ = low;
    max_scratchpad_buffers_high_ = high;
  }

  void set_port_speed(uint8_t port, usb_speed_t speed) {
    if (port >= 1 && port <= kMaxPorts) {
      port_speeds_[port - 1] = speed;
    }
  }

  void set_port_surprise_removed(uint8_t port, bool removed) {
    if (port >= 1 && port <= kMaxPorts) {
      port_surprise_removed_[port - 1] = removed;
    }
  }

  // xHCI Section 5.5.2.1: IMAN.IP (bit 0) is RW1C (write 1 clears, write 0 preserves).
  static void StoreImanRw1c(std::atomic<uint32_t>* reg, uint32_t written) {
    uint32_t expected = reg->load(std::memory_order_acquire);
    uint32_t next;
    do {
      next = (written & ~1u) | (expected & ~written & 1u);
    } while (!reg->compare_exchange_weak(expected, next, std::memory_order_acq_rel,
                                         std::memory_order_acquire));
  }

 private:
  static constexpr uint8_t kMaxPorts = 4;
  std::optional<fake_mmio::FakeMmioRegRegion> region_;
  zx::unowned_interrupt irq_signaller_;
  std::atomic<bool> driver_owned_controller_{false};
  std::atomic<bool> controller_enabled_{false};
  std::atomic<bool> controller_was_reset_{false};
  std::atomic<bool> hold_reset_and_cnr_once_{false};
  std::atomic<bool> hold_reset_pending_{false};
  std::atomic<bool> hold_cnr_pending_{false};
  std::atomic<bool> reset_observed_clear_{false};
  std::atomic<bool> cnr_observed_clear_{false};
  std::atomic<size_t> cmd_or_sts_reads_{0};
  std::atomic<size_t> usbcmd_writes_{0};
  std::atomic<bool> event_wrap_enable_{false};
  std::atomic<bool> irq_enable_{false};
  std::atomic<bool> host_system_error_enable_{false};
  std::atomic<uint32_t> iman0_{0};
  std::atomic<size_t> iman0_writes_{0};
  std::atomic<bool> iman0_ip_written_one_{false};
  std::atomic<uint32_t> iman0_reassert_once_value_{0};
  uint8_t max_slots_ = 32;
  uint16_t max_intrs_ = 1;
  uint8_t max_scratchpad_buffers_low_ = 1;
  uint8_t max_scratchpad_buffers_high_ = 0;
  usb_speed_t port_speeds_[kMaxPorts] = {};
  bool port_surprise_removed_[kMaxPorts] = {};
  uint32_t slots_enabled_ = 0;
  Split64Reg crcr_reg_;
  Split64Reg dcbaa_reg_;
  std::atomic<zx_paddr_t> dcbaa_ = 0;
  uint16_t imodi_;
  fbl::Mutex doorbell_callback_lock_;
  std::shared_ptr<fit::function<void(uint8_t, uint8_t)>> doorbell_callback_
      __TA_GUARDED(doorbell_callback_lock_);
};

struct FakeUsbDevice {
  uint32_t device_id;
  uint32_t hub_id;
  usb_speed_t speed;
  bool fake_root_hub;
};

class FakeUsbBus : public fidl::Server<fuchsia_hardware_usb_hci::UsbHciInterface> {
 public:
  FakeUsbBus() = default;

  void Bind(async_dispatcher_t* dispatcher,
            fidl::ServerEnd<fuchsia_hardware_usb_hci::UsbHciInterface> server_end) {
    bindings_.AddBinding(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  // Closes any stalled AddDevice completer and active server bindings. Returns true if bindings
  // were active (in which case |on_empty| will fire once async teardown closes all channels).
  bool CloseAll(fit::closure on_empty = nullptr, zx_status_t epitaph = ZX_ERR_PEER_CLOSED) {
    if (stalled_add_completer_.has_value()) {
      stalled_add_completer_->Close(epitaph);
      stalled_add_completer_.reset();
    }

    if (on_empty) {
      bindings_.set_empty_set_handler(std::move(on_empty));
    }

    const bool had_bindings = bindings_.CloseAll(epitaph);
    if (!had_bindings) {
      bindings_.set_empty_set_handler(nullptr);
    }
    return had_bindings;
  }

  void reset() { sync_completion_reset(&completion_); }

  void wait() { sync_completion_wait(&completion_, ZX_TIME_INFINITE); }

  void reset_remove() { sync_completion_reset(&remove_completion_); }

  void wait_for_remove() { sync_completion_wait(&remove_completion_, ZX_TIME_INFINITE); }

  void set_max_slots(uint32_t max_slots) { max_slots_ = max_slots; }

  void set_stall_add_device(uint32_t device_id, std::shared_ptr<libsync::Completion> entered) {
    fbl::AutoLock _(&hook_lock_);
    stall_add_device_id_ = device_id;
    stall_add_entered_ = std::move(entered);
  }
  void clear_stall_add_device() {
    std::shared_ptr<libsync::Completion> dropped;
    {
      fbl::AutoLock _(&hook_lock_);
      stall_add_device_id_.reset();
      dropped = std::move(stall_add_entered_);
    }
  }

  using AddDeviceHook = fit::function<std::optional<zx_status_t>(uint32_t, uint32_t, usb_speed_t)>;
  void set_add_device_hook(AddDeviceHook hook) {
    auto shared = std::make_shared<AddDeviceHook>(std::move(hook));
    fbl::AutoLock _(&hook_lock_);
    add_device_hook_ = std::move(shared);
  }
  void clear_add_device_hook() {
    std::shared_ptr<AddDeviceHook> dropped;
    {
      fbl::AutoLock _(&hook_lock_);
      dropped = std::move(add_device_hook_);
    }
  }

  void AddDevice(AddDeviceRequest& request, AddDeviceCompleter::Sync& completer) override {
    const uint32_t device_id = request.device_id();
    const uint32_t hub_id = request.hub_id();
    const usb_speed_t speed = static_cast<usb_speed_t>(request.speed());

    std::shared_ptr<AddDeviceHook> hook;
    std::shared_ptr<libsync::Completion> stall_entered;
    bool should_stall = false;
    {
      fbl::AutoLock _(&hook_lock_);
      if (stall_add_device_id_.has_value() && *stall_add_device_id_ == device_id) {
        should_stall = true;
        stall_entered = stall_add_entered_;
      } else {
        hook = add_device_hook_;
      }
    }

    // Hold the async completer without blocking the server dispatcher so tests can close the
    // channel while AddDevice is in flight.
    if (should_stall) {
      stalled_add_completer_ = completer.ToAsync();
      if (stall_entered) {
        stall_entered->Signal();
      }
      return;
    }

    if (hook && *hook) {
      if (std::optional<zx_status_t> status = (*hook)(device_id, hub_id, speed);
          status.has_value()) {
        completer.Reply(zx::make_result(*status));
        sync_completion_signal(&completion_);
        return;
      }
    }

    FakeUsbDevice fake_device;
    fake_device.device_id = device_id;
    fake_device.hub_id = hub_id;
    fake_device.speed = speed;
    fake_device.fake_root_hub = device_id >= max_slots_;
    {
      fbl::AutoLock _(&devices_lock_);
      devices_[device_id] = fake_device;
    }

    completer.Reply(zx::ok());
    sync_completion_signal(&completion_);
  }

  void set_strict_remove(bool strict) { strict_remove_.store(strict, std::memory_order_release); }
  using RemoveDeviceHook = fit::function<std::optional<zx_status_t>(uint32_t)>;
  void set_remove_device_hook(RemoveDeviceHook hook) {
    auto shared = std::make_shared<RemoveDeviceHook>(std::move(hook));
    fbl::AutoLock _(&hook_lock_);
    remove_device_hook_ = std::move(shared);
  }
  void clear_remove_device_hook() {
    std::shared_ptr<RemoveDeviceHook> dropped;
    {
      fbl::AutoLock _(&hook_lock_);
      dropped = std::move(remove_device_hook_);
    }
  }
  size_t remove_device_calls() const {
    return remove_device_calls_.load(std::memory_order_acquire);
  }
  void reset_remove_device_calls() { remove_device_calls_.store(0, std::memory_order_release); }

  void RemoveDevice(RemoveDeviceRequest& request, RemoveDeviceCompleter::Sync& completer) override {
    const uint32_t device_id = request.device_id();
    remove_device_calls_.fetch_add(1, std::memory_order_acq_rel);

    std::shared_ptr<RemoveDeviceHook> hook;
    {
      fbl::AutoLock _(&hook_lock_);
      hook = remove_device_hook_;
    }

    bool erased = false;
    {
      fbl::AutoLock _(&devices_lock_);
      erased = devices_.erase(device_id) > 0;
    }

    zx_status_t reply_status = ZX_OK;
    if (hook && *hook) {
      if (std::optional<zx_status_t> status = (*hook)(device_id); status.has_value()) {
        reply_status = *status;
      }
    } else if (strict_remove_.load(std::memory_order_acquire) && !erased) {
      reply_status = ZX_ERR_BAD_STATE;
    }

    completer.Reply(zx::make_result(reply_status));
    sync_completion_signal(&remove_completion_);
  }

  void ResetPort(ResetPortRequest& request, ResetPortCompleter::Sync& completer) override {
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
  }

  void ReinitializeDevice(ReinitializeDeviceRequest& request,
                          ReinitializeDeviceCompleter::Sync& completer) override {
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
  }

  std::map<uint32_t, FakeUsbDevice> devices() const {
    fbl::AutoLock _(&devices_lock_);
    return devices_;
  }

 private:
  uint32_t max_slots_ = 32;
  std::atomic<bool> strict_remove_{false};
  std::atomic<size_t> remove_device_calls_{0};
  fbl::Mutex hook_lock_;
  std::optional<uint32_t> stall_add_device_id_ __TA_GUARDED(hook_lock_);
  std::shared_ptr<libsync::Completion> stall_add_entered_ __TA_GUARDED(hook_lock_);
  std::shared_ptr<AddDeviceHook> add_device_hook_ __TA_GUARDED(hook_lock_);
  std::shared_ptr<RemoveDeviceHook> remove_device_hook_ __TA_GUARDED(hook_lock_);
  mutable fbl::Mutex devices_lock_;
  std::map<uint32_t, FakeUsbDevice> devices_ __TA_GUARDED(devices_lock_);
  sync_completion_t completion_;
  sync_completion_t remove_completion_;
  std::optional<AddDeviceCompleter::Async> stalled_add_completer_;
  fidl::ServerBindingGroup<fuchsia_hardware_usb_hci::UsbHciInterface> bindings_;
};

namespace {

class FakeUsbPhy : public fidl::Server<fuchsia_hardware_usb_phy::UsbPhy> {
 public:
  struct Event {
    bool connected = false;
    bool has_wake_lease = false;
    bool controller_was_reset = false;
    bool reset_cleared = false;
    bool cnr_cleared = false;
    bool controller_enabled = false;
    bool dcbaa_programmed = false;
  };

  explicit FakeUsbPhy(const FakeDevice* fake_device) : fake_device_(fake_device) {}

  void ConnectStatusChanged(ConnectStatusChangedRequest& request,
                            ConnectStatusChangedCompleter::Sync& completer) override {
    events_.push_back(Event{
        .connected = request.connected(),
        .has_wake_lease = request.wake_lease().is_valid(),
        .controller_was_reset = fake_device_->controller_was_reset(),
        .reset_cleared = fake_device_->reset_cleared(),
        .cnr_cleared = fake_device_->cnr_cleared(),
        .controller_enabled = fake_device_->controller_enabled(),
        .dcbaa_programmed = fake_device_->dcbaa_phys() != 0,
    });
    if (close_on_connect_status_.has_value()) {
      completer.Close(*close_on_connect_status_);
      return;
    }
    if (connect_status_result_ != ZX_OK) {
      completer.Reply(fit::error(connect_status_result_));
      return;
    }
    completer.Reply(fit::ok());
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_usb_phy::UsbPhy> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

  fuchsia_hardware_usb_phy::Service::InstanceHandler GetInstanceHandler(
      async_dispatcher_t* dispatcher) {
    bindings_.set_empty_set_handler([empty = bindings_empty_] { empty->Signal(); });
    return fuchsia_hardware_usb_phy::Service::InstanceHandler({
        .device = bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure),
    });
  }

  void set_connect_status_result(zx_status_t status) { connect_status_result_ = status; }
  void set_close_on_connect_status(zx_status_t epitaph) { close_on_connect_status_ = epitaph; }
  const std::vector<Event>& events() const { return events_; }
  size_t binding_count() const { return bindings_.size(); }
  std::shared_ptr<libsync::Completion> bindings_empty() const { return bindings_empty_; }

 private:
  const FakeDevice* fake_device_;
  zx_status_t connect_status_result_ = ZX_OK;
  std::optional<zx_status_t> close_on_connect_status_;
  std::vector<Event> events_;
  std::shared_ptr<libsync::Completion> bindings_empty_ = std::make_shared<libsync::Completion>();
  fidl::ServerBindingGroup<fuchsia_hardware_usb_phy::UsbPhy> bindings_;
};

}  // namespace

class XhciTestEnvironment : fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    device_server_.Initialize(component::kDefaultInstance);
    EXPECT_OK(
        device_server_.Serve(fdf::Dispatcher::GetCurrent()->async_dispatcher(), &to_driver_vfs));

    fdf_fake::FakePDev::Config config;
    config.mmios[0] = fake_device_.mmio();
    irqs_.clear();
    for (uint16_t i = 0; i < irq_count_; ++i) {
      config.irqs[i] = {};
      EXPECT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &config.irqs[i]));
      irqs_.push_back(config.irqs[i].borrow());
    }
    fake_device_.set_irq_signaller(config.irqs[0].borrow());
    config.use_fake_bti = true;
    if (irq_count_ > 1) {
      config.device_info = fdf::PDev::DeviceInfo{
          .mmio_count = 1,
          .irq_count = irq_count_,
          .bti_count = 1,
      };
    }
    pdev_server_.SetConfig(std::move(config));
    zx::result pdev_res = to_driver_vfs.AddService<fuchsia_hardware_platform_device::Service>(
        pdev_server_.GetInstanceHandler(fdf::Dispatcher::GetCurrent()->async_dispatcher()), "pdev");
    if (pdev_res.is_error() || !serve_phy_) {
      return pdev_res;
    }
    return to_driver_vfs.AddService<fuchsia_hardware_usb_phy::Service>(
        fake_phy_.GetInstanceHandler(fdf::Dispatcher::GetCurrent()->async_dispatcher()), "xhci");
  }

  void set_serve_phy(bool serve) { serve_phy_ = serve; }
  void set_irq_count(uint16_t count) {
    ZX_ASSERT(count >= 1);
    irq_count_ = count;
  }
  zx::unowned_interrupt irq(size_t index) const { return zx::unowned_interrupt(irqs_.at(index)); }
  FakeDevice& fake_device() { return fake_device_; }
  FakeUsbPhy& fake_phy() { return fake_phy_; }

 private:
  bool serve_phy_ = true;
  uint16_t irq_count_ = 1;
  std::vector<zx::unowned_interrupt> irqs_;
  compat::DeviceServer device_server_;
  fdf_fake::FakePDev pdev_server_;
  FakeDevice fake_device_;
  FakeUsbPhy fake_phy_{&fake_device_};
};

class XhciTestConfig final {
 public:
  using DriverType = usb_xhci::UsbXhci;
  using EnvironmentType = XhciTestEnvironment;
};

using TestRequest = usb::CallbackRequest<sizeof(max_align_t)>;
class XhciHarness : public ::testing::Test {
 public:
  XhciHarness() { driver_test_.emplace(); }
  explicit XhciHarness(std::nullopt_t) {}

  FakeTRB* CreateTRB() __TA_EXCLUDES(trbs_lock_) {
    fbl::AutoLock _(&trbs_lock_);
    auto it = trbs_.insert(trbs_.end(), std::make_unique<FakeTRB>());
    (*it)->control = 0;
    (*it)->ptr = 0;
    (*it)->status = 0;
    return it->get();
  }

  FakeTRB* CreateTRBs(size_t count) __TA_EXCLUDES(trbs_lock_) {
    fbl::AutoLock _(&trbs_lock_);
    auto it = trbs_.insert(trbs_.end(), std::make_unique<FakeTRB>());
    (*it)->control = 0;
    (*it)->ptr = 0;
    (*it)->status = 0;
    (*it)->contig.resize(count);
    return it->get();
  }

  FakeTRB* FindTRBContainer(const TRB* ptr) __TA_EXCLUDES(trbs_lock_) {
    const uintptr_t addr = reinterpret_cast<uintptr_t>(ptr);
    FakeTRB* fallback = nullptr;
    fbl::AutoLock _(&trbs_lock_);
    for (const auto& entry : trbs_) {
      const uintptr_t base = reinterpret_cast<uintptr_t>(static_cast<const TRB*>(entry.get()));
      if (addr == base) {
        return entry.get();
      }
      if (!entry->contig.empty() && addr == reinterpret_cast<uintptr_t>(entry->contig.data())) {
        return entry.get();
      }
      if (fallback != nullptr) {
        continue;
      }
      if (addr == base + sizeof(TRB)) {
        fallback = entry.get();
        continue;
      }
      if (!entry->contig.empty()) {
        const uintptr_t contig_begin = reinterpret_cast<uintptr_t>(entry->contig.data());
        const uintptr_t contig_end = contig_begin + (entry->contig.size() * sizeof(TRB));
        if (addr >= contig_begin && addr <= contig_end) {
          fallback = entry.get();
        }
      }
    }
    return fallback;
  }

  FakeTRB* FindTRBByPhys(zx_paddr_t phys) __TA_EXCLUDES(trbs_lock_) {
    fbl::AutoLock _(&trbs_lock_);
    for (const auto& entry : trbs_) {
      if (entry->phys() == phys) {
        return entry.get();
      }
    }
    return nullptr;
  }

  size_t GetMaxDeviceCount() { return driver_test().driver()->UsbHciGetMaxDeviceCount(); }

  static void QueueRequestOn(TestRequest request, UsbXhci* xhci) {
    static const usb_protocol_ops_t ops = {
        .request_queue = [](void* ctx, usb_request_t* usb_request,
                            const usb_request_complete_callback_t* complete_cb) {
          auto* driver = static_cast<UsbXhci*>(ctx);
          driver->UsbHciRequestQueue(usb_request, complete_cb);
        },
    };
    usb_protocol_t proto = {
        .ops = &ops,
        .ctx = xhci,
    };
    ddk::UsbProtocolClient client(&proto);
    TestRequest::Queue(std::move(request), client);
  }

  void RequestQueue(TestRequest request, UsbXhci* xhci = nullptr) {
    QueueRequestOn(std::move(request), xhci ? xhci : driver_test().driver());
  }

  template <typename Callback>
  zx_status_t AllocateRequest(std::optional<TestRequest>* request, uint32_t device_id,
                              uint64_t data_size, uint8_t endpoint, Callback callback,
                              UsbXhci* xhci = nullptr) {
    UsbXhci* driver = xhci ? xhci : driver_test().driver();
    zx_status_t result = TestRequest::Alloc(request, data_size, endpoint,
                                            driver->UsbHciGetRequestSize(), std::move(callback));
    if (result != ZX_OK || !request->has_value()) {
      return result != ZX_OK ? result : ZX_ERR_INTERNAL;
    }
    TestRequest& allocated = request->value();
    void* virt;
    allocated.Mmap(&virt);
    static_assert(sizeof(uint64_t) == sizeof(void*));
    const size_t page_size = zx_system_get_page_size();
    size_t phys_count = fbl::round_up(data_size, page_size) / page_size;
    // Need to use malloc for compatibility with the C ABI (which will eventually call free)
    zx_paddr_t* phys_list = static_cast<zx_paddr_t*>(malloc(sizeof(zx_paddr_t) * phys_count));
    if (phys_count > 0 && phys_list == nullptr) {
      return ZX_ERR_NO_MEMORY;
    }
    for (size_t i = 0; i < phys_count; i++) {
      auto trb = CreateTRB();
      // Keep consecutive fake physical addresses non-contiguous so phys_iter does not
      // coalesce distinct pages if two FakePhysAddr heap allocations land one page apart.
      while (i > 0 && trb->phys() == phys_list[i - 1] + page_size) {
        trb = CreateTRB();
      }
      trb->ptr = reinterpret_cast<uint64_t>(virt) + (page_size * i);
      phys_list[i] = trb->phys();
    }
    allocated.request()->phys_count = phys_count;
    allocated.request()->phys_list = phys_list;
    allocated.request()->header.device_id = device_id;
    return ZX_OK;
  }

  struct RequestOutcome {
    std::atomic<zx_status_t> status{ZX_ERR_INTERNAL};
    std::atomic<zx_off_t> actual{1};
    std::atomic<bool> completed{false};
    // Stored here so the TestRequest completion closure fits in its
    // sizeof(max_align_t) inline storage; cleared once invoked.
    fit::function<void()> on_complete;
  };

  static bool IsMutexUnlocked(fbl::Mutex& mutex) {
    // Probe the mutex from another thread so C11 mtx_trylock is never invoked
    // on the thread that holds the non-recursive mutex.
    int trylock_rc = thrd_error;
    std::thread probe([&]() __TA_NO_THREAD_SAFETY_ANALYSIS {
      trylock_rc = mtx_trylock(mutex.GetInternal());
      if (trylock_rc == thrd_success) {
        mtx_unlock(mutex.GetInternal());
      }
    });
    probe.join();
    return trylock_rc == thrd_success;
  }

  void QueueTrackedSlotRequest(uint8_t slot, uint8_t ep_address,
                               std::shared_ptr<RequestOutcome>* out, UsbXhci* xhci = nullptr,
                               fit::function<void()> on_complete = nullptr) {
    ASSERT_NE(slot, 0u);
    auto outcome = std::make_shared<RequestOutcome>();
    outcome->on_complete = std::move(on_complete);
    std::optional<TestRequest> req;
    ASSERT_OK(AllocateRequest(
        &req, UsbXhci::SlotIdToDeviceId(slot), 8, ep_address,
        [outcome](TestRequest completed_req) {
          if (fit::function<void()> cb = std::exchange(outcome->on_complete, nullptr)) {
            cb();
          }
          outcome->status.store(completed_req.request()->response.status,
                                std::memory_order_release);
          outcome->actual.store(completed_req.request()->response.actual,
                                std::memory_order_release);
          outcome->completed.store(true, std::memory_order_release);
        },
        xhci));
    ASSERT_TRUE(req.has_value());
    RequestQueue(std::move(*req), xhci);
    ASSERT_FALSE(outcome->completed.load(std::memory_order_acquire));
    *out = std::move(outcome);
  }

  void QueueTrackedEp0Request(uint8_t slot, std::shared_ptr<RequestOutcome>* out,
                              UsbXhci* xhci = nullptr,
                              fit::function<void()> on_complete = nullptr) {
    QueueTrackedSlotRequest(slot, 0, out, xhci, std::move(on_complete));
  }

  uint64_t GetBtiPmoCount() {
    zx_info_bti_t info{};
    EXPECT_OK(
        driver_test().driver()->bti().get_info(ZX_INFO_BTI, &info, sizeof(info), nullptr, nullptr));
    return info.pmo_count;
  }

  // Binds |out_ep| to |state|'s EP0 and registers one page as VMO 1. Pass a
  // non-null |binding_state| to retain a DeviceState ref in binding_refs_; pass
  // nullptr only when |state| is uninstalled so Endpoint::Connect()'s fallback
  // lookup cannot silently pin another DeviceState (keeping the Endpoint
  // binding live across ~DeviceState() to exercise the registered-VMO path as
  // defense in depth).
  void ConnectAndRegisterEp0Vmo(const fbl::RefPtr<DeviceState>& state,
                                fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint>* out_ep,
                                fbl::RefPtr<DeviceState> binding_state = nullptr) {
    if (!binding_state) {
      ASSERT_EQ(driver_test().driver()->GetDeviceState(state->device_id()), nullptr);
    }
    auto [client_end, server_end] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    {
      fbl::AutoLock _(&state->transaction_lock());
      ASSERT_OK(state->GetEndpoint().Connect(driver_test().driver()->dispatcher(),
                                             std::move(server_end), std::move(binding_state)));
    }
    *out_ep = fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint>(std::move(client_end));
    const uint32_t page_size = zx_system_get_page_size();
    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
      std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
      vmo_info.emplace_back(
          std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(1).size(page_size)));
      auto reg_res = (*out_ep)->RegisterVmos({std::move(vmo_info)});
      ASSERT_TRUE(reg_res.is_ok());
      ASSERT_EQ(reg_res->vmos().size(), 1u);
    }));
    // Propagate any fatal failure from the background dispatcher onto the test
    // thread so callers' ASSERT_NO_FATAL_FAILURE(...) bails out immediately.
    ASSERT_FALSE(HasFatalFailure());
  }

  uint8_t AllocateSlot() {
    fbl::AutoLock _(&slot_lock_);
    if (slot_freelist_.empty()) {
      slot_id_++;
      return slot_id_;
    }
    uint8_t retval = slot_freelist_.back();
    slot_freelist_.pop_back();
    return retval;
  }

  void FreeSlot(uint8_t slot) {
    fbl::AutoLock _(&slot_lock_);
    slot_freelist_.push_back(slot);
  }

  FakeUsbDevice ConnectDevice(uint8_t port, usb_speed_t speed) {
    std::optional<HubInfo> hub;
    uint8_t slot = AllocateSlot();
    driver_test().RunInEnvironmentTypeContext(
        [port, speed](XhciTestEnvironment& env) { env.fake_device().set_port_speed(port, speed); });
    {
      fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
      driver_test().driver()->GetPortState(port).is_connected = true;
      driver_test().driver()->GetPortState(port).link_active = true;
      driver_test().driver()->GetPortState(port).slot_id = slot;
    }
    driver_test().driver()->SetDeviceInformation(slot, port, hub);
    driver_test().driver()->AddressDeviceCommand(slot, port, hub, true);
    bus_.reset();
    driver_test().driver()->DeviceOnline(slot, port, speed);
    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([this]() { bus_.wait(); }));
    return bus_.devices().at(slot - 1);
  }

  // Runs DeviceOffline(slot) to completion on interrupter 0's executor. FakeUsbBus::wait_for_remove
  // signals after FakeUsbBus::RemoveDevice replies, before PostCallback on
  // ddk_interaction_dispatcher_ invokes bridge.completer.complete_ok(), so pumping RunUntilIdle()
  // until the outer DeviceOffline promise resolves ensures any chained continuations (such as
  // DisableSlotCommand) have finished.
  void RunDeviceOffline(uint32_t slot) {
    bus_.reset_remove();
    auto offline_completed = std::make_shared<libsync::Completion>();
    UsbXhci* xhci = driver_test().driver();
    xhci->ScheduleTask(0,
                       xhci->DeviceOffline(slot)
                           .then([offline_completed](fpromise::result<void, zx_status_t>& result) {
                             offline_completed->Signal();
                             return result;
                           })
                           .box());
    xhci->RunUntilIdle();
    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([this] { bus_.wait_for_remove(); }));
    const zx::time deadline = zx::deadline_after(zx::sec(30));
    while (!offline_completed->signaled()) {
      ASSERT_LT(zx::clock::get_monotonic(), deadline)
          << "Timed out waiting for DeviceOffline(" << slot << ") to complete";
      xhci->RunUntilIdle();
      if (!offline_completed->signaled()) {
        zx::nanosleep(zx::deadline_after(zx::usec(50)));
      }
    }
  }

  void EnableEndpoint(uint32_t device_id, uint8_t ep_num, bool is_in_endpoint) {
    usb_endpoint_descriptor_t ep_desc = {};
    ep_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
    ep_desc.b_endpoint_address = ep_num | (is_in_endpoint ? 0x80 : 0);
    driver_test().driver()->UsbHciEnableEndpoint(device_id, &ep_desc, nullptr);
  }

  zx_status_t CompleteCommand(TRB* trb, CommandCompletionEvent* event) {
    std::unique_ptr<TRBContext> context;
    zx_status_t status = driver_test().driver()->GetCommandRing()->CompleteTRB(trb, &context);
    if (status != ZX_OK) {
      return status;
    }
    context->completer->complete_ok(event);
    return ZX_OK;
  }

  void SetDoorbellListener(fit::function<void(uint8_t, uint8_t)> listener) {
    driver_test().RunInEnvironmentTypeContext([&](XhciTestEnvironment& env) {
      env.fake_device().SetDoorbellCallback(std::move(listener));
    });
  }

  void SetEnumerateDeviceListener(
      fit::function<void(uint8_t, const std::optional<HubInfo>&)> listener) {
    enumerate_device_listener_ = std::move(listener);
  }

  void OnEnumerateDevice(uint8_t port, const std::optional<HubInfo>& hub_info) {
    if (enumerate_device_listener_) {
      enumerate_device_listener_(port, hub_info);
    }
  }

  using PostDelayedTaskHook =
      fit::function<std::optional<zx_status_t>(uint16_t, zx::time, fit::closure)>;
  void SetPostDelayedTaskHook(PostDelayedTaskHook hook) {
    auto shared = std::make_shared<PostDelayedTaskHook>(std::move(hook));
    {
      fbl::AutoLock _(&post_delayed_task_lock_);
      std::swap(post_delayed_task_hook_, shared);
    }
  }
  void ClearPostDelayedTaskHook() {
    std::shared_ptr<PostDelayedTaskHook> dropped;
    {
      fbl::AutoLock _(&post_delayed_task_lock_);
      dropped = std::move(post_delayed_task_hook_);
    }
  }
  std::optional<zx_status_t> OnPostDelayedTask(uint16_t interrupter, zx::time deadline,
                                               fit::closure task) {
    std::shared_ptr<PostDelayedTaskHook> hook;
    {
      fbl::AutoLock _(&post_delayed_task_lock_);
      hook = post_delayed_task_hook_;
    }
    if (!hook || !*hook) {
      return std::nullopt;
    }
    return (*hook)(interrupter, deadline, std::move(task));
  }

  FakeTRB* crcr_next() {
    return FakeTRB::get(driver_test().RunInEnvironmentTypeContext<zx_paddr_t>(
        [](XhciTestEnvironment& env) { return env.fake_device().crcr()->next; }));
  }

  ~XhciHarness() override {
    fbl::AutoLock _(&trbs_lock_);
    trbs_.clear();
  }

  fdf_testing::ForegroundDriverTest<XhciTestConfig>& driver_test() {
    ZX_ASSERT(driver_test_.has_value());
    return *driver_test_;
  }

  void set_fail_interrupter_start_index(int index) {
    fail_interrupter_start_index_.store(index, std::memory_order_release);
  }
  int fail_interrupter_start_index() const {
    return fail_interrupter_start_index_.load(std::memory_order_acquire);
  }
  void RecordInterrupterStarted(uint16_t index) {
    if (index < 32) {
      started_interrupters_mask_.fetch_or(1u << index, std::memory_order_release);
    }
  }
  uint32_t started_interrupters_mask() const {
    return started_interrupters_mask_.load(std::memory_order_acquire);
  }

 protected:
  template <typename T>
  class ScopedControl {
   public:
    ScopedControl(std::shared_ptr<T> ctrl, fit::deferred_callback cleanup)
        : ctrl_(std::move(ctrl)), cleanup_(std::move(cleanup)) {}

    T* get() const { return ctrl_.get(); }
    T* operator->() const { return ctrl_.get(); }

   private:
    std::shared_ptr<T> ctrl_;
    fit::deferred_callback cleanup_;
  };

  class HaltStatusControl {
   public:
    static constexpr size_t kHoldUnhalted = std::numeric_limits<size_t>::max();

    explicit HaltStatusControl(size_t initial_unhalted_reads)
        : unhalted_reads_remaining_(initial_unhalted_reads) {}

    void AllowHaltAfterReads(size_t unhalted_reads = 0) {
      fbl::AutoLock _(&lock_);
      wait_entry_xhci_ = nullptr;
      wait_entry_observed_ = false;
      unhalted_reads_remaining_ = unhalted_reads;
    }

    // Holds HCHalted == 0 until WaitForControllerHalt() enters its poll loop (incrementing
    // HaltPollEntriesForTesting() past |polls_before|), then returns 0 for
    // |unhalted_reads_after_entry| reads and 1 on the next while-loop read (before kHaltTimeout is
    // checked, making the transition immune to wall-clock preemption while failing if the poll
    // loop is bypassed).
    void AllowHaltAfterPollEntry(UsbXhci* xhci, uint32_t polls_before,
                                 size_t unhalted_reads_after_entry = 0) {
      fbl::AutoLock _(&lock_);
      unhalted_reads_remaining_ = unhalted_reads_after_entry;
      wait_entry_baseline_ = polls_before;
      wait_entry_observed_ = false;
      wait_entry_xhci_ = xhci;
    }

    bool OnRead() {
      fbl::AutoLock _(&lock_);
      if (wait_entry_xhci_ != nullptr && !wait_entry_observed_) {
        if (wait_entry_xhci_->HaltPollEntriesForTesting() <= wait_entry_baseline_) {
          return false;
        }
        wait_entry_observed_ = true;
        wait_entry_xhci_ = nullptr;
      }
      if (unhalted_reads_remaining_ != kHoldUnhalted && unhalted_reads_remaining_ > 0) {
        --unhalted_reads_remaining_;
        return false;
      }
      return unhalted_reads_remaining_ == 0;
    }

    bool wait_entry_observed() const {
      fbl::AutoLock _(&lock_);
      return wait_entry_observed_;
    }

    size_t unhalted_reads_remaining() const {
      fbl::AutoLock _(&lock_);
      return unhalted_reads_remaining_;
    }

   private:
    mutable fbl::Mutex lock_;
    size_t unhalted_reads_remaining_ __TA_GUARDED(lock_);
    UsbXhci* wait_entry_xhci_ __TA_GUARDED(lock_) = nullptr;
    uint32_t wait_entry_baseline_ __TA_GUARDED(lock_) = 0;
    bool wait_entry_observed_ __TA_GUARDED(lock_) = false;
  };

  template <typename DriverTest>
  static ScopedControl<HaltStatusControl> InstallHaltStatusControlOn(
      DriverTest& dt, size_t initial_unhalted_reads = HaltStatusControl::kHoldUnhalted) {
    constexpr auto kUsbSts = 8 * sizeof(uint32_t);
    constexpr uint8_t kCapLength = 0x1c;
    auto ctrl = std::make_shared<HaltStatusControl>(initial_unhalted_reads);
    dt.RunInEnvironmentTypeContext([ctrl](XhciTestEnvironment& env) {
      env.fake_device().region()[kUsbSts].SetReadCallback([ctrl] {
        auto sts = USBSTS::Get(kCapLength).FromValue(0);
        sts.set_HCHalted(ctrl->OnRead() ? 1 : 0);
        return sts.reg_value();
      });
    });
    return ScopedControl<HaltStatusControl>(
        ctrl, fit::defer_callback([ctrl] { ctrl->AllowHaltAfterReads(0); }));
  }

  template <typename DriverTest>
  static void SetControllerEnabledOn(DriverTest& dt, bool enabled) {
    const uint8_t cap_length = dt.driver()->CapLength();
    dt.RunInEnvironmentTypeContext([cap_length, enabled](XhciTestEnvironment& env) {
      fdf::MmioBuffer mmio = env.fake_device().mmio();
      USBCMD::Get(cap_length).ReadFrom(&mmio).set_ENABLE(enabled ? 1 : 0).WriteTo(&mmio);
    });
  }

  class UnhaltedDeathTestControl {
   public:
    void EnterDeathChild() { in_death_child_.store(true, std::memory_order_release); }

    void AllowHalt() { allow_halt_.store(true, std::memory_order_release); }

    bool in_death_child() const { return in_death_child_.load(std::memory_order_acquire); }

    bool allow_halt() const { return allow_halt_.load(std::memory_order_acquire); }

    bool TryClaimSentinel() { return !sentinel_logged_.exchange(true, std::memory_order_acq_rel); }

   private:
    std::atomic<bool> allow_halt_{false};
    std::atomic<bool> in_death_child_{false};
    std::atomic<bool> sentinel_logged_{false};
  };

  template <typename DriverTest>
  static ScopedControl<UnhaltedDeathTestControl> InstallUnhaltedDeathTestControlOn(
      DriverTest& dt, UsbXhci* xhci, std::string_view sentinel,
      fit::function<bool()> should_exit = {}, fit::function<bool()> can_log_sentinel = {}) {
    constexpr auto kUsbSts = 8 * sizeof(uint32_t);
    constexpr uint8_t kCapLength = 0x1c;
    const uint32_t polls_before = xhci->HaltPollEntriesForTesting();
    auto ctrl = std::make_shared<UnhaltedDeathTestControl>();
    dt.RunInEnvironmentTypeContext([ctrl, xhci, polls_before, sentinel = std::string(sentinel),
                                    should_exit = std::move(should_exit),
                                    can_log_sentinel = std::move(can_log_sentinel)](
                                       XhciTestEnvironment& env) mutable {
      env.fake_device().region()[kUsbSts].SetReadCallback(
          [ctrl, xhci, polls_before, sentinel = std::move(sentinel),
           should_exit = std::move(should_exit), can_log_sentinel = std::move(can_log_sentinel)] {
            if (ctrl->in_death_child()) {
              if (should_exit && should_exit()) {
                _exit(0);
              }
              if (xhci->HaltPollEntriesForTesting() > polls_before &&
                  (!can_log_sentinel || can_log_sentinel()) && ctrl->TryClaimSentinel()) {
                std::println(stderr, "{}", sentinel);
                fflush(stderr);
              }
            }
            auto sts = USBSTS::Get(kCapLength).FromValue(0);
            sts.set_HCHalted(ctrl->allow_halt() ? 1 : 0);
            return sts.reg_value();
          });
    });
    return ScopedControl<UnhaltedDeathTestControl>(
        ctrl, fit::defer_callback([ctrl] { ctrl->AllowHalt(); }));
  }

  // Binds FakeUsbBus on a dedicated background dispatcher and registers its client end with xhci
  // via UsbHci.SetInterface.
  zx_status_t TryRegisterBusInterface() {
    if (bus_dispatcher_ == nullptr) {
      bus_dispatcher_ = driver_test().runtime().StartBackgroundDispatcher()->async_dispatcher();
    }

    auto [client_end, server_end] =
        fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHciInterface>::Create();
    zx::result<> bind_status = fdf::RunOnDispatcherSync(
        bus_dispatcher_, [this, server_end = std::move(server_end)]() mutable {
          bus_.Bind(bus_dispatcher_, std::move(server_end));
        });
    if (bind_status.is_error()) {
      return bind_status.status_value();
    }

    zx::result hci_client_end =
        driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
    if (hci_client_end.is_error()) {
      return hci_client_end.error_value();
    }

    // Call SetInterface from a background dispatcher so ForegroundDriverTest pumps xhci's default
    // dispatcher to service the request.
    zx_status_t call_status = ZX_ERR_INTERNAL;
    zx::result<> run_status = driver_test().RunOnBackgroundDispatcherSync(
        [&call_status, hci_client_end = std::move(*hci_client_end),
         client_end = std::move(client_end)]() mutable {
          fidl::SyncClient<fuchsia_hardware_usb_hci::UsbHci> hci_client(std::move(hci_client_end));
          auto res = hci_client->SetInterface({std::move(client_end)});
          if (res.is_ok()) {
            call_status = ZX_OK;
          } else if (res.error_value().is_domain_error()) {
            call_status = res.error_value().domain_error();
          } else {
            call_status = res.error_value().framework_error().status();
          }
        });

    return run_status.is_error() ? run_status.status_value() : call_status;
  }

  void RegisterBusInterface() { ASSERT_OK(TryRegisterBusInterface()); }

  // Closes all FakeUsbBus server bindings and waits for teardown so the peer immediately observes
  // ZX_CHANNEL_PEER_CLOSED.
  void CloseBusInterface() {
    if (bus_dispatcher_ == nullptr) {
      return;
    }

    auto closed = std::make_shared<libsync::Completion>();
    bool had_bindings = false;
    EXPECT_OK(fdf::RunOnDispatcherSync(bus_dispatcher_, [this, &had_bindings, closed] {
      had_bindings = bus_.CloseAll([closed] { closed->Signal(); });
    }));
    if (had_bindings) {
      EXPECT_OK(closed->Wait(zx::sec(5)));
    }
  }

  FakeUsbBus bus_;
  async_dispatcher_t* bus_dispatcher_ = nullptr;

 private:
  // Declared before driver_test_ so ddk_interaction_dispatcher_ stops before
  // these members are destroyed.
  fbl::Mutex post_delayed_task_lock_;
  std::shared_ptr<PostDelayedTaskHook> post_delayed_task_hook_
      __TA_GUARDED(post_delayed_task_lock_);
  std::optional<fdf_testing::ForegroundDriverTest<XhciTestConfig>> driver_test_;
  fbl::Mutex slot_lock_;
  std::vector<uint8_t> slot_freelist_ __TA_GUARDED(slot_lock_);
  uint8_t slot_id_ __TA_GUARDED(slot_lock_) = 0;
  fbl::Mutex trbs_lock_;
  std::list<std::unique_ptr<FakeTRB>> trbs_ __TA_GUARDED(trbs_lock_);
  fit::function<void(uint8_t, const std::optional<HubInfo>&)> enumerate_device_listener_;
  std::atomic<int> fail_interrupter_start_index_{-1};
  std::atomic<uint32_t> started_interrupters_mask_{0};
};

class XhciMmioHarness : public XhciHarness {
 public:
  void SetUp() override {
    ASSERT_TRUE(driver_test()
                    .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
                      xhci_config::Config fake_config;
                      fake_config.enable_suspend() = false;
                      args.config(fake_config.ToVmo());
                    })
                    .is_ok());
    ASSERT_OK(driver_test().driver()->TestInit(this));
    RegisterBusInterface();
  }

  void TearDown() override {
    if (!stopped_) {
      ASSERT_TRUE(driver_test().StopDriver().is_ok());
    }
  }

 protected:
  struct TestHub {
    uint32_t id = 0;
    uint8_t slot = 0;
    fbl::RefPtr<DeviceState> state;
  };

  struct BulkRequestResult {
    UsbXhci* xhci = nullptr;
    std::atomic<zx_status_t> status{ZX_ERR_INTERNAL};
    std::atomic<bool> halted_before_complete{false};
    std::atomic<bool> exit_on_complete{false};
    libsync::Completion done;
  };

  struct OfflineResult {
    std::atomic<bool> done{false};
    std::atomic<bool> is_error{false};
    std::atomic<zx_status_t> status{ZX_ERR_INTERNAL};
    libsync::Completion completion;
  };

  template <typename Predicate>
  static bool WaitUntil(Predicate&& predicate, zx::duration timeout = zx::duration::infinite()) {
    const zx::time deadline = zx::deadline_after(timeout);
    while (!predicate() && zx::clock::get_monotonic() < deadline) {
      zx::nanosleep(zx::deadline_after(zx::msec(1)));
    }
    return predicate();
  }

  void VerifyPhyNotificationsAndStop() {
    EXPECT_TRUE(driver_test().driver()->HasPhyClientForTesting());
    EXPECT_NE(driver_test().RunInEnvironmentTypeContext<zx_paddr_t>(
                  [](XhciTestEnvironment& env) { return env.fake_device().dcbaa_phys(); }),
              0u);
    EXPECT_TRUE(driver_test().RunInEnvironmentTypeContext<bool>(
        [](XhciTestEnvironment& env) { return env.fake_device().controller_enabled(); }));
    const auto events = driver_test().RunInEnvironmentTypeContext<std::vector<FakeUsbPhy::Event>>(
        [](XhciTestEnvironment& env) { return env.fake_phy().events(); });
    ASSERT_EQ(events.size(), 1u);
    EXPECT_TRUE(events[0].connected);
    EXPECT_FALSE(events[0].has_wake_lease);
    EXPECT_TRUE(events[0].controller_was_reset);
    EXPECT_TRUE(events[0].reset_cleared);
    EXPECT_TRUE(events[0].cnr_cleared);
    EXPECT_FALSE(events[0].controller_enabled);
    EXPECT_FALSE(events[0].dcbaa_programmed);

    ASSERT_EQ(driver_test().RunInEnvironmentTypeContext<size_t>(
                  [](XhciTestEnvironment& env) { return env.fake_phy().binding_count(); }),
              1u);

    std::shared_ptr<libsync::Completion> bindings_empty =
        driver_test().RunInEnvironmentTypeContext<std::shared_ptr<libsync::Completion>>(
            [](XhciTestEnvironment& env) { return env.fake_phy().bindings_empty(); });
    stopped_ = true;
    ASSERT_TRUE(driver_test().StopDriver().is_ok());
    ASSERT_FALSE(driver_test().driver()->HasPhyClientForTesting());
    // Unbounded so slow ASan/QEMU builders rely on the test framework timeout; the assertion above
    // fails immediately if Stop() did not close phy_.
    bindings_empty->Wait();
    EXPECT_EQ(driver_test().RunInEnvironmentTypeContext<size_t>(
                  [](XhciTestEnvironment& env) { return env.fake_phy().binding_count(); }),
              0u);
    EXPECT_EQ(driver_test().RunInEnvironmentTypeContext<size_t>(
                  [](XhciTestEnvironment& env) { return env.fake_phy().events().size(); }),
              1u);

    // Once Stop() has closed phy_ to signal host teardown, ~UsbXhci() must not perform further
    // USBCMD/USBSTS MMIO reads against a controller whose PHY clocks may already be gated.
    const size_t mmio_reads_before_destroy = driver_test().RunInEnvironmentTypeContext<size_t>(
        [](XhciTestEnvironment& env) { return env.fake_device().cmd_or_sts_reads(); });
    driver_test().ShutdownAndDestroyDriver();
    EXPECT_EQ(driver_test().RunInEnvironmentTypeContext<size_t>(
                  [](XhciTestEnvironment& env) { return env.fake_device().cmd_or_sts_reads(); }),
              mmio_reads_before_destroy);
  }

  void VerifyStartedWithoutPhy(size_t expected_events = 0) {
    EXPECT_NE(driver_test().RunInEnvironmentTypeContext<zx_paddr_t>(
                  [](XhciTestEnvironment& env) { return env.fake_device().dcbaa_phys(); }),
              0u);
    EXPECT_TRUE(driver_test().RunInEnvironmentTypeContext<bool>(
        [](XhciTestEnvironment& env) { return env.fake_device().controller_enabled(); }));
    EXPECT_EQ(driver_test().RunInEnvironmentTypeContext<size_t>(
                  [](XhciTestEnvironment& env) { return env.fake_phy().events().size(); }),
              expected_events);
    EXPECT_FALSE(driver_test().driver()->HasPhyClientForTesting());
  }

  struct CommandDoorbellControl {
    CommandCompletionEvent success_event;
    CommandCompletionEvent error_event;
    std::atomic<uint8_t> fail_disable_slot_id{0};
    std::atomic<uint8_t> not_present_slot{0};
    std::atomic<int> disable_slot_count{0};
    std::atomic<zx_status_t> next_command_error{ZX_OK};
    std::atomic<bool> hold_commands{false};
    std::atomic<size_t> stop_endpoint_commands{0};
    std::atomic<size_t> configure_endpoint_commands{0};
    std::atomic<uint8_t> last_stop_endpoint_slot{0};
    std::atomic<uint8_t> last_stop_endpoint_dci{0};
    libsync::Completion command_queued;

    CommandDoorbellControl() {
      success_event.set_CompletionCode(CommandCompletionEvent::Success);
      error_event.set_CompletionCode(CommandCompletionEvent::ContextStateError);
    }
  };

  uint64_t* GetDcbaa() {
    const zx_paddr_t dcbaa_phys = driver_test().RunInEnvironmentTypeContext<zx_paddr_t>(
        [](XhciTestEnvironment& env) { return env.fake_device().dcbaa_phys(); });
    EXPECT_NE(dcbaa_phys, 0u);
    return dcbaa_phys == 0 ? nullptr : ddk_fake::PhysToVirt<uint64_t*>(dcbaa_phys);
  }

  ScopedControl<CommandDoorbellControl> InstallCommandDoorbellListener() {
    UsbXhci* xhci = driver_test().driver();
    auto ctrl = std::make_shared<CommandDoorbellControl>();
    SetDoorbellListener([this, xhci, ctrl](uint8_t doorbell, uint8_t /*target*/) {
      if (doorbell != 0) {
        return;
      }
      if (ctrl->hold_commands.load(std::memory_order_acquire)) {
        ctrl->command_queued.Signal();
        return;
      }
      auto pending = xhci->GetCommandRing()->TakePendingTRBs();
      for (auto& cmd : pending) {
        if (!cmd.completer.has_value()) {
          continue;
        }
        if (const zx_status_t inject_err =
                ctrl->next_command_error.exchange(ZX_OK, std::memory_order_acq_rel);
            inject_err != ZX_OK) {
          cmd.completer->complete_error(inject_err);
          continue;
        }
        if (cmd.trb) {
          switch (Control::FromTRB(cmd.trb).Type()) {
            case Control::StopEndpointCommand: {
              StopEndpoint stop_cmd;
              static_cast<TRB&>(stop_cmd) = *cmd.trb;
              ctrl->last_stop_endpoint_slot.store(static_cast<uint8_t>(stop_cmd.SLOT()),
                                                  std::memory_order_relaxed);
              ctrl->last_stop_endpoint_dci.store(static_cast<uint8_t>(stop_cmd.ENDPOINT()),
                                                 std::memory_order_relaxed);
              ctrl->stop_endpoint_commands.fetch_add(1, std::memory_order_relaxed);
            } break;
            case Control::ConfigureEndpointCommand:
              ctrl->configure_endpoint_commands.fetch_add(1, std::memory_order_relaxed);
              break;
            default:
              break;
          }
        }
        if (cmd.trb && Control::FromTRB(cmd.trb).Type() == Control::DisableSlot) {
          ctrl->disable_slot_count.fetch_add(1, std::memory_order_relaxed);
          DisableSlot disable_cmd;
          static_cast<TRB&>(disable_cmd) = *cmd.trb;
          const uint8_t slot = static_cast<uint8_t>(disable_cmd.slot());
          if (slot != 0 && slot == ctrl->not_present_slot.load(std::memory_order_acquire)) {
            cmd.completer->complete_error(ZX_ERR_IO_NOT_PRESENT);
            continue;
          }
          if (slot != 0 && slot == ctrl->fail_disable_slot_id.load(std::memory_order_acquire)) {
            cmd.completer->complete_ok(&ctrl->error_event);
            continue;
          }
          if (slot >= 1 && slot <= 32) {
            FreeSlot(slot);
          }
        }
        cmd.completer->complete_ok(&ctrl->success_event);
      }
    });
    return ScopedControl<CommandDoorbellControl>(
        ctrl, fit::defer_callback([this, xhci] {
          bus_.clear_add_device_hook();
          bus_.clear_remove_device_hook();
          bus_.set_strict_remove(false);
          if (!stopped_) {
            xhci->SetHubRemoveEnqueuedCompletionForTesting(nullptr);
            if (xhci->FlushDdkCallbacksForTesting(zx::sec(5)) != ZX_OK) {
              stopped_ = true;
              (void)driver_test().StopDriver();
            }
          }
          SetDoorbellListener([](uint8_t, uint8_t) {});
        }));
  }

  bool HasXhciChildNode() {
    return driver_test().RunInNodeContext<bool>(
        [](fdf_testing::TestNode& node) { return node.children().contains("xhci"); });
  }

  ScopedControl<HaltStatusControl> InstallHaltStatusControl(
      size_t initial_unhalted_reads = HaltStatusControl::kHoldUnhalted) {
    return InstallHaltStatusControlOn(driver_test(), initial_unhalted_reads);
  }

  class DeferredHaltGate {
   public:
    explicit DeferredHaltGate(size_t unhalted_polls) : remaining_unhalted_polls_(unhalted_polls) {}

    void Release() {
      fbl::AutoLock _(&lock_);
      allow_countdown_ = true;
    }

    void ReleaseAfterWaitEntry(UsbXhci* xhci, uint32_t wait_entries_before) {
      fbl::AutoLock _(&lock_);
      wait_entry_baseline_ = wait_entries_before;
      wait_entry_observed_ = false;
      wait_entry_xhci_ = xhci;
    }

    void Deactivate() {
      fbl::AutoLock _(&lock_);
      wait_entry_xhci_ = nullptr;
      remaining_unhalted_polls_ = 0;
      allow_countdown_ = true;
      quit_at_polls_ = 0;
      active_ = false;
    }

    bool ArmQuitAtPolls(size_t target_polls) {
      fbl::AutoLock _(&lock_);
      if (dispatcher_polls_ >= target_polls) {
        quit_at_polls_ = 0;
        return false;
      }
      quit_at_polls_ = target_polls;
      return true;
    }

    struct ReadResult {
      bool halted = false;
      bool should_quit = false;
    };

    ReadResult OnRead(UsbXhci* xhci, async_dispatcher_t* driver_dispatcher) {
      fbl::AutoLock _(&lock_);
      if (!active_) {
        return {.halted = true, .should_quit = false};
      }
      if (wait_entry_xhci_ != nullptr && !wait_entry_observed_ &&
          wait_entry_xhci_->HaltWaitEntriesForTesting() > wait_entry_baseline_) {
        wait_entry_observed_ = true;
        wait_entry_xhci_ = nullptr;
        allow_countdown_ = true;
      }
      const fdf::UnownedDispatcher current = fdf::Dispatcher::GetCurrent();
      const bool on_driver_dispatcher = !xhci->Running() && current->get() != nullptr &&
                                        current->async_dispatcher() == driver_dispatcher;
      ReadResult result;
      if (on_driver_dispatcher) {
        ++dispatcher_polls_;
        if (quit_at_polls_ != 0u && dispatcher_polls_ >= quit_at_polls_) {
          quit_at_polls_ = 0u;
          result.should_quit = true;
        }
        if (allow_countdown_) {
          if (remaining_unhalted_polls_ > 0) {
            --remaining_unhalted_polls_;
          } else {
            result.halted = true;
          }
        }
      } else {
        result.halted = allow_countdown_ && remaining_unhalted_polls_ == 0u;
      }
      return result;
    }

    size_t dispatcher_polls() const {
      fbl::AutoLock _(&lock_);
      return dispatcher_polls_;
    }

    size_t remaining_unhalted_polls() const {
      fbl::AutoLock _(&lock_);
      return remaining_unhalted_polls_;
    }

    bool wait_entry_observed() const {
      fbl::AutoLock _(&lock_);
      return wait_entry_observed_;
    }

   private:
    mutable fbl::Mutex lock_;
    bool active_ __TA_GUARDED(lock_) = true;
    size_t remaining_unhalted_polls_ __TA_GUARDED(lock_);
    bool allow_countdown_ __TA_GUARDED(lock_) = false;
    UsbXhci* wait_entry_xhci_ __TA_GUARDED(lock_) = nullptr;
    uint32_t wait_entry_baseline_ __TA_GUARDED(lock_) = 0;
    bool wait_entry_observed_ __TA_GUARDED(lock_) = false;
    size_t dispatcher_polls_ __TA_GUARDED(lock_) = 0;
    size_t quit_at_polls_ __TA_GUARDED(lock_) = 0;
  };

  ScopedControl<DeferredHaltGate> InstallDeferredHaltGate(size_t unhalted_polls_after_release = 0) {
    constexpr auto kUsbSts = 8 * sizeof(uint32_t);
    constexpr uint8_t kCapLength = 0x1c;
    UsbXhci* xhci = driver_test().driver();
    async_dispatcher_t* driver_dispatcher = xhci->dispatcher();
    auto gate = std::make_shared<DeferredHaltGate>(unhalted_polls_after_release);
    // Keep the deferred halt poll from racing the 50 ms wall-clock deadline under slow ASan/HWASan
    // builders while the gate intentionally holds HCHalted == 0.
    xhci->SetHaltTimeoutForTesting(zx::duration::infinite());
    driver_test().RunInEnvironmentTypeContext([this, gate, xhci,
                                               driver_dispatcher](XhciTestEnvironment& env) {
      env.fake_device().region()[kUsbSts].SetReadCallback([this, gate, xhci, driver_dispatcher] {
        const DeferredHaltGate::ReadResult result = gate->OnRead(xhci, driver_dispatcher);
        if (result.should_quit) {
          driver_test().runtime().Quit();
        }
        auto sts = USBSTS::Get(kCapLength).FromValue(0);
        sts.set_HCHalted(result.halted ? 1 : 0);
        return sts.reg_value();
      });
    });
    return ScopedControl<DeferredHaltGate>(gate, fit::defer_callback([this, gate, xhci] {
                                             gate->Deactivate();
                                             if (!stopped_) {
                                               xhci->SetHaltTimeoutForTesting(zx::msec(50));
                                             }
                                           }));
  }

  void RunUntilDeferredHaltPolls(DeferredHaltGate* gate, size_t target_polls) {
    driver_test().runtime().ResetQuit();
    if (!gate->ArmQuitAtPolls(target_polls)) {
      return;
    }
    driver_test().runtime().Run();
  }

  void WaitForDeferredHalt() {
    UsbXhci* xhci = driver_test().driver();
    driver_test().runtime().RunUntilIdle();
    if (!xhci->IsDeferredHaltPollActiveForTesting()) {
      return;
    }
    driver_test().runtime().ResetQuit();
    xhci->SetDeferredHaltDoneCallbackForTesting([this] { driver_test().runtime().Quit(); });
    driver_test().runtime().Run();
    xhci->SetDeferredHaltDoneCallbackForTesting(nullptr);
  }

  static void RunOnNonBlockingDispatcher(std::string_view name, fit::closure task) {
    libsync::Completion dispatcher_shutdown;
    auto done = std::make_shared<libsync::Completion>();
    auto dispatcher = fdf::SynchronizedDispatcher::Create(
        {}, name, [&](fdf_dispatcher_t*) { dispatcher_shutdown.Signal(); });
    ASSERT_OK(dispatcher.status_value());
    auto shutdown_dispatcher = fit::defer([&] {
      dispatcher->ShutdownAsync();
      dispatcher_shutdown.Wait();
    });
    ASSERT_OK(
        async::PostTask(dispatcher->async_dispatcher(), [task = std::move(task), done]() mutable {
          task();
          done->Signal();
        }));
    done->Wait();
  }

  class AddDeviceBlocker {
   public:
    AddDeviceBlocker(FakeUsbBus* bus, uint32_t target_device_id,
                     std::optional<zx_status_t> return_status)
        : bus_(bus),
          entered_(std::make_shared<libsync::Completion>()),
          release_(std::make_shared<libsync::Completion>()) {
      bus_->set_add_device_hook(
          [target_device_id, return_status, entered = entered_, release = release_](
              uint32_t device_id, uint32_t /*hub_id*/,
              usb_speed_t /*speed*/) -> std::optional<zx_status_t> {
            if (device_id == target_device_id) {
              entered->Signal();
              EXPECT_OK(release->Wait(zx::sec(5)));
              return return_status;
            }
            return std::nullopt;
          });
    }

    ~AddDeviceBlocker() {
      release_->Signal();
      bus_->clear_add_device_hook();
    }

    zx_status_t WaitEntered(zx::duration timeout = zx::sec(5)) { return entered_->Wait(timeout); }
    void Release() { release_->Signal(); }
    const std::shared_ptr<libsync::Completion>& release_completion() const { return release_; }

   private:
    FakeUsbBus* bus_;
    std::shared_ptr<libsync::Completion> entered_;
    std::shared_ptr<libsync::Completion> release_;
  };

  class HubRemoveOp {
   public:
    HubRemoveOp(UsbXhci* xhci, uint32_t hub_id, uint32_t port,
                std::shared_ptr<libsync::Completion> release_on_cleanup)
        : enqueued_(std::make_shared<libsync::Completion>()),
          done_(std::make_shared<libsync::Completion>()),
          status_(std::make_shared<std::atomic<zx_status_t>>(ZX_ERR_INTERNAL)),
          release_on_cleanup_(std::move(release_on_cleanup)) {
      xhci->SetHubRemoveEnqueuedCompletionForTesting(enqueued_);
      thread_ = std::thread([xhci, hub_id, port, status = status_, done = done_] {
        status->store(xhci->UsbHciHubDeviceRemoved(hub_id, port), std::memory_order_release);
        done->Signal();
      });
    }

    ~HubRemoveOp() {
      if (release_on_cleanup_) {
        release_on_cleanup_->Signal();
      }
      if (thread_.joinable()) {
        thread_.join();
      }
    }

    zx_status_t WaitEnqueued(zx::duration timeout = zx::sec(5)) { return enqueued_->Wait(timeout); }
    bool IsDone() const { return done_->signaled(); }
    zx_status_t WaitAndJoin(zx::duration timeout = zx::sec(5)) {
      zx_status_t status = done_->Wait(timeout);
      if (status == ZX_OK && thread_.joinable()) {
        thread_.join();
      }
      return status;
    }
    zx_status_t status() const { return status_->load(std::memory_order_acquire); }

   private:
    std::shared_ptr<libsync::Completion> enqueued_;
    std::shared_ptr<libsync::Completion> done_;
    std::shared_ptr<std::atomic<zx_status_t>> status_;
    std::shared_ptr<libsync::Completion> release_on_cleanup_;
    std::thread thread_;
  };
  TestHub ConnectConfiguredHub(uint8_t root_port, uint8_t num_ports = 4, bool multi_tt = true) {
    UsbXhci* xhci = driver_test().driver();
    FakeUsbDevice hub = ConnectDevice(root_port, USB_SPEED_HIGH);
    TestHub result;
    result.id = hub.device_id;
    result.slot = static_cast<uint8_t>(hub.device_id + 1u);
    result.state = xhci->GetDeviceState(hub.device_id);
    EXPECT_TRUE(result.state);
    usb_hub_descriptor_t hub_desc = {};
    hub_desc.b_nbr_ports = num_ports;
    EXPECT_OK(xhci->UsbHciConfigureHub(result.id, USB_SPEED_HIGH, &hub_desc, multi_tt));
    return result;
  }

  uint8_t AddressRootSlot(uint8_t port) {
    UsbXhci* xhci = driver_test().driver();
    const uint8_t slot = AllocateSlot();
    xhci->SetDeviceInformation(slot, port, std::nullopt);
    xhci->ScheduleTask(0, xhci->AddressDeviceCommand(slot, port, std::nullopt, true));
    xhci->RunUntilIdle();
    return slot;
  }

  uint8_t AttachHubChild(const fbl::RefPtr<DeviceState>& hub_state, uint8_t parent_port,
                         uint8_t rh_port, bool bring_online = false,
                         usb_speed_t speed = USB_SPEED_FULL) {
    UsbXhci* xhci = driver_test().driver();
    const uint8_t child_slot = AllocateSlot();
    HubInfo info = {};
    info.hub_state = hub_state;
    info.speed = speed;
    info.hub_speed = USB_SPEED_HIGH;
    info.rh_port = rh_port;
    info.parent_port_number = parent_port;
    xhci->SetDeviceInformation(child_slot, parent_port, info);
    xhci->ScheduleTask(0, xhci->AddressDeviceCommand(child_slot, parent_port, info, true));
    xhci->RunUntilIdle();
    if (bring_online) {
      bus_.reset();
      EXPECT_OK(xhci->DeviceOnline(child_slot, parent_port, speed));
      EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([this] { bus_.wait(); }));
    }
    return child_slot;
  }

  std::shared_ptr<BulkRequestResult> QueueControlEp0Request(uint32_t dev_id,
                                                            UsbXhci* xhci = nullptr) {
    return QueueTrackedRequest(dev_id, 0, xhci, [](TestRequest& req) {
      req.request()->setup.bm_request_type = 0x80;
      req.request()->setup.b_request =
          fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
      req.request()->setup.w_length = 8;
    });
  }

  std::shared_ptr<BulkRequestResult> QueueBulkOutRequest(uint32_t dev_id) {
    UsbXhci* xhci = driver_test().driver();
    EnableEndpoint(dev_id, 1, false);
    xhci->RunUntilIdle();
    return QueueTrackedRequest(dev_id, 0x01, xhci);
  }

  [[nodiscard]] static auto HoldCommands(ScopedControl<CommandDoorbellControl>& doorbell) {
    CommandDoorbellControl* ctrl = doorbell.get();
    ctrl->command_queued.Reset();
    ctrl->hold_commands.store(true, std::memory_order_release);
    return fit::defer([ctrl] { ctrl->hold_commands.store(false, std::memory_order_release); });
  }

  void SetControllerEnabled(bool enabled) { SetControllerEnabledOn(driver_test(), enabled); }

  struct ParentHubAndChild {
    fbl::RefPtr<DeviceState> child_state;
    std::shared_ptr<RequestOutcome> hub_outcome;
    std::shared_ptr<std::atomic<bool>> child_lock_unlocked;
  };

  void SetupParentHubAndChild(bool address_child, bool take_child, ParentHubAndChild* out,
                              fit::function<void()> on_hub_complete = nullptr) {
    UsbXhci* xhci = driver_test().driver();
    const uint8_t hub_slot = AllocateSlot();
    xhci->SetDeviceInformation(hub_slot, 1, std::nullopt);
    ASSERT_OK(
        xhci->RunSynchronously(0, xhci->AddressDeviceCommand(hub_slot, 1, std::nullopt, true)));

    auto child_lock_unlocked = std::make_shared<std::atomic<bool>>(false);
    auto raw_child_slot = std::make_shared<DeviceState*>(nullptr);
    std::shared_ptr<RequestOutcome> hub_outcome;
    ASSERT_NO_FATAL_FAILURE(QueueTrackedEp0Request(
        hub_slot, &hub_outcome, nullptr,
        [raw_child_slot, child_lock_unlocked, on_hub_complete = std::move(on_hub_complete)] {
          DeviceState* child_ptr = *raw_child_slot;
          if (child_ptr != nullptr) {
            child_lock_unlocked->store(IsMutexUnlocked(child_ptr->transaction_lock()),
                                       std::memory_order_release);
          }
          if (on_hub_complete) {
            on_hub_complete();
          }
        }));
    fbl::RefPtr<DeviceState> hub_state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(hub_slot));
    ASSERT_TRUE(hub_state);

    const uint8_t child_slot = AllocateSlot();
    HubInfo child_hub(std::move(hub_state), /*hub_depth=*/1, USB_SPEED_HIGH, /*multi_tt=*/false);
    child_hub.rh_port = 1;
    child_hub.parent_port_number = 1;
    child_hub.speed = USB_SPEED_HIGH;
    xhci->SetDeviceInformation(child_slot, 1, child_hub);
    if (address_child) {
      ASSERT_OK(
          xhci->RunSynchronously(0, xhci->AddressDeviceCommand(child_slot, 1, child_hub, true)));
    }
    // Drop the local hub ref so child_state->hub_->hub_state is the sole owner.
    child_hub.hub_state.reset();

    const uint32_t child_id = UsbXhci::SlotIdToDeviceId(child_slot);
    fbl::RefPtr<DeviceState> child_state =
        take_child ? xhci->TakeDeviceState(child_id) : xhci->GetDeviceState(child_id);
    ASSERT_TRUE(child_state);
    *raw_child_slot = child_state.get();

    *out = ParentHubAndChild{
        .child_state = std::move(child_state),
        .hub_outcome = std::move(hub_outcome),
        .child_lock_unlocked = std::move(child_lock_unlocked),
    };
  }

  std::shared_ptr<BulkRequestResult> QueueTrackedRequest(
      uint32_t dev_id, uint8_t ep_address, UsbXhci* xhci,
      fit::function<void(TestRequest&)> configure = nullptr) {
    UsbXhci* driver = xhci ? xhci : driver_test().driver();
    auto result = std::make_shared<BulkRequestResult>();
    result->xhci = driver;
    std::optional<TestRequest> req;
    EXPECT_OK(AllocateRequest(
        &req, dev_id, zx_system_get_page_size(), ep_address,
        [result](TestRequest r) {
          if (result->exit_on_complete.load(std::memory_order_acquire)) {
            _exit(0);
          }
          result->halted_before_complete.store(result->xhci->IsControllerHalted(),
                                               std::memory_order_release);
          result->status.store(r.request()->response.status, std::memory_order_release);
          result->done.Signal();
        },
        driver));
    if (!req.has_value()) {
      return result;
    }
    if (configure) {
      configure(*req);
    }
    RequestQueue(std::move(*req), driver);
    EXPECT_FALSE(result->done.signaled());
    return result;
  }

  static std::shared_ptr<OfflineResult> ScheduleDeviceOffline(UsbXhci* xhci, uint8_t slot) {
    auto result = std::make_shared<OfflineResult>();
    xhci->ScheduleTask(0, xhci->DeviceOffline(slot)
                              .then([result](fpromise::result<void, zx_status_t>& r)
                                        -> fpromise::result<void, zx_status_t> {
                                result->is_error.store(r.is_error(), std::memory_order_release);
                                result->status.store(r.is_ok() ? ZX_OK : r.error(),
                                                     std::memory_order_release);
                                result->done.store(true, std::memory_order_release);
                                result->completion.Signal();
                                return r;
                              })
                              .box());
    return result;
  }

  std::shared_ptr<OfflineResult> ScheduleDeviceOffline(uint8_t slot) {
    return ScheduleDeviceOffline(driver_test().driver(), slot);
  }

  struct AsyncOutcome {
    bool done = false;
    zx_status_t status = ZX_ERR_INTERNAL;
  };

  std::shared_ptr<AsyncOutcome> ScheduleAsync(fpromise::promise<void, zx_status_t> promise) {
    UsbXhci* xhci = driver_test().driver();
    auto outcome = std::make_shared<AsyncOutcome>();
    xhci->ScheduleTask(kPrimaryInterrupter,
                       promise.then([outcome](fpromise::result<void, zx_status_t>& r)
                                        -> fpromise::result<void, zx_status_t> {
                         outcome->done = true;
                         outcome->status = r.is_ok() ? ZX_OK : r.error();
                         return fpromise::ok();
                       }));
    xhci->RunUntilIdle();
    return outcome;
  }

  std::shared_ptr<OfflineResult> RunDeviceOfflineAndFlush(uint8_t slot) {
    UsbXhci* xhci = driver_test().driver();
    auto offline = ScheduleDeviceOffline(xhci, slot);
    xhci->RunUntilIdle();
    WaitForDeferredHalt();
    EXPECT_OK(xhci->FlushDdkCallbacksForTesting());
    xhci->RunUntilIdle();
    offline->completion.Wait();
    return offline;
  }

  [[nodiscard]] auto InstallCommandDoorbellAutoCompleter(std::atomic<uint32_t>& cmd_count) {
    auto success_event = std::make_shared<CommandCompletionEvent>();
    success_event->set_CompletionCode(CommandCompletionEvent::Success);
    SetDoorbellListener([this, &cmd_count, success_event = std::move(success_event)](
                            uint8_t doorbell, uint8_t /*target*/) {
      if (doorbell != 0) {
        return;
      }
      for (auto& cmd : driver_test().driver()->GetCommandRing()->TakePendingTRBs()) {
        cmd_count.fetch_add(1, std::memory_order_release);
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(success_event.get());
        }
      }
    });
    return fit::defer(fit::closure([this] { SetDoorbellListener([](uint8_t, uint8_t) {}); }));
  }

  void VerifyTransferCompletionHeldAcrossRequestComplete(
      zx_status_t expected_status,
      fit::function<void(UsbXhci*, uint32_t /*device_id*/, uint8_t /*slot*/, uint8_t /*ep_addr*/,
                         ScopedControl<CommandDoorbellControl>&)>
          trigger) {
    auto doorbell = InstallCommandDoorbellListener();
    auto dev = ConnectDevice(1, USB_SPEED_HIGH);
    EnableEndpoint(dev.device_id, 1, true);

    UsbXhci* xhci = driver_test().driver();
    constexpr uint8_t kEpAddr = 1U | 0x80U;
    const uint8_t ep_index = XhciEndpointIndex(kEpAddr);
    auto state = xhci->GetDeviceState(dev.device_id);
    ASSERT_TRUE(state);
    uint8_t slot = 0;
    Endpoint* ep = nullptr;
    {
      fbl::AutoLock _(&state->transaction_lock());
      slot = state->GetSlot();
      ep = state->TryGetEndpoint(ep_index - 1);
      ASSERT_NE(ep, nullptr);
      ASSERT_TRUE(ep->transfer_ring().active());
    }
    ASSERT_NE(slot, 0u);

    // Heap-allocate callback state so the capture fits in TestRequest's 32-byte
    // inline callable and stays valid if trigger fails early before draining.
    struct CompletionState {
      CompletionState(zx_status_t status, Endpoint* endpoint)
          : expected_status(status), ep(endpoint) {}
      zx_status_t expected_status;
      Endpoint* ep;
      libsync::Completion in_callback;
      libsync::Completion wait_done;
      std::atomic<bool> callback_ran{false};
      std::atomic<bool> aborted{false};
    };
    auto completion = std::make_shared<CompletionState>(expected_status, ep);
    std::thread waiter([completion] {
      completion->in_callback.Wait();
      if (!completion->aborted.load(std::memory_order_acquire)) {
        completion->ep->WaitForTransferCompletions();
      }
      completion->wait_done.Signal();
    });
    auto join_waiter = fit::defer([&] {
      completion->aborted.store(true, std::memory_order_release);
      completion->in_callback.Signal();
      if (waiter.joinable()) {
        waiter.join();
      }
    });

    std::optional<TestRequest> request;
    ASSERT_OK(AllocateRequest(&request, dev.device_id, 64, kEpAddr, [completion](TestRequest req) {
      if (completion->aborted.load(std::memory_order_acquire)) {
        return;
      }
      completion->callback_ran.store(true, std::memory_order_release);
      EXPECT_EQ(req.request()->response.status, completion->expected_status);
      EXPECT_EQ(req.request()->response.actual, 0u);
      completion->in_callback.Signal();
      // The caller must hold ScopedTransferCompletion across RequestComplete();
      // WaitForTransferCompletionWaiterForTesting() waits until the waiter
      // registers on active > 0 (a missing guard fails via test timeout), and
      // wait_done stays unset until this returns.
      completion->ep->WaitForTransferCompletionWaiterForTesting();
      EXPECT_FALSE(completion->wait_done.signaled());
    }));
    ASSERT_TRUE(request.has_value());
    RequestQueue(std::move(*request));
    auto drain_if_uncompleted = fit::defer([&] {
      if (!completion->callback_ran.load(std::memory_order_acquire)) {
        completion->aborted.store(true, std::memory_order_release);
        const zx_status_t status = xhci->UsbHciCancelAll(dev.device_id, kEpAddr);
        EXPECT_TRUE(status == ZX_OK || status == ZX_ERR_IO_NOT_PRESENT)
            << zx_status_get_string(status);
      }
    });

    ASSERT_NO_FATAL_FAILURE(trigger(xhci, dev.device_id, slot, kEpAddr, doorbell));
    ASSERT_TRUE(completion->callback_ran.load(std::memory_order_acquire));
    completion->wait_done.Wait();
    join_waiter.call();
  }

  bool stopped_ = false;
};

namespace {
std::atomic<const TransferRing*> g_fail_on_take_pending_ring{nullptr};
std::atomic<const TransferRing*> g_fail_add_trb_ring{nullptr};
std::atomic<zx_status_t> g_fail_add_trb_status{ZX_ERR_NO_MEMORY};
std::atomic<zx_status_t> g_fail_transfer_ring_init_status{ZX_OK};
}  // namespace

fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> TransferRing::TakePendingTRBs(
    bool advance_dequeue) {
  if (g_fail_on_take_pending_ring.load(std::memory_order_acquire) == this) {
    _exit(0);
  }
  fbl::AutoLock al(&mutex_);
  resynchronize_.store(false, std::memory_order_release);
  if (advance_dequeue) {
    SetDequeueTrbLocked(trbs_);
  }
  return std::move(pending_trbs_);
}

zx::result<> UsbXhci::TestInit(void* test_harness) {
  test_harness_ = test_harness;
  return Init(ddk_fake::CreateBufferFactory());
}

class EventRingTestPeer {
 public:
  static UsbXhci* SetHci(EventRing& ring, UsbXhci* hci) { return std::exchange(ring.hci_, hci); }
};

void EventRing::ScheduleTask(fpromise::promise<void, zx_status_t> promise) {
  SchedulePromiseWithXhciExecutorPolicy(executor_, hci_, std::move(promise));
}

void EventRing::RunUntilIdle() { executor_.run_until_idle(); }

void EventRing::ClearPendingPortStatusChanges() { executor_.run_until_idle(); }

namespace {

void LinkFakeTRB(XhciHarness* harness, TRB* prev, FakeTRB* next) {
  FakeTRB* prev_trb = harness->FindTRBContainer(prev);
  ZX_ASSERT(prev_trb != nullptr);
  next->prev = prev_trb->phys();
  prev_trb->next = next->phys();
}

}  // namespace

zx_status_t TransferRing::AllocateTRB(TRB** trb, State* state) {
  fbl::AutoLock _(&mutex_);
  if (state) {
    state->pcs = pcs_;
    state->trbs = trbs_;
  }
  auto* harness = hci_->GetTestHarness<XhciHarness>();
  FakeTRB* new_trb = harness->CreateTRB();
  LinkFakeTRB(harness, trbs_, new_trb);
  trbs_ = new_trb;
  trbs_->ptr = 0;
  trbs_->status = pcs_;
  *trb = trbs_;
  return ZX_OK;
}

zx::result<ContiguousTRBInfo> TransferRing::AllocateContiguous(size_t count) {
  fbl::AutoLock _(&mutex_);
  auto* harness = hci_->GetTestHarness<XhciHarness>();
  FakeTRB* new_trb = harness->CreateTRBs(count);
  LinkFakeTRB(harness, trbs_, new_trb);
  trbs_ = new_trb->contig.data();
  trbs_->ptr = 0;
  trbs_->status = pcs_;
  ContiguousTRBInfo info;
  info.trbs = cpp20::span(trbs_, count);
  return zx::ok(info);
}

constexpr auto kPeekPtr = 0x13823990000;

zx::result<CRCR> TransferRing::TransferRing::PeekCommandRingControlRegister(uint8_t cap_length) {
  fbl::AutoLock l(&mutex_);
  CRCR cr;
  cr.set_RCS(pcs_);
  cr.set_PTR(kPeekPtr);
  return zx::ok(cr);
}

zx::result<CRCR> TransferRing::PeekEnqueueCommandRingControlRegisterLocked(uint8_t cap_length) {
  if (!trbs_ || !trb_start_phys_ || !hci_) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  if ((reinterpret_cast<uintptr_t>(trbs_) & (alignof(TRB) - 1)) != 0) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  FakeTRB* fake_trb = hci_->GetTestHarness<XhciHarness>()->FindTRBContainer(trbs_);
  if (!fake_trb) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  const uintptr_t trb_addr = reinterpret_cast<uintptr_t>(trbs_);
  bool in_bounds_slot = (trb_addr == reinterpret_cast<uintptr_t>(fake_trb));
  if (!in_bounds_slot && !fake_trb->contig.empty()) {
    const uintptr_t contig_begin = reinterpret_cast<uintptr_t>(fake_trb->contig.data());
    const uintptr_t contig_end = contig_begin + (fake_trb->contig.size() * sizeof(TRB));
    in_bounds_slot = (trb_addr >= contig_begin && trb_addr < contig_end &&
                      ((trb_addr - contig_begin) % sizeof(TRB)) == 0);
  }
  if (!in_bounds_slot) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  const zx_paddr_t enqueue_phys = fake_trb->phys();
  if (!enqueue_phys || (enqueue_phys & 0xf) != 0) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  if (Control::FromTRB(trbs_).Type() == Control::Link) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  CRCR cr = CRCR::Get(cap_length).FromValue(enqueue_phys);
  cr.set_RCS(pcs_);
  return zx::ok(cr);
}

// Resolves exact FakeTRB::phys() harness-wide; unmapped-page and cross-ring
// address rejection, plus sub-page offset translation, are covered by
// xhci-transfer-ring-unittest.
TRB* TransferRing::PhysToVirtLocked(zx_paddr_t paddr) {
  if (!trbs_ || !hci_) {
    return nullptr;
  }
  FakeTRB* const fake_trb = hci_->GetTestHarness<XhciHarness>()->FindTRBByPhys(paddr);
  if (!fake_trb) {
    return nullptr;
  }
  return fake_trb->contig.empty() ? static_cast<TRB*>(fake_trb) : fake_trb->contig.data();
}

void TransferRing::AdvanceDequeueIfUnchanged(uint64_t expected_generation,
                                             zx_paddr_t dequeue_phys) {
  fbl::AutoLock l(&mutex_);
  if (!trbs_ || dequeue_generation_ != expected_generation || !dequeue_phys ||
      (dequeue_phys & 0xf) != 0) {
    return;
  }
  TRB* const target = PhysToVirtLocked(dequeue_phys);
  if (!target || Control::FromTRB(target).Type() == Control::Link || dequeue_trb_ == target) {
    return;
  }
  SetDequeueTrbLocked(target);
}

zx_status_t TransferRing::CompleteTRB(TRB* trb, std::unique_ptr<TRBContext>* context) {
  fbl::AutoLock _(&mutex_);
  if (pending_trbs_.is_empty()) {
    return ZX_ERR_CANCELED;
  }
  *context = pending_trbs_.pop_front();
  if (trb != (*context)->trb) {
    return ZX_ERR_IO;
  }
  SetDequeueTrbLocked(trb);
  return ZX_OK;
}

void TransferRing::CommitTransaction(const State& start) {}

zx_status_t TransferRing::AssignContext(TRB* trb, std::unique_ptr<TRBContext>& context, TRB* first,
                                        TRB* setup) {
  fbl::AutoLock _(&mutex_);
  if (!context || context->token != token_) {
    return ZX_ERR_INVALID_ARGS;
  }
  context->trb = trb;
  context->pending_seq = ++next_pending_seq_;
  pending_trbs_.push_back(std::move(context));
  return ZX_OK;
}

zx_status_t TransferRing::Init(size_t page_size, const zx::bti& bti, EventRing* ring, bool is_32bit,
                               fdf::MmioBuffer* mmio, UsbXhci* hci) {
  if (const zx_status_t inject = g_fail_transfer_ring_init_status.load(std::memory_order_acquire);
      inject != ZX_OK) {
    return inject;
  }
  fbl::AutoLock _(&mutex_);
  if (trbs_ != nullptr) {
    return ZX_ERR_BAD_STATE;
  }
  page_size_ = page_size;
  bti_ = &bti;
  ring_ = ring;
  is_32_bit_ = is_32bit;
  mmio_ = mmio;
  isochronous_ = false;
  resynchronize_.store(false, std::memory_order_release);
  token_++;
  stalled_ = false;
  hci_ = hci;
  trbs_ = hci_->GetTestHarness<XhciHarness>()->CreateTRB();
  SetDequeueTrbLocked(trbs_);
  static_assert(sizeof(uint64_t) == sizeof(this));
  trbs_->ptr = reinterpret_cast<uint64_t>(this);
  trbs_->status = pcs_;
  trb_start_phys_ = static_cast<FakeTRB*>(trbs_)->phys();
  return ZX_OK;
}

CRCR TransferRing::TransferRing::phys(uint8_t cap_length) __TA_NO_THREAD_SAFETY_ANALYSIS {
  CRCR cr = CRCR::Get(cap_length).FromValue(trb_start_phys_);
  assert(trb_start_phys_);
  cr.set_RCS(pcs_);
  return cr;
}

TransferRing::State TransferRing::SaveState() {
  fbl::AutoLock _(&mutex_);
  State state;
  state.pcs = pcs_;
  state.trbs = trbs_;
  return state;
}

void TransferRing::Restore(const State& state) {
  fbl::AutoLock _(&mutex_);
  trbs_ = state.trbs;
  pcs_ = state.pcs;
}

zx_status_t TransferRing::AddTRB(const TRB& trb, std::unique_ptr<TRBContext> context) {
  if (g_fail_add_trb_ring.load(std::memory_order_acquire) == this) {
    return g_fail_add_trb_status.load(std::memory_order_acquire);
  }
  fbl::AutoLock _(&mutex_);
  if (context->token != token_) {
    return ZX_ERR_INVALID_ARGS;
  }
  auto* harness = hci_->GetTestHarness<XhciHarness>();
  FakeTRB* alloc_trb = harness->CreateTRB();
  LinkFakeTRB(harness, trbs_, alloc_trb);
  trbs_ = alloc_trb;
  alloc_trb->control = trb.control;
  alloc_trb->ptr = trb.ptr;
  alloc_trb->status = trb.status;
  context->token = token_;
  context->trb = alloc_trb;
  context->pending_seq = ++next_pending_seq_;
  pending_trbs_.push_back(std::move(context));
  return ZX_OK;
}

zx_status_t TransferRing::Deinit() {
  fbl::AutoLock _(&mutex_);
  if (!trbs_) {
    return ZX_ERR_BAD_STATE;
  }
  DeinitLocked();
  return ZX_OK;
}

void TransferRing::DeinitLocked(
    fbl::DoublyLinkedList<std::unique_ptr<dma_buffer::ContiguousBuffer>>* out) {
  trbs_ = nullptr;
  trb_start_phys_ = 0;
  SetDequeueTrbLocked(nullptr);
  pcs_ = true;
  if (out != nullptr) {
    out->splice(out->end(), buffers_);
  } else {
    buffers_.clear();
  }
  resynchronize_.store(false, std::memory_order_release);
}

void TransferRing::DetachEventRing() {
  fbl::AutoLock _(&mutex_);
  ring_ = nullptr;
}

zx_status_t TransferRing::DeinitIfActive() {
  TakeBuffersAndDeinitIfActive(nullptr);
  return ZX_OK;
}

void TransferRing::TakeBuffersAndDeinitIfActive(
    fbl::DoublyLinkedList<std::unique_ptr<dma_buffer::ContiguousBuffer>>* out) {
  fbl::AutoLock _(&mutex_);
  if (!trbs_) {
    return;
  }
  DeinitLocked(out);
}

zx_paddr_t TransferRing::VirtToPhys(TRB* trb) {
  FakeTRB* fake_trb = hci_->GetTestHarness<XhciHarness>()->FindTRBContainer(trb);
  ZX_ASSERT(fake_trb != nullptr);
  zx_paddr_t phys = fake_trb->phys();
  ZX_ASSERT(FakeTRB::is_valid_paddr(phys));
  return phys;
}

zx_status_t EventRingSegmentTable::Init(size_t page_size, const zx::bti& bti, bool is_32bit,
                                        uint32_t erst_max, ERSTSZ erst_size,
                                        const dma_buffer::BufferFactory& factory,
                                        fdf::MmioBuffer* mmio) {
  erst_size_ = erst_size;
  bti_ = &bti;
  page_size_ = page_size;
  is_32bit_ = is_32bit;
  mmio_.emplace(mmio->View(0));
  zx_status_t status = factory.CreatePaged(bti, zx_system_get_page_size(),
                                           dma_buffer::CacheOptions::kDisabled, &erst_);
  if (status != ZX_OK) {
    return status;
  }

  count_ = page_size / sizeof(ERSTEntry);
  if (count_ > erst_max) {
    count_ = erst_max;
  }
  entries_ = static_cast<ERSTEntry*>(erst_->virt());
  return ZX_OK;
}

zx_status_t EventRing::Init(size_t page_size, const zx::bti& bti, fdf::MmioBuffer* buffer,
                            bool is_32bit, uint32_t erst_max, ERSTSZ erst_size, ERDP erdp_reg,
                            IMAN iman_reg, uint8_t cap_length, HCSPARAMS1 hcs_params_1,
                            CommandRing* command_ring, DoorbellOffset doorbell_offset, UsbXhci* hci,
                            HCCPARAMS1 hcc_params_1, uint16_t interrupter,
                            inspect::Node* interrupter_node) {
  fbl::AutoLock _(&segment_mutex_);
  erdp_reg_ = erdp_reg;
  hcs_params_1_ = hcs_params_1;
  mmio_ = buffer;
  bti_ = &bti;
  page_size_ = page_size;
  is_32bit_ = is_32bit;
  mmio_ = buffer;
  iman_reg_ = iman_reg;
  cap_length_ = cap_length;
  command_ring_ = command_ring;
  doorbell_offset_ = doorbell_offset;
  hci_ = hci;
  hcc_params_1_ = hcc_params_1;
  static_assert(sizeof(zx_paddr_t) == sizeof(this));
  erdp_phys_ = reinterpret_cast<zx_paddr_t>(this);
  interrupter_ = interrupter;
  return segments_.Init(page_size, bti, is_32bit, erst_max, erst_size, hci->buffer_factory(),
                        mmio_);
}

size_t EventRing::GetPressure() { return 0; }

zx_status_t Interrupter::Init(uint16_t interrupter, size_t page_size, fdf::MmioBuffer* buffer,
                              const RuntimeRegisterOffset& offset, uint32_t erst_max,
                              DoorbellOffset doorbell_offset, UsbXhci* hci,
                              HCCPARAMS1 hcc_params_1) {
  interrupter_ = interrupter;
  hci_ = hci;
  return ZX_OK;
}

zx_status_t Interrupter::Start(const RuntimeRegisterOffset& offset,
                               fdf::MmioView interrupter_regs) {
  if (hci_) {
    if (auto* harness = hci_->GetTestHarness<XhciHarness>()) {
      if (harness->fail_interrupter_start_index() == interrupter_) {
        return ZX_ERR_INTERNAL;
      }
      harness->RecordInterrupterStarted(interrupter_);
    }
  }
  active_ = true;
  return ZX_OK;
}

zx_status_t Interrupter::StartIrqThread() { return ZX_OK; }

fpromise::promise<void, zx_status_t> Interrupter::Timeout(zx::time deadline) {
  return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
}

zx_status_t Interrupter::PostDelayedTask(zx::time deadline, fit::closure task) {
  if (!active_) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  if (hci_) {
    if (auto* harness = hci_->GetTestHarness<XhciHarness>()) {
      if (auto status = harness->OnPostDelayedTask(interrupter_, deadline, std::move(task));
          status.has_value()) {
        return *status;
      }
    }
  }
  return ZX_OK;
}

// Enumerates a device as specified in xHCI section 4.3 starting from step 4
// This method should be called once the physical port of a device has been
// initialized.
fpromise::promise<void, zx_status_t> EnumerateDevice(UsbXhci* hci, uint8_t port,
                                                     std::optional<HubInfo> hub_info) {
  if (auto* harness = hci->GetTestHarness<XhciHarness>()) {
    harness->OnEnumerateDevice(port, hub_info);
  }
  return hci->EnableSlotCommand().discard_value();
}

struct alignas(4096) FakeVMO {
  size_t size;
  uint32_t alignment_log2;
  bool enable_cache;
  zx::vmo backing_storage;
  void* virt;
};

TEST_F(XhciMmioHarness, QueueControlRequest) {
  ConnectDevice(1, USB_SPEED_HIGH);
  bool rang = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 1 && target == 1) {
      rang = true;
    }
  });

  std::optional<TestRequest> request;
  bool invoked = false;
  AllocateRequest(&request, 0, zx_system_get_page_size() * 2, 0, [&](TestRequest request) {
    invoked = true;
    void** parameters;
    request.Mmap(reinterpret_cast<void**>(&parameters));
    EXPECT_EQ(*parameters, parameters);
  });
  request->request()->setup.bm_request_type = kStandardDeviceIn;
  request->request()->setup.b_request =
      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
  request->request()->setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice);
  ASSERT_LE(zx_system_get_page_size() * 2, static_cast<uint32_t>(UINT16_MAX));
  request->request()->setup.w_length = static_cast<uint16_t>(zx_system_get_page_size() * 2);
  RequestQueue(std::move(*request));
  ASSERT_TRUE(rang);
  // Find slot context pointer in address device command
  auto cr = crcr_next();
  Control control_trb = Control::FromTRB(cr);
  ASSERT_EQ(control_trb.Type(), Control::AddressDeviceCommand);
  fbl::RefPtr<DeviceState> state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);
  EndpointContext endpoint_context = {};
  {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_TRUE(state->GetInputContext());
    ASSERT_EQ(state->GetInputContext()->phys()[0], cr->ptr);
    endpoint_context = ReadEndpointContext(*state->GetInputContext(), 64, 0);
  }
  auto ring_phys =
      static_cast<zx_paddr_t>(static_cast<uint64_t>(endpoint_context.dequeue_pointer_a) |
                              (static_cast<uint64_t>(endpoint_context.dequeue_pointer_b) << 32)) &
      (~1);
  auto trb = FakeTRB::get(ring_phys);
  auto initial_trb = trb;
  // Setup
  trb = FakeTRB::get(trb->next);
  auto setup_trb = static_cast<struct Setup*>(static_cast<TRB*>(trb));
  ASSERT_EQ(setup_trb->length(), 8UL);
  ASSERT_EQ(setup_trb->IDT(), 1UL);
  ASSERT_EQ(setup_trb->TRT(), Setup::IN);
  // Data
  trb = FakeTRB::get(trb->next);
  auto data_trb = static_cast<ControlData*>(static_cast<TRB*>(trb));
  ASSERT_EQ(data_trb->DIRECTION(), 1UL);
  ASSERT_EQ(data_trb->INTERRUPTER(), 0UL);
  ASSERT_EQ(data_trb->LENGTH(), zx_system_get_page_size());
  ASSERT_EQ(data_trb->SIZE(), 1UL);
  ASSERT_TRUE(data_trb->ISP());
  ASSERT_TRUE(data_trb->NO_SNOOP());
  void** virt = reinterpret_cast<void**>(FakeTRB::get(static_cast<zx_paddr_t>(data_trb->ptr))->ptr);
  *virt = virt;
  // Normal
  trb = FakeTRB::get(trb->next);
  auto normal_trb = static_cast<Normal*>(static_cast<TRB*>(trb));
  ASSERT_EQ(normal_trb->INTERRUPTER(), 0UL);
  ASSERT_EQ(normal_trb->LENGTH(), zx_system_get_page_size());
  ASSERT_EQ(normal_trb->SIZE(), 0UL);
  ASSERT_TRUE(normal_trb->ISP());
  ASSERT_TRUE(normal_trb->NO_SNOOP());
  // Status
  trb = FakeTRB::get(trb->next);
  auto status_trb = static_cast<Status*>(static_cast<TRB*>(trb));
  ASSERT_EQ(status_trb->DIRECTION(), 0UL);
  ASSERT_EQ(status_trb->INTERRUPTER(), 0UL);
  ASSERT_TRUE(status_trb->IOC());
  // Interrupt on completion
  TransferRing* ring = reinterpret_cast<TransferRing*>(initial_trb->ptr);
  std::unique_ptr<TRBContext> context;
  ring->CompleteTRB(trb, &context);
  std::get<Request>(*context->request).Complete(ZX_OK, sizeof(void*));
  ASSERT_TRUE(invoked);
}

TEST_F(XhciMmioHarness, QueueRejectedBanjoRequestDoesNotRingDoorbell) {
  ConnectDevice(1, USB_SPEED_FULL);
  EnableEndpoint(0, 1, true);
  bool rang = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t /*target*/) {
    if (doorbell != 0) {
      rang = true;
    }
  });

  // Zero-length Normal request fails synchronously without ringing the endpoint doorbell.
  {
    std::optional<TestRequest> request;
    zx_status_t status = ZX_OK;
    bool invoked = false;
    ASSERT_OK(AllocateRequest(&request, 0, 0, 1u | 0x80u, [&](TestRequest req) {
      invoked = true;
      status = req.request()->response.status;
    }));
    RequestQueue(std::move(*request));
    EXPECT_TRUE(invoked);
    EXPECT_EQ(status, ZX_ERR_INVALID_ARGS);
    EXPECT_FALSE(rang);
  }

  // Control request with w_length > 0 and empty buffer fails synchronously without ringing EP0.
  {
    std::optional<TestRequest> request;
    zx_status_t status = ZX_OK;
    bool invoked = false;
    ASSERT_OK(AllocateRequest(&request, 0, 0, 0, [&](TestRequest req) {
      invoked = true;
      status = req.request()->response.status;
    }));
    request->request()->setup.bm_request_type = kStandardDeviceIn;
    request->request()->setup.b_request =
        fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
    request->request()->setup.w_value =
        usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice);
    request->request()->setup.w_length = 64;
    RequestQueue(std::move(*request));
    EXPECT_TRUE(invoked);
    EXPECT_EQ(status, ZX_ERR_INVALID_ARGS);
    EXPECT_FALSE(rang);
  }

  // Control request with w_length > buffer size fails synchronously without ringing EP0.
  {
    std::optional<TestRequest> request;
    zx_status_t status = ZX_OK;
    bool invoked = false;
    ASSERT_OK(AllocateRequest(&request, 0, 32, 0, [&](TestRequest req) {
      invoked = true;
      status = req.request()->response.status;
    }));
    request->request()->setup.bm_request_type = kStandardDeviceIn;
    request->request()->setup.b_request =
        fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
    request->request()->setup.w_value =
        usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice);
    request->request()->setup.w_length = 64;
    RequestQueue(std::move(*request));
    EXPECT_TRUE(invoked);
    EXPECT_EQ(status, ZX_ERR_BUFFER_TOO_SMALL);
    EXPECT_FALSE(rang);
  }
}

TEST_F(XhciMmioHarness, QueueNormalRequest) {
  ConnectDevice(1, USB_SPEED_FULL);
  EnableEndpoint(0, 1, true);
  bool rang = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 1 && target == 3) {
      rang = true;
    }
  });

  std::optional<TestRequest> request;
  bool invoked = false;
  AllocateRequest(&request, 0, zx_system_get_page_size() * 2, 1 | 0x80, [&](TestRequest request) {
    invoked = true;
    void** parameters;
    request.Mmap(reinterpret_cast<void**>(&parameters));
    EXPECT_EQ(*parameters, parameters);
  });

  RequestQueue(std::move(*request));
  ASSERT_TRUE(rang);
  // Find slot context pointer in address device command
  auto cr = crcr_next();
  Control control_trb = Control::FromTRB(cr);
  ASSERT_EQ(control_trb.Type(), Control::AddressDeviceCommand);
  fbl::RefPtr<DeviceState> state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);
  EndpointContext endpoint_context = {};
  {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_TRUE(state->GetInputContext());
    ASSERT_EQ(state->GetInputContext()->phys()[0], cr->ptr);
    endpoint_context = ReadEndpointContext(*state->GetInputContext(), 64, 2);
  }
  auto ring_phys =
      static_cast<zx_paddr_t>(static_cast<uint64_t>(endpoint_context.dequeue_pointer_a) |
                              (static_cast<uint64_t>(endpoint_context.dequeue_pointer_b) << 32)) &
      (~1);

  auto trb_start = FakeTRB::get(ring_phys);

  // Data (page 0)
  auto trb = FakeTRB::get(trb_start->next)->contig.data();
  auto data_trb = static_cast<Normal*>(static_cast<TRB*>(trb));
  ASSERT_EQ(Control::FromTRB(data_trb).Type(), Control::Normal);
  ASSERT_EQ(data_trb->IOC(), 0UL);
  ASSERT_EQ(data_trb->ISP(), 1UL);
  ASSERT_EQ(data_trb->INTERRUPTER(), 0UL);
  ASSERT_EQ(data_trb->LENGTH(), zx_system_get_page_size());
  ASSERT_EQ(data_trb->SIZE(), 1UL);
  ASSERT_TRUE(data_trb->NO_SNOOP());
  void** virt = reinterpret_cast<void**>(FakeTRB::get(static_cast<zx_paddr_t>(data_trb->ptr))->ptr);
  *virt = virt;

  // Data (page 1, contiguous)
  trb++;
  data_trb = static_cast<Normal*>(static_cast<TRB*>(trb));
  ASSERT_EQ(data_trb->IOC(), 1UL);
  ASSERT_EQ(data_trb->ISP(), 1UL);
  ASSERT_EQ(data_trb->INTERRUPTER(), 0UL);
  ASSERT_EQ(data_trb->LENGTH(), zx_system_get_page_size());
  ASSERT_EQ(data_trb->SIZE(), 0UL);
  ASSERT_TRUE(data_trb->NO_SNOOP());

  // Interrupt on completion
  TransferRing* ring = reinterpret_cast<TransferRing*>(trb_start->ptr);
  std::unique_ptr<TRBContext> context;
  ring->CompleteTRB(trb, &context);
  std::get<Request>(*context->request).Complete(ZX_OK, sizeof(void*));
  ASSERT_TRUE(invoked);
}

TEST_F(XhciMmioHarness, CancelAllOnDisabledEndpoint) {
  ConnectDevice(1, USB_SPEED_HIGH);
  zx_status_t cancel_status;
  auto cr = crcr_next();
  Control control_trb = Control::FromTRB(cr);
  EXPECT_EQ(control_trb.Type(), Control::AddressDeviceCommand);
  CommandCompletionEvent event;
  event.set_CompletionCode(CommandCompletionEvent::Success);
  EXPECT_OK(CompleteCommand(cr, &event));
  bool got_stop_endpoint = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      cr = FakeTRB::get(cr->next);
      Control control = Control::FromTRB(cr);
      switch (control.Type()) {
        case Control::StopEndpointCommand: {
          auto cancel_command = reinterpret_cast<StopEndpoint*>(cr);
          EXPECT_EQ(cancel_command->ENDPOINT(), 2UL);
          EXPECT_EQ(cancel_command->SLOT(), 1UL);
          got_stop_endpoint = true;
          EXPECT_OK(CompleteCommand(cr, &event));
        } break;
      }
    }
  });
  cancel_status = driver_test().driver()->UsbHciCancelAll(0, 1);
  EXPECT_TRUE(got_stop_endpoint);
  EXPECT_EQ(cancel_status, ZX_ERR_IO_NOT_PRESENT);
  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);
  fbl::AutoLock _(&state->transaction_lock());
  EXPECT_EQ(state->TryGetEndpoint(0), nullptr);
}

TEST_F(XhciMmioHarness, ResetEndpointTestSuccessCase) {
  ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(0, 1, false);
  uint64_t paddr;
  {
    auto state = driver_test().driver()->GetDeviceState(0);
    ASSERT_TRUE(state);
    fbl::AutoLock l(&state->transaction_lock());
    auto& transfer_ring = state->GetEndpoint(0).transfer_ring();
    transfer_ring.set_stall(true);
    paddr = transfer_ring.PeekCommandRingControlRegister(0).value().reg_value();
  }

  zx_status_t reset_status;
  auto cr = crcr_next();
  Control control_trb = Control::FromTRB(cr);
  EXPECT_EQ(control_trb.Type(), Control::AddressDeviceCommand);
  CommandCompletionEvent event;
  event.set_CompletionCode(CommandCompletionEvent::Success);
  EXPECT_OK(CompleteCommand(cr, &event));
  cr = FakeTRB::get(cr->next);
  control_trb = Control::FromTRB(cr);
  EXPECT_EQ(control_trb.Type(), Control::ConfigureEndpointCommand);
  EXPECT_OK(CompleteCommand(cr, &event));

  bool got_reset_endpoint = false;
  bool got_set_tr_dequeue_ptr = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      cr = FakeTRB::get(cr->next);
      Control control = Control::FromTRB(cr);
      switch (control.Type()) {
        case Control::ResetEndpointCommand: {
          auto reset_command = reinterpret_cast<ResetEndpoint*>(cr);
          EXPECT_EQ(reset_command->ENDPOINT(), 2UL);
          EXPECT_EQ(reset_command->SLOT(), 1UL);
          got_reset_endpoint = true;
          EXPECT_OK(CompleteCommand(cr, &event));
        } break;
        case Control::SetTrDequeuePointerCommand: {
          // ResetEndpoint should be sent prior to SetTrDequeuePointer
          EXPECT_TRUE(got_reset_endpoint);
          auto set_cmd = reinterpret_cast<SetTRDequeuePointer*>(cr);
          EXPECT_EQ(set_cmd->ENDPOINT(), 2UL);
          EXPECT_EQ(set_cmd->ptr, paddr);
          EXPECT_OK(CompleteCommand(cr, &event));
          got_set_tr_dequeue_ptr = true;
        } break;
      }
    }
  });

  reset_status = driver_test().driver()->UsbHciResetEndpoint(0, 1);

  EXPECT_TRUE(got_reset_endpoint);
  EXPECT_TRUE(got_set_tr_dequeue_ptr);
  EXPECT_OK(reset_status);
}

TEST_F(XhciMmioHarness, ResetEndpointFailsIfNotStalled) {
  ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(0, 1, false);
  {
    auto state = driver_test().driver()->GetDeviceState(0);
    ASSERT_TRUE(state);
    fbl::AutoLock l(&state->transaction_lock());
    state->GetEndpoint(0).transfer_ring().set_stall(false);
  }
  ASSERT_EQ(driver_test().driver()->UsbHciResetEndpoint(0, 1), ZX_ERR_INVALID_ARGS);
}

// ResetEndpoint propagates TR dequeue pointer failure to the caller (doorbell completions are
// synchronous in this harness).
TEST_F(XhciMmioHarness, ResetEndpointSetDequeuePointerFails) {
  ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(0, 1, false);
  {
    auto state = driver_test().driver()->GetDeviceState(0);
    ASSERT_TRUE(state);
    fbl::AutoLock l(&state->transaction_lock());
    state->GetEndpoint(0).transfer_ring().set_stall(true);
  }

  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  CommandCompletionEvent fail_event;
  fail_event.set_CompletionCode(CommandCompletionEvent::ContextStateError);
  auto cr = crcr_next();
  EXPECT_EQ(Control::FromTRB(cr).Type(), Control::AddressDeviceCommand);
  EXPECT_OK(CompleteCommand(cr, &success_event));
  cr = FakeTRB::get(cr->next);
  EXPECT_EQ(Control::FromTRB(cr).Type(), Control::ConfigureEndpointCommand);
  EXPECT_OK(CompleteCommand(cr, &success_event));

  bool got_reset_endpoint = false;
  bool got_set_tr_dequeue_ptr = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell != 0) {
      return;
    }
    cr = FakeTRB::get(cr->next);
    switch (Control::FromTRB(cr).Type()) {
      case Control::ResetEndpointCommand:
        got_reset_endpoint = true;
        EXPECT_OK(CompleteCommand(cr, &success_event));
        break;
      case Control::SetTrDequeuePointerCommand:
        EXPECT_TRUE(got_reset_endpoint);
        got_set_tr_dequeue_ptr = true;
        EXPECT_OK(CompleteCommand(cr, &fail_event));
        break;
    }
  });

  zx_status_t reset_status = driver_test().driver()->UsbHciResetEndpoint(0, 1);

  EXPECT_TRUE(got_reset_endpoint);
  EXPECT_TRUE(got_set_tr_dequeue_ptr);
  EXPECT_EQ(reset_status, ZX_ERR_IO);
}

// CancelAll propagates StopEndpoint command failure to the caller.
TEST_F(XhciMmioHarness, CancelAllStopEndpointFails) {
  ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(0, 1, false);

  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  CommandCompletionEvent fail_event;
  fail_event.set_CompletionCode(CommandCompletionEvent::ContextStateError);
  auto cr = crcr_next();
  EXPECT_EQ(Control::FromTRB(cr).Type(), Control::AddressDeviceCommand);
  EXPECT_OK(CompleteCommand(cr, &success_event));
  cr = FakeTRB::get(cr->next);
  EXPECT_EQ(Control::FromTRB(cr).Type(), Control::ConfigureEndpointCommand);
  EXPECT_OK(CompleteCommand(cr, &success_event));

  bool got_stop_endpoint = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell != 0) {
      return;
    }
    cr = FakeTRB::get(cr->next);
    if (Control::FromTRB(cr).Type() == Control::StopEndpointCommand) {
      got_stop_endpoint = true;
      EXPECT_OK(CompleteCommand(cr, &fail_event));
    }
  });

  zx_status_t cancel_status = driver_test().driver()->UsbHciCancelAll(0, 1);

  EXPECT_TRUE(got_stop_endpoint);
  EXPECT_EQ(cancel_status, ZX_ERR_IO);
}

TEST_F(XhciMmioHarness, ResetEndpointAsyncIdentityAndStateGuards) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(0, 1, false);
  xhci->RunUntilIdle();

  auto state = xhci->GetDeviceState(0);
  ASSERT_TRUE(state);

  // Uninitialized non-EP0 endpoint returns ZX_ERR_IO_NOT_PRESENT without lazy
  // allocation or queueing ResetEndpoint.
  const uint8_t ep2_idx = XhciEndpointIndex(0x02) - 1;
  {
    auto release_hold = HoldCommands(doorbell);
    auto res = ScheduleAsync(xhci->UsbHciResetEndpointAsync(0, 0x02, state));
    EXPECT_TRUE(res->done);
    EXPECT_EQ(res->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  }
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_EQ(state->TryGetEndpoint(ep2_idx), nullptr);
    // Construct ep 2 without initializing its transfer ring (active() ==
    // false).
    EXPECT_FALSE(state->GetEndpoint(ep2_idx).transfer_ring().active());
  }

  // Initialized-member but inactive transfer ring returns ZX_ERR_IO_NOT_PRESENT
  // rather than ZX_ERR_INVALID_ARGS.
  {
    auto release_hold = HoldCommands(doorbell);
    auto res = ScheduleAsync(xhci->UsbHciResetEndpointAsync(0, 0x02, state));
    EXPECT_TRUE(res->done);
    EXPECT_EQ(res->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  }

  // Installed DeviceState with active/stalled ring and GetSlot() == 0 returns
  // ZX_ERR_IO_NOT_PRESENT without queueing ResetEndpoint.
  ConnectDevice(2, USB_SPEED_HIGH);
  EnableEndpoint(1, 1, false);
  xhci->RunUntilIdle();
  auto slot0_state = xhci->GetDeviceState(1);
  ASSERT_TRUE(slot0_state);
  {
    fbl::AutoLock _(&slot0_state->transaction_lock());
    slot0_state->GetEndpoint(0).transfer_ring().set_stall(true);
    slot0_state->SetDeviceInformation(0, 0, std::nullopt);
  }
  {
    auto release_hold = HoldCommands(doorbell);
    auto slot0_res = ScheduleAsync(xhci->UsbHciResetEndpointAsync(1, 0x01, slot0_state));
    EXPECT_TRUE(slot0_res->done);
    EXPECT_EQ(slot0_res->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  }

  // Mismatched expected_state returns ZX_ERR_IO_NOT_PRESENT even when ep 1 is
  // stalled, without queueing ResetEndpoint.
  {
    fbl::AutoLock _(&state->transaction_lock());
    state->GetEndpoint(0).transfer_ring().set_stall(true);
  }
  auto wrong_state = fbl::MakeRefCounted<DeviceState>(0, xhci);
  {
    auto release_hold = HoldCommands(doorbell);
    auto mismatch = ScheduleAsync(xhci->UsbHciResetEndpointAsync(0, 0x01, wrong_state));
    EXPECT_TRUE(mismatch->done);
    EXPECT_EQ(mismatch->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  }

  // Disconnecting before ResetEndpoint submission returns ZX_ERR_IO_NOT_PRESENT
  // without queueing.
  {
    fbl::AutoLock _(&state->transaction_lock());
    state->Disconnect();
  }
  {
    auto release_hold = HoldCommands(doorbell);
    auto disconnected_res = ScheduleAsync(xhci->UsbHciResetEndpointAsync(0, 0x01, state));
    EXPECT_TRUE(disconnected_res->done);
    EXPECT_EQ(disconnected_res->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  }
}

TEST_F(XhciMmioHarness, ResetEndpointAsyncMidResetGuards) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  auto run_held_reset = [&](uint8_t port,
                            fit::function<void(uint32_t, const fbl::RefPtr<DeviceState>&)> mutate,
                            bool reset_hci_on_exit = false) {
    ConnectDevice(port, USB_SPEED_HIGH);
    const uint32_t dev_id = port - 1;
    EnableEndpoint(dev_id, 1, false);
    xhci->RunUntilIdle();
    auto state = xhci->GetDeviceState(dev_id);
    ASSERT_TRUE(state);
    // Prevent ~DeviceState() from issuing DisableSlotCommand for an uninstalled
    // state that still has slot_ != 0.
    auto defer_reset = fit::defer([reset_hci_on_exit, state] {
      if (reset_hci_on_exit) {
        state->ResetHci();
      }
    });
    {
      fbl::AutoLock _(&state->transaction_lock());
      state->GetEndpoint(0).transfer_ring().set_stall(true);
    }

    auto release_hold = HoldCommands(doorbell);
    auto outcome = ScheduleAsync(xhci->UsbHciResetEndpointAsync(dev_id, 0x01, state));
    ASSERT_TRUE(doorbell->command_queued.signaled());

    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto reset_cmd = pending.pop_front();
    ASSERT_EQ(Control::FromTRB(reset_cmd->trb).Type(), Control::ResetEndpointCommand);

    mutate(dev_id, state);

    // Keep hold_commands == true across completion to trap SetTRDequeuePointer.
    doorbell->command_queued.Reset();
    reset_cmd->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(outcome->done);
    EXPECT_EQ(outcome->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  };

  // Subcase 1: Disconnect() alone with active transfer ring skips
  // SetTRDequeuePointer.
  ASSERT_NO_FATAL_FAILURE(run_held_reset(1, [](uint32_t /*dev_id*/, const auto& state) {
    fbl::AutoLock _(&state->transaction_lock());
    state->Disconnect();
  }));

  // Subcase 2: Ring DeinitIfActive() alone while connected skips
  // SetTRDequeuePointer.
  ASSERT_NO_FATAL_FAILURE(run_held_reset(2, [](uint32_t /*dev_id*/, const auto& state) {
    fbl::AutoLock _(&state->transaction_lock());
    state->GetEndpoint(0).transfer_ring().DeinitIfActive();
  }));

  // Subcase 3: Uninstalled slot (ClearDeviceStateIfMatches) alone skips
  // SetTRDequeuePointer.
  ASSERT_NO_FATAL_FAILURE(run_held_reset(
      3,
      [&](uint32_t dev_id, const auto& state) {
        xhci->ClearDeviceStateIfMatches(dev_id, state.get());
      },
      /*reset_hci_on_exit=*/true));

  // Subcase 4: Cleared slot ID (GetSlot() == 0) alone skips
  // SetTRDequeuePointer.
  ASSERT_NO_FATAL_FAILURE(run_held_reset(4, [](uint32_t /*dev_id*/, const auto& state) {
    fbl::AutoLock _(&state->transaction_lock());
    state->SetDeviceInformation(0, 0, std::nullopt);
  }));
}

TEST_F(XhciMmioHarness, ResetEndpointAsyncSkipsStaleRingGeneration) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  // 1. Ring re-init (new token, still active) while ResetEndpoint is in flight
  // skips SetTRDequeuePointer and returns ZX_ERR_IO_NOT_PRESENT.
  {
    ConnectDevice(1, USB_SPEED_HIGH);
    EnableEndpoint(0, 1, false);
    xhci->RunUntilIdle();
    auto state = xhci->GetDeviceState(0);
    ASSERT_TRUE(state);
    uint64_t initial_token = 0;
    {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ring = state->GetEndpoint(0).transfer_ring();
      initial_token = ring.token();
      ring.set_stall(true);
    }

    auto release_hold = HoldCommands(doorbell);
    auto outcome = ScheduleAsync(xhci->UsbHciResetEndpointAsync(0, 0x01, state));
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto reset_cmd = pending.pop_front();
    ASSERT_EQ(Control::FromTRB(reset_cmd->trb).Type(), Control::ResetEndpointCommand);

    {
      fbl::AutoLock _(&state->transaction_lock());
      state->GetEndpoint(0).transfer_ring().DeinitIfActive();
      ASSERT_OK(state->InitEndpoint(1, &xhci->interrupter(state->GetInterrupterTarget()).ring(),
                                    nullptr));
      EXPECT_TRUE(state->GetEndpoint(0).transfer_ring().active());
      EXPECT_NE(state->GetEndpoint(0).transfer_ring().token(), initial_token);
    }

    doorbell->command_queued.Reset();
    reset_cmd->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(outcome->done);
    EXPECT_EQ(outcome->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  }

  // 2. Ring deinit (same token, inactive) while SetTRDequeuePointer is in
  // flight returns ZX_ERR_IO_NOT_PRESENT.
  {
    ConnectDevice(2, USB_SPEED_HIGH);
    EnableEndpoint(1, 1, false);
    xhci->RunUntilIdle();
    auto state = xhci->GetDeviceState(1);
    ASSERT_TRUE(state);
    {
      fbl::AutoLock _(&state->transaction_lock());
      state->GetEndpoint(0).transfer_ring().set_stall(true);
    }

    auto release_hold = HoldCommands(doorbell);
    auto outcome = ScheduleAsync(xhci->UsbHciResetEndpointAsync(1, 0x01, state));
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto reset_cmd = pending.pop_front();
    ASSERT_EQ(Control::FromTRB(reset_cmd->trb).Type(), Control::ResetEndpointCommand);

    doorbell->command_queued.Reset();
    reset_cmd->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    ASSERT_TRUE(doorbell->command_queued.signaled());
    pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto deq_cmd = pending.pop_front();
    ASSERT_EQ(Control::FromTRB(deq_cmd->trb).Type(), Control::SetTrDequeuePointerCommand);

    {
      fbl::AutoLock _(&state->transaction_lock());
      state->GetEndpoint(0).transfer_ring().DeinitIfActive();
      EXPECT_FALSE(state->GetEndpoint(0).transfer_ring().active());
    }

    deq_cmd->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(outcome->done);
    EXPECT_EQ(outcome->status, ZX_ERR_IO_NOT_PRESENT);
  }

  // 3. Ring re-init + re-stall while SetTRDequeuePointer is in flight returns
  // ZX_ERR_IO_NOT_PRESENT and preserves stalled() on the new ring generation.
  {
    ConnectDevice(3, USB_SPEED_HIGH);
    EnableEndpoint(2, 1, false);
    xhci->RunUntilIdle();
    auto state = xhci->GetDeviceState(2);
    ASSERT_TRUE(state);
    uint64_t initial_token = 0;
    {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ring = state->GetEndpoint(0).transfer_ring();
      initial_token = ring.token();
      ring.set_stall(true);
    }

    auto release_hold = HoldCommands(doorbell);
    auto outcome = ScheduleAsync(xhci->UsbHciResetEndpointAsync(2, 0x01, state));
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto reset_cmd = pending.pop_front();
    ASSERT_EQ(Control::FromTRB(reset_cmd->trb).Type(), Control::ResetEndpointCommand);

    doorbell->command_queued.Reset();
    reset_cmd->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    ASSERT_TRUE(doorbell->command_queued.signaled());
    pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto deq_cmd = pending.pop_front();
    ASSERT_EQ(Control::FromTRB(deq_cmd->trb).Type(), Control::SetTrDequeuePointerCommand);

    {
      fbl::AutoLock _(&state->transaction_lock());
      state->GetEndpoint(0).transfer_ring().DeinitIfActive();
      ASSERT_OK(state->InitEndpoint(1, &xhci->interrupter(state->GetInterrupterTarget()).ring(),
                                    nullptr));
      auto& ring = state->GetEndpoint(0).transfer_ring();
      EXPECT_NE(ring.token(), initial_token);
      ring.set_stall(true);
    }

    deq_cmd->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(outcome->done);
    EXPECT_EQ(outcome->status, ZX_ERR_IO_NOT_PRESENT);
    {
      fbl::AutoLock _(&state->transaction_lock());
      EXPECT_TRUE(state->GetEndpoint(0).transfer_ring().stalled());
    }
  }
}

TEST_F(XhciMmioHarness, CancelAllAsyncIdentityAndHaltedDrain) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  auto restore_enabled = fit::defer([this] { SetControllerEnabled(true); });

  // 1. Missing DeviceState rejects without queueing StopEndpoint.
  {
    auto release_hold = HoldCommands(doorbell);
    auto missing_res = ScheduleAsync(xhci->UsbHciCancelAllAsync(3, 1));
    EXPECT_TRUE(missing_res->done);
    EXPECT_EQ(missing_res->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  }

  // 2. Installed DeviceState with GetSlot() == 0 rejects without queueing
  // StopEndpoint.
  auto slot0_state = fbl::MakeRefCounted<DeviceState>(3, xhci);
  xhci->SetDeviceState(3, slot0_state);
  {
    auto release_hold = HoldCommands(doorbell);
    auto slot0_res = ScheduleAsync(xhci->UsbHciCancelAllAsync(3, 0));
    EXPECT_TRUE(slot0_res->done);
    EXPECT_EQ(slot0_res->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  }
  xhci->ClearDeviceStateIfMatches(3, slot0_state.get());

  // 3. Disconnecting while NOT halted (!IsControllerHalted()) does NOT drain
  // active TRBs or queue StopEndpoint, whereas disconnecting while halted
  // (IsControllerHalted()) drains req1 with ZX_ERR_CANCELED.
  ConnectDevice(1, USB_SPEED_HIGH);
  auto req1 = QueueBulkOutRequest(0);
  auto state1 = xhci->GetDeviceState(0);
  ASSERT_TRUE(state1);
  {
    fbl::AutoLock _(&state1->transaction_lock());
    state1->Disconnect();
  }
  {
    auto release_hold = HoldCommands(doorbell);
    auto unhalted_res = ScheduleAsync(xhci->UsbHciCancelAllAsync(0, 1));
    EXPECT_TRUE(unhalted_res->done);
    EXPECT_EQ(unhalted_res->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
    EXPECT_FALSE(req1->done.signaled());
  }

  SetControllerEnabled(false);
  {
    auto release_hold = HoldCommands(doorbell);
    auto halted_res = ScheduleAsync(xhci->UsbHciCancelAllAsync(0, 1));
    EXPECT_TRUE(halted_res->done);
    EXPECT_EQ(halted_res->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  }
  EXPECT_TRUE(req1->done.signaled());
  EXPECT_EQ(req1->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
  SetControllerEnabled(true);

  // 4. Aborted StopEndpoint (ZX_ERR_IO_NOT_PRESENT) does NOT drain while
  // !IsControllerHalted(), then drains with ZX_ERR_CANCELED and returns ZX_OK
  // once HCHalted asserts.
  ConnectDevice(2, USB_SPEED_HIGH);
  auto req2 = QueueBulkOutRequest(1);

  auto submit_and_abort_stop = [&](bool halted) {
    auto release_hold = HoldCommands(doorbell);
    auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(1, 1));
    EXPECT_TRUE(doorbell->command_queued.signaled());
    if (halted) {
      SetControllerEnabled(false);
    }
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    EXPECT_EQ(pending.size_slow(), 1u);
    if (!pending.is_empty()) {
      auto stop_cmd = pending.pop_front();
      EXPECT_EQ(Control::FromTRB(stop_cmd->trb).Type(), Control::StopEndpointCommand);
      stop_cmd->completer->complete_error(ZX_ERR_IO_NOT_PRESENT);
    }
    xhci->RunUntilIdle();
    return outcome;
  };

  auto abort_unhalted = submit_and_abort_stop(/*halted=*/false);
  EXPECT_TRUE(abort_unhalted->done);
  EXPECT_EQ(abort_unhalted->status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_FALSE(req2->done.signaled());

  auto abort_halted = submit_and_abort_stop(/*halted=*/true);
  EXPECT_TRUE(abort_halted->done);
  EXPECT_OK(abort_halted->status);
  EXPECT_TRUE(req2->done.signaled());
  EXPECT_EQ(req2->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
  SetControllerEnabled(true);

  // 5. Mid-cancel Disconnect() on an uninitialized non-EP0 endpoint skips
  // draining without lazily constructing the Endpoint or queueing
  // SetTRDequeuePointer.
  ConnectDevice(3, USB_SPEED_HIGH);
  auto state3 = xhci->GetDeviceState(2);
  ASSERT_TRUE(state3);
  const uint8_t ep2_idx = XhciEndpointIndex(0x02) - 1;
  {
    fbl::AutoLock _(&state3->transaction_lock());
    ASSERT_EQ(state3->TryGetEndpoint(ep2_idx), nullptr);
  }
  {
    auto release_hold = HoldCommands(doorbell);
    auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(2, 0x02));
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto stop = pending.pop_front();
    ASSERT_EQ(Control::FromTRB(stop->trb).Type(), Control::StopEndpointCommand);
    {
      fbl::AutoLock _(&state3->transaction_lock());
      state3->Disconnect();
    }
    doorbell->command_queued.Reset();
    stop->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(outcome->done);
    EXPECT_OK(outcome->status);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  }
  {
    fbl::AutoLock _(&state3->transaction_lock());
    EXPECT_EQ(state3->TryGetEndpoint(ep2_idx), nullptr);
  }
}

TEST_F(XhciMmioHarness, CancelAllAsyncMidCancelGuards) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  auto run_held_stop = [&](uint32_t dev_id, fit::function<void()> before_complete,
                           zx_status_t expected_status) {
    auto release_hold = HoldCommands(doorbell);
    auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(dev_id, 1));
    ASSERT_TRUE(doorbell->command_queued.signaled());

    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto stop = pending.pop_front();
    ASSERT_EQ(Control::FromTRB(stop->trb).Type(), Control::StopEndpointCommand);
    if (before_complete) {
      before_complete();
    }
    // Keep hold_commands == true across completion to trap SetTRDequeuePointer.
    doorbell->command_queued.Reset();
    stop->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(outcome->done);
    EXPECT_EQ(outcome->status, expected_status);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  };

  // 1. Mid-cancel state->Disconnect() while StopEndpoint is in flight drains
  // pending TRBs and skips SetTRDequeuePointer.
  ConnectDevice(1, USB_SPEED_HIGH);
  auto req1 = QueueBulkOutRequest(0);
  auto state1 = xhci->GetDeviceState(0);
  ASSERT_TRUE(state1);
  ASSERT_NO_FATAL_FAILURE(run_held_stop(
      0,
      [&] {
        fbl::AutoLock _(&state1->transaction_lock());
        state1->Disconnect();
      },
      ZX_OK));
  EXPECT_TRUE(req1->done.signaled());
  EXPECT_EQ(req1->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);

  // 2. Mid-cancel slot removal (ClearDeviceStateIfMatches) while StopEndpoint
  // is in flight drains pending TRBs and skips SetTRDequeuePointer.
  ConnectDevice(2, USB_SPEED_HIGH);
  auto req2 = QueueBulkOutRequest(1);
  auto state2 = xhci->GetDeviceState(1);
  ASSERT_TRUE(state2);
  // Prevent ~DeviceState() from issuing DisableSlotCommand after slot removal.
  auto reset_state2 = fit::defer([state2] { state2->ResetHci(); });
  ASSERT_NO_FATAL_FAILURE(
      run_held_stop(1, [&] { xhci->ClearDeviceStateIfMatches(1, state2.get()); }, ZX_OK));
  EXPECT_TRUE(req2->done.signaled());
  EXPECT_EQ(req2->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);

  // 3. Cleared slot ID (GetSlot() == 0) while StopEndpoint is in flight drains
  // pending TRBs and skips SetTRDequeuePointer.
  ConnectDevice(3, USB_SPEED_HIGH);
  auto req3 = QueueBulkOutRequest(2);
  auto state3 = xhci->GetDeviceState(2);
  ASSERT_TRUE(state3);
  ASSERT_NO_FATAL_FAILURE(run_held_stop(
      2,
      [&] {
        fbl::AutoLock _(&state3->transaction_lock());
        state3->SetDeviceInformation(0, 0, std::nullopt);
      },
      ZX_OK));
  EXPECT_TRUE(req3->done.signaled());
  EXPECT_EQ(req3->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);

  // 4. Deinitialized transfer ring while StopEndpoint is in flight returns
  // ZX_ERR_IO_NOT_PRESENT and skips SetTRDequeuePointer.
  ConnectDevice(4, USB_SPEED_HIGH);
  auto req4 = QueueBulkOutRequest(3);
  auto state4 = xhci->GetDeviceState(3);
  ASSERT_TRUE(state4);
  ASSERT_NO_FATAL_FAILURE(run_held_stop(
      3,
      [&] {
        fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> drained;
        Endpoint* ep = nullptr;
        {
          fbl::AutoLock _(&state4->transaction_lock());
          ep = &state4->GetEndpoint(0);
          drained = ep->transfer_ring().TakePendingTRBs();
          ep->transfer_ring().DeinitIfActive();
        }
        for (auto& trb : drained) {
          if (trb.request.has_value()) {
            ep->RequestComplete(ZX_ERR_IO_NOT_PRESENT, 0, std::move(*trb.request));
          }
        }
      },
      ZX_ERR_IO_NOT_PRESENT));
  EXPECT_TRUE(req4->done.signaled());
  EXPECT_EQ(req4->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciMmioHarness, CancelAllAsyncSkipsStaleRingGeneration) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  auto drain_endpoint = [](const fbl::RefPtr<DeviceState>& state, uint8_t ep_address) {
    fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> drained;
    Endpoint* ep = nullptr;
    {
      fbl::AutoLock _(&state->transaction_lock());
      ep = state->TryGetEndpoint(XhciEndpointIndex(ep_address) - 1);
      if (ep && ep->transfer_ring().active()) {
        drained = ep->transfer_ring().TakePendingTRBs();
      }
    }
    for (auto& trb : drained) {
      if (trb.request.has_value()) {
        ep->RequestComplete(ZX_ERR_IO_NOT_PRESENT, 0, std::move(*trb.request));
      }
    }
  };

  auto run_reinit_during_stop = [&](uint8_t port, uint8_t ep_address, bool initially_enabled,
                                    bool disconnect_after_reinit, zx_status_t expected_status) {
    ConnectDevice(port, USB_SPEED_HIGH);
    const uint32_t dev_id = port - 1;
    if (initially_enabled) {
      EnableEndpoint(dev_id, ep_address, false);
      xhci->RunUntilIdle();
    }
    auto state = xhci->GetDeviceState(dev_id);
    ASSERT_TRUE(state);
    auto cleanup = fit::defer([&] { drain_endpoint(state, ep_address); });

    uint64_t initial_token = 0;
    if (initially_enabled) {
      fbl::AutoLock _(&state->transaction_lock());
      initial_token = state->GetEndpoint(XhciEndpointIndex(ep_address) - 1).transfer_ring().token();
    }

    auto release_hold = HoldCommands(doorbell);
    auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(dev_id, ep_address));
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto stop_cmd = pending.pop_front();
    ASSERT_EQ(Control::FromTRB(stop_cmd->trb).Type(), Control::StopEndpointCommand);

    {
      fbl::AutoLock _(&state->transaction_lock());
      if (initially_enabled) {
        state->GetEndpoint(XhciEndpointIndex(ep_address) - 1).transfer_ring().DeinitIfActive();
      }
      ASSERT_OK(state->InitEndpoint(
          ep_address, &xhci->interrupter(state->GetInterrupterTarget()).ring(), nullptr));
      if (initially_enabled) {
        EXPECT_NE(state->GetEndpoint(XhciEndpointIndex(ep_address) - 1).transfer_ring().token(),
                  initial_token);
      }
    }
    auto new_req = QueueTrackedRequest(dev_id, ep_address, xhci);
    ASSERT_FALSE(new_req->done.signaled());

    if (disconnect_after_reinit) {
      fbl::AutoLock _(&state->transaction_lock());
      state->Disconnect();
    }

    // Keep hold_commands == true across completion to verify no
    // SetTRDequeuePointer command is queued for the new ring generation.
    doorbell->command_queued.Reset();
    stop_cmd->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(outcome->done);
    EXPECT_EQ(outcome->status, expected_status);
    EXPECT_FALSE(doorbell->command_queued.signaled());
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
    EXPECT_FALSE(new_req->done.signaled());
  };

  // 1. Re-initialized active ring while StopEndpoint is in flight returns
  // ZX_ERR_IO_NOT_PRESENT without canceling new-generation requests or queueing
  // SetTRDequeuePointer.
  ASSERT_NO_FATAL_FAILURE(run_reinit_during_stop(
      /*port=*/1, /*ep_address=*/0x01, /*initially_enabled=*/true,
      /*disconnect_after_reinit=*/false, ZX_ERR_IO_NOT_PRESENT));

  // 2. Re-initialized ring + Disconnect() while StopEndpoint is in flight does
  // not steal new-generation requests during the disconnecting drain path.
  ASSERT_NO_FATAL_FAILURE(run_reinit_during_stop(
      /*port=*/2, /*ep_address=*/0x01, /*initially_enabled=*/true,
      /*disconnect_after_reinit=*/true, ZX_OK));

  // 3. Previously uninitialized endpoint initialized while StopEndpoint is in
  // flight returns ZX_ERR_IO_NOT_PRESENT without canceling new requests.
  ASSERT_NO_FATAL_FAILURE(run_reinit_during_stop(
      /*port=*/3, /*ep_address=*/0x02, /*initially_enabled=*/false,
      /*disconnect_after_reinit=*/false, ZX_ERR_IO_NOT_PRESENT));

  // 4. Previously uninitialized endpoint initialized + Disconnect() while
  // StopEndpoint is in flight does not steal new requests on disconnect drain.
  ASSERT_NO_FATAL_FAILURE(run_reinit_during_stop(
      /*port=*/4, /*ep_address=*/0x02, /*initially_enabled=*/false,
      /*disconnect_after_reinit=*/true, ZX_OK));
}

TEST_F(XhciMmioHarness, CancelAllAsyncReentrantRequestCompleteGuards) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  auto run_reentrant_case =
      [&](uint8_t port, fit::function<void(uint32_t, const fbl::RefPtr<DeviceState>&)> mutate,
          bool reset_hci_on_exit = false) {
        ConnectDevice(port, USB_SPEED_HIGH);
        const uint32_t dev_id = port - 1;
        EnableEndpoint(dev_id, 1, false);
        xhci->RunUntilIdle();

        struct ReentrantState {
          fbl::RefPtr<DeviceState> state;
          fit::function<void(uint32_t, const fbl::RefPtr<DeviceState>&)> mutate;
          libsync::Completion done;
          std::atomic<zx_status_t> status{ZX_OK};
        };
        auto reentrant = std::make_shared<ReentrantState>();
        reentrant->state = xhci->GetDeviceState(dev_id);
        reentrant->mutate = std::move(mutate);
        ASSERT_TRUE(reentrant->state);
        auto defer_reset = fit::defer([reset_hci_on_exit, state = reentrant->state] {
          if (reset_hci_on_exit) {
            state->ResetHci();
          }
        });

        std::optional<TestRequest> req;
        ASSERT_OK(AllocateRequest(
            &req, dev_id, zx_system_get_page_size(), 0x01,
            [dev_id, reentrant](TestRequest r) {
              reentrant->mutate(dev_id, reentrant->state);
              reentrant->status.store(r.request()->response.status, std::memory_order_release);
              reentrant->done.Signal();
            },
            xhci));
        RequestQueue(std::move(*req), xhci);

        auto release_hold = HoldCommands(doorbell);
        auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(dev_id, 1));
        ASSERT_TRUE(doorbell->command_queued.signaled());

        auto pending = xhci->GetCommandRing()->TakePendingTRBs();
        ASSERT_EQ(pending.size_slow(), 1u);
        auto stop = pending.pop_front();
        ASSERT_EQ(Control::FromTRB(stop->trb).Type(), Control::StopEndpointCommand);

        // Keep hold_commands == true across completion to trap
        // SetTRDequeuePointer.
        doorbell->command_queued.Reset();
        stop->completer->complete_ok(&doorbell->success_event);
        xhci->RunUntilIdle();
        EXPECT_TRUE(outcome->done);
        EXPECT_EQ(outcome->status, ZX_ERR_IO_NOT_PRESENT);
        EXPECT_FALSE(doorbell->command_queued.signaled());
        EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
        EXPECT_TRUE(reentrant->done.signaled());
        EXPECT_EQ(reentrant->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
      };

  // Subcase 1: Re-entrant state->Disconnect() during RequestComplete.
  ASSERT_NO_FATAL_FAILURE(run_reentrant_case(1, [](uint32_t /*dev_id*/, const auto& state) {
    fbl::AutoLock _(&state->transaction_lock());
    state->Disconnect();
  }));

  // Subcase 2: Re-entrant ClearDeviceStateIfMatches() during RequestComplete.
  ASSERT_NO_FATAL_FAILURE(run_reentrant_case(
      2,
      [xhci](uint32_t dev_id, const auto& state) {
        xhci->ClearDeviceStateIfMatches(dev_id, state.get());
      },
      /*reset_hci_on_exit=*/true));

  // Subcase 3: Re-entrant GetSlot() == 0 during RequestComplete.
  ASSERT_NO_FATAL_FAILURE(run_reentrant_case(3, [](uint32_t /*dev_id*/, const auto& state) {
    fbl::AutoLock _(&state->transaction_lock());
    state->SetDeviceInformation(0, 0, std::nullopt);
  }));

  // Subcase 4: Re-entrant ring DeinitIfActive() during RequestComplete.
  ASSERT_NO_FATAL_FAILURE(run_reentrant_case(4, [](uint32_t /*dev_id*/, const auto& state) {
    fbl::AutoLock _(&state->transaction_lock());
    state->GetEndpoint(0).transfer_ring().DeinitIfActive();
  }));
}

TEST_F(XhciMmioHarness, CancelAllAsyncSkipsDequeueAfterReentrantRingReinit) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  ConnectDevice(1, USB_SPEED_HIGH);
  constexpr uint32_t kDevId = 0;
  EnableEndpoint(kDevId, 1, false);
  xhci->RunUntilIdle();

  struct ReentrantState {
    fbl::RefPtr<DeviceState> state;
    uint64_t initial_token = 0;
    uint64_t reinit_token = 0;
    zx_status_t reinit_status = ZX_ERR_INTERNAL;
    libsync::Completion done;
    std::atomic<zx_status_t> status{ZX_OK};
  };
  auto reentrant = std::make_shared<ReentrantState>();
  reentrant->state = xhci->GetDeviceState(kDevId);
  ASSERT_TRUE(reentrant->state);
  {
    fbl::AutoLock _(&reentrant->state->transaction_lock());
    reentrant->initial_token = reentrant->state->GetEndpoint(0).transfer_ring().token();
  }

  std::optional<TestRequest> req;
  ASSERT_OK(AllocateRequest(
      &req, kDevId, zx_system_get_page_size(), 0x01,
      [xhci, reentrant](TestRequest r) {
        {
          fbl::AutoLock _(&reentrant->state->transaction_lock());
          reentrant->state->GetEndpoint(0).transfer_ring().DeinitIfActive();
          reentrant->reinit_status = reentrant->state->InitEndpoint(
              1, &xhci->interrupter(reentrant->state->GetInterrupterTarget()).ring(), nullptr);
          reentrant->reinit_token = reentrant->state->GetEndpoint(0).transfer_ring().token();
        }
        reentrant->status.store(r.request()->response.status, std::memory_order_release);
        reentrant->done.Signal();
      },
      xhci));
  RequestQueue(std::move(*req), xhci);

  auto release_hold = HoldCommands(doorbell);
  auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(kDevId, 1));
  ASSERT_TRUE(doorbell->command_queued.signaled());

  auto pending = xhci->GetCommandRing()->TakePendingTRBs();
  ASSERT_EQ(pending.size_slow(), 1u);
  auto stop = pending.pop_front();
  ASSERT_EQ(Control::FromTRB(stop->trb).Type(), Control::StopEndpointCommand);

  // Keep hold_commands == true across completion to verify no
  // SetTRDequeuePointer command is queued for the stale new_ptr_phys.
  doorbell->command_queued.Reset();
  stop->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  EXPECT_TRUE(reentrant->done.signaled());
  EXPECT_OK(reentrant->reinit_status);
  EXPECT_NE(reentrant->reinit_token, reentrant->initial_token);
  {
    fbl::AutoLock _(&reentrant->state->transaction_lock());
    EXPECT_TRUE(reentrant->state->GetEndpoint(0).transfer_ring().active());
  }
  EXPECT_EQ(reentrant->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
  EXPECT_TRUE(outcome->done);
  EXPECT_EQ(outcome->status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_FALSE(doorbell->command_queued.signaled());
  EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
}

TEST_F(XhciMmioHarness, CancelAllAsyncSetTRDequeuePointerUsesCapturedEnqueueAndDcs) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  ConnectDevice(1, USB_SPEED_HIGH);
  constexpr uint32_t kDevId = 0;
  constexpr uint8_t kEpAddr = 0x01;
  EnableEndpoint(kDevId, kEpAddr, false);
  xhci->RunUntilIdle();
  auto state = xhci->GetDeviceState(kDevId);
  ASSERT_TRUE(state);

  auto run_pcs_case = [&](bool pcs, bool queue_reentrantly) {
    SCOPED_TRACE(testing::Message() << "pcs=" << pcs << " queue_reentrantly=" << queue_reentrantly);
    struct ReentrantState {
      UsbXhci* xhci = nullptr;
      fbl::RefPtr<DeviceState> state;
      std::optional<TestRequest> second_req;
      bool flip_pcs = false;
      libsync::Completion done;
      libsync::Completion second_done;
      std::atomic<zx_status_t> status{ZX_OK};
      std::atomic<zx_status_t> second_status{ZX_OK};
      std::atomic<bool> second_queued{false};
      std::atomic<zx_paddr_t> post_reentrant_ptr{0};
    };
    auto reentrant = std::make_shared<ReentrantState>();
    reentrant->xhci = xhci;
    reentrant->state = state;
    reentrant->flip_pcs = !pcs;
    // Break the reentrant -> second_req callback -> reentrant cycle on early
    // ASSERT_* failure before second_req is submitted.
    auto clear_second = fit::defer([reentrant] { reentrant->second_req.reset(); });
    if (queue_reentrantly) {
      ASSERT_OK(AllocateRequest(
          &reentrant->second_req, kDevId, zx_system_get_page_size(), kEpAddr,
          [reentrant](TestRequest r) {
            reentrant->second_status.store(r.request()->response.status, std::memory_order_release);
            reentrant->second_done.Signal();
          },
          xhci));
    }

    bool leftovers_drained = false;
    auto drain_leftovers = [&]() -> size_t {
      leftovers_drained = true;
      Endpoint* ep = nullptr;
      fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> leftovers;
      {
        fbl::AutoLock _(&state->transaction_lock());
        ep = &state->GetEndpoint(0);
        leftovers = ep->transfer_ring().TakePendingTRBs();
      }
      const size_t count = leftovers.size_slow();
      while (auto ctx = leftovers.pop_front()) {
        if (ctx->request.has_value()) {
          ep->RequestComplete(ZX_ERR_CANCELED, 0, std::move(*ctx->request));
        }
      }
      return count;
    };
    auto ensure_drained = fit::defer([&] {
      if (!leftovers_drained && reentrant->second_queued.load(std::memory_order_acquire)) {
        drain_leftovers();
      }
    });

    std::optional<TestRequest> req;
    ASSERT_OK(AllocateRequest(
        &req, kDevId, zx_system_get_page_size(), kEpAddr,
        [reentrant](TestRequest r) {
          if (reentrant->second_req.has_value() &&
              r.request()->response.status == ZX_ERR_CANCELED) {
            QueueRequestOn(std::move(*reentrant->second_req), reentrant->xhci);
            reentrant->second_req.reset();
            reentrant->second_queued.store(true, std::memory_order_release);
            fbl::AutoLock _(&reentrant->state->transaction_lock());
            auto& ring = reentrant->state->GetEndpoint(0).transfer_ring();
            TransferRing::State s = ring.SaveState();
            s.pcs = reentrant->flip_pcs;
            ring.Restore(s);
            auto after = ring.PeekEnqueueCommandRingControlRegister(0);
            if (after.is_ok()) {
              reentrant->post_reentrant_ptr.store(after->PTR(), std::memory_order_release);
            }
          }
          reentrant->status.store(r.request()->response.status, std::memory_order_release);
          reentrant->done.Signal();
        },
        xhci));
    RequestQueue(std::move(*req), xhci);

    CRCR expected;
    TransferRing::State saved{};
    zx::result<CRCR> peek = zx::error(ZX_ERR_INTERNAL);
    {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ring = state->GetEndpoint(0).transfer_ring();
      saved = ring.SaveState();
      TransferRing::State updated = saved;
      updated.pcs = pcs;
      ring.Restore(updated);
      peek = ring.PeekEnqueueCommandRingControlRegister(0);
    }
    auto restore_pcs = fit::defer([&] {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ring = state->GetEndpoint(0).transfer_ring();
      TransferRing::State cur = ring.SaveState();
      cur.pcs = saved.pcs;
      ring.Restore(cur);
    });
    ASSERT_OK(peek.status_value());
    expected = peek.value();

    auto release_hold = HoldCommands(doorbell);
    auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(kDevId, kEpAddr));
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto stop = pending.pop_front();
    ASSERT_EQ(Control::FromTRB(stop->trb).Type(), Control::StopEndpointCommand);

    doorbell->command_queued.Reset();
    stop->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    ASSERT_TRUE(reentrant->done.signaled());
    EXPECT_EQ(reentrant->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
    ASSERT_TRUE(doorbell->command_queued.signaled());
    pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto deq_cmd = pending.pop_front();
    ASSERT_EQ(Control::FromTRB(deq_cmd->trb).Type(), Control::SetTrDequeuePointerCommand);
    SetTRDequeuePointer deq_trb;
    static_cast<TRB&>(deq_trb) = *deq_cmd->trb;
    EXPECT_EQ(deq_trb.ptr & ~0xfULL, expected.PTR());
    EXPECT_EQ(deq_trb.DCS(), static_cast<uint64_t>(pcs));
    EXPECT_EQ(deq_trb.SCT(), 0u);
    // The queue_reentrantly cases model pre-completion snapshot ordering only;
    // on real hardware the re-entrant doorbell restarts the Stopped endpoint
    // (causing SetTRDequeuePointer Context State Error per xHCI 1.2 §4.6.10
    // and allowing DMA into already-completed request buffers) until doorbell
    // fencing lands in https://fxrev.dev/2061172 and request pinning lands in
    // https://fxrev.dev/2011901.
    if (queue_reentrantly) {
      EXPECT_TRUE(reentrant->second_queued.load(std::memory_order_acquire));
      const zx_paddr_t after_ptr = reentrant->post_reentrant_ptr.load(std::memory_order_acquire);
      EXPECT_NE(after_ptr, 0u);
      EXPECT_NE(after_ptr, expected.PTR());
    }

    deq_cmd->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(outcome->done);
    EXPECT_OK(outcome->status);

    if (queue_reentrantly) {
      EXPECT_EQ(drain_leftovers(), 1u);
      EXPECT_TRUE(reentrant->second_done.signaled());
      EXPECT_EQ(reentrant->second_status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
    }
  };

  ASSERT_NO_FATAL_FAILURE(run_pcs_case(/*pcs=*/true, /*queue_reentrantly=*/false));
  ASSERT_NO_FATAL_FAILURE(run_pcs_case(/*pcs=*/false, /*queue_reentrantly=*/false));
  ASSERT_NO_FATAL_FAILURE(run_pcs_case(/*pcs=*/true, /*queue_reentrantly=*/true));
  ASSERT_NO_FATAL_FAILURE(run_pcs_case(/*pcs=*/false, /*queue_reentrantly=*/true));
}

TEST_F(XhciMmioHarness, CancelAllAsyncSkipsSetTRDequeuePointerWhenEmpty) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  ConnectDevice(1, USB_SPEED_HIGH);
  constexpr uint32_t kDevId = 0;
  constexpr uint8_t kEpAddr = 0x01;
  EnableEndpoint(kDevId, kEpAddr, false);
  xhci->RunUntilIdle();

  auto release_hold = HoldCommands(doorbell);
  auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(kDevId, kEpAddr));
  ASSERT_TRUE(doorbell->command_queued.signaled());
  auto pending = xhci->GetCommandRing()->TakePendingTRBs();
  ASSERT_EQ(pending.size_slow(), 1u);
  auto stop = pending.pop_front();
  ASSERT_EQ(Control::FromTRB(stop->trb).Type(), Control::StopEndpointCommand);

  doorbell->command_queued.Reset();
  stop->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  EXPECT_FALSE(doorbell->command_queued.signaled());
  EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  EXPECT_TRUE(outcome->done);
  EXPECT_OK(outcome->status);
}

class XhciCancelAllDequeueTest : public XhciMmioHarness {
 protected:
  static constexpr uint8_t kEpAddr = 0x01;

  struct RingDeqState {
    TRB* deq;
    TRB* enq;
    uint64_t gen;
    bool at_enq;
  };

  struct PendingCancel {
    std::shared_ptr<AsyncOutcome> outcome;
    std::unique_ptr<TRBContext> deq_cmd;
  };

  static RingDeqState ReadRingDeq(const fbl::RefPtr<DeviceState>& state) {
    fbl::AutoLock _(&state->transaction_lock());
    auto& ring = state->GetEndpoint(0).transfer_ring();
    return {ring.dequeue_trb_for_testing(), ring.SaveState().trbs, ring.dequeue_generation(),
            ring.IsDequeueAtEnqueueForTesting()};
  }

  static size_t DrainPending(const fbl::RefPtr<DeviceState>& state) {
    Endpoint* ep = nullptr;
    fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> leftovers;
    {
      fbl::AutoLock _(&state->transaction_lock());
      ep = &state->GetEndpoint(0);
      leftovers = ep->transfer_ring().TakePendingTRBs();
    }
    const size_t count = leftovers.size_slow();
    while (auto ctx = leftovers.pop_front()) {
      if (ctx->request.has_value()) {
        ep->RequestComplete(ZX_ERR_CANCELED, 0, std::move(*ctx->request));
      }
    }
    return count;
  }

  PendingCancel StartCancelToDequeue(UsbXhci* xhci, CommandDoorbellControl* doorbell,
                                     uint32_t dev_id) {
    auto req = QueueTrackedRequest(dev_id, kEpAddr, xhci);
    EXPECT_FALSE(req->done.signaled());
    doorbell->command_queued.Reset();
    auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(dev_id, kEpAddr));
    EXPECT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    const size_t stop_count = pending.size_slow();
    EXPECT_EQ(stop_count, 1u);
    if (stop_count != 1u) {
      return {outcome, nullptr};
    }
    auto stop = pending.pop_front();
    EXPECT_EQ(Control::FromTRB(stop->trb).Type(), Control::StopEndpointCommand);
    doorbell->command_queued.Reset();
    stop->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(req->done.signaled());
    EXPECT_EQ(req->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
    EXPECT_TRUE(doorbell->command_queued.signaled());
    pending = xhci->GetCommandRing()->TakePendingTRBs();
    const size_t deq_count = pending.size_slow();
    EXPECT_EQ(deq_count, 1u);
    if (deq_count != 1u) {
      return {outcome, nullptr};
    }
    auto deq_cmd = pending.pop_front();
    EXPECT_EQ(Control::FromTRB(deq_cmd->trb).Type(), Control::SetTrDequeuePointerCommand);
    return {outcome, std::move(deq_cmd)};
  }

  void RunGuardCase(const char* label, uint8_t port,
                    ScopedControl<CommandDoorbellControl>& doorbell,
                    fit::function<void(uint32_t, const fbl::RefPtr<DeviceState>&)> mutate,
                    bool reset_hci_on_exit = false) {
    SCOPED_TRACE(label);
    UsbXhci* xhci = driver_test().driver();
    auto restore_enabled = fit::defer([this] { SetControllerEnabled(true); });
    ConnectDevice(port, USB_SPEED_HIGH);
    const uint32_t dev_id = port - 1;
    EnableEndpoint(dev_id, kEpAddr, false);
    xhci->RunUntilIdle();
    auto state = xhci->GetDeviceState(dev_id);
    ASSERT_TRUE(state);
    auto defer_reset = fit::defer([reset_hci_on_exit, state] {
      if (reset_hci_on_exit) {
        state->ResetHci();
      }
    });
    auto release_hold = HoldCommands(doorbell);
    PendingCancel cancel = StartCancelToDequeue(xhci, doorbell.get(), dev_id);
    ASSERT_NE(cancel.deq_cmd, nullptr);
    ASSERT_NO_FATAL_FAILURE(mutate(dev_id, state));
    const RingDeqState before = ReadRingDeq(state);

    cancel.deq_cmd->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(cancel.outcome->done);
    EXPECT_OK(cancel.outcome->status);
    const RingDeqState after = ReadRingDeq(state);
    EXPECT_EQ(after.deq, before.deq);
    EXPECT_EQ(after.gen, before.gen);
  }
};

TEST_F(XhciCancelAllDequeueTest, AdvancesDequeueOnSuccessToCapturedEnqueue) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();
  ConnectDevice(1, USB_SPEED_HIGH);
  constexpr uint32_t kDevId = 0;
  EnableEndpoint(kDevId, kEpAddr, false);
  xhci->RunUntilIdle();
  auto state = xhci->GetDeviceState(kDevId);
  ASSERT_TRUE(state);

  auto release_hold = HoldCommands(doorbell);
  const RingDeqState initial = ReadRingDeq(state);
  EXPECT_TRUE(initial.at_enq);

  PendingCancel cancel = StartCancelToDequeue(xhci, doorbell.get(), kDevId);
  ASSERT_NE(cancel.deq_cmd, nullptr);
  const RingDeqState mid = ReadRingDeq(state);
  EXPECT_EQ(mid.deq, initial.deq);
  EXPECT_NE(mid.enq, initial.deq);
  EXPECT_EQ(mid.gen, initial.gen);
  EXPECT_FALSE(mid.at_enq);

  // Queue a subsequent request while SetTRDequeuePointer is in flight; success
  // must advance dequeue_trb_ to the captured snapshot, not past the new TRB.
  auto later_req = QueueTrackedRequest(kDevId, kEpAddr, xhci);
  auto drain_later = fit::defer([&] { DrainPending(state); });
  EXPECT_NE(ReadRingDeq(state).enq, mid.enq);

  cancel.deq_cmd->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  EXPECT_TRUE(cancel.outcome->done);
  EXPECT_OK(cancel.outcome->status);
  const RingDeqState after = ReadRingDeq(state);
  EXPECT_EQ(after.deq, mid.enq);
  EXPECT_EQ(after.gen, initial.gen + 1);
  EXPECT_FALSE(after.at_enq);

  drain_later.cancel();
  EXPECT_EQ(DrainPending(state), 1u);
  EXPECT_TRUE(later_req->done.signaled());
  EXPECT_STATUS(later_req->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
}

TEST_F(XhciCancelAllDequeueTest, DoesNotAdvanceDequeueOnSetDequeueFailure) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();
  ConnectDevice(1, USB_SPEED_HIGH);
  constexpr uint32_t kDevId = 0;
  EnableEndpoint(kDevId, kEpAddr, false);
  xhci->RunUntilIdle();
  auto state = xhci->GetDeviceState(kDevId);
  ASSERT_TRUE(state);

  auto release_hold = HoldCommands(doorbell);
  {
    const RingDeqState initial = ReadRingDeq(state);
    PendingCancel cancel = StartCancelToDequeue(xhci, doorbell.get(), kDevId);
    ASSERT_NE(cancel.deq_cmd, nullptr);
    CommandCompletionEvent err_event{};
    err_event.set_CompletionCode(CommandCompletionEvent::ContextStateError);
    cancel.deq_cmd->completer->complete_ok(&err_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(cancel.outcome->done);
    EXPECT_STATUS(cancel.outcome->status, ZX_ERR_IO);
    const RingDeqState after = ReadRingDeq(state);
    EXPECT_EQ(after.deq, initial.deq);
    EXPECT_EQ(after.gen, initial.gen);
    EXPECT_FALSE(after.at_enq);
  }
  {
    const RingDeqState initial = ReadRingDeq(state);
    PendingCancel cancel = StartCancelToDequeue(xhci, doorbell.get(), kDevId);
    ASSERT_NE(cancel.deq_cmd, nullptr);
    cancel.deq_cmd->completer->complete_error(ZX_ERR_CANCELED);
    xhci->RunUntilIdle();
    EXPECT_TRUE(cancel.outcome->done);
    EXPECT_STATUS(cancel.outcome->status, ZX_ERR_CANCELED);
    const RingDeqState after = ReadRingDeq(state);
    EXPECT_EQ(after.deq, initial.deq);
    EXPECT_EQ(after.gen, initial.gen);
  }
}

TEST_F(XhciCancelAllDequeueTest, DoesNotRewindWhenGenerationChangesDuringCallback) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();
  ConnectDevice(1, USB_SPEED_HIGH);
  constexpr uint32_t kDevId = 0;
  EnableEndpoint(kDevId, kEpAddr, false);
  xhci->RunUntilIdle();
  auto state = xhci->GetDeviceState(kDevId);
  ASSERT_TRUE(state);

  struct ReentrantState {
    UsbXhci* xhci = nullptr;
    fbl::RefPtr<DeviceState> state;
    std::optional<TestRequest> newer_req;
    std::atomic<zx_status_t> complete_status{ZX_ERR_INTERNAL};
    std::atomic<TRB*> completed_trb{nullptr};
    libsync::Completion done;
    libsync::Completion newer_done;
    std::atomic<zx_status_t> status{ZX_OK};
    std::atomic<zx_status_t> newer_status{ZX_OK};
  };
  auto reentrant = std::make_shared<ReentrantState>();
  reentrant->xhci = xhci;
  reentrant->state = state;
  auto clear_newer = fit::defer([reentrant] { reentrant->newer_req.reset(); });
  ASSERT_OK(AllocateRequest(
      &reentrant->newer_req, kDevId, zx_system_get_page_size(), kEpAddr,
      [reentrant](TestRequest r) {
        reentrant->newer_status.store(r.request()->response.status, std::memory_order_release);
        reentrant->newer_done.Signal();
      },
      xhci));
  std::optional<TestRequest> req;
  ASSERT_OK(AllocateRequest(
      &req, kDevId, zx_system_get_page_size(), kEpAddr,
      [reentrant](TestRequest r) {
        if (reentrant->newer_req.has_value() && r.request()->response.status == ZX_ERR_CANCELED) {
          QueueRequestOn(std::move(*reentrant->newer_req), reentrant->xhci);
          reentrant->newer_req.reset();
          Endpoint* ep = nullptr;
          std::unique_ptr<TRBContext> completed_ctx;
          TRB* trb = nullptr;
          zx_status_t st = ZX_ERR_INTERNAL;
          {
            fbl::AutoLock _(&reentrant->state->transaction_lock());
            ep = &reentrant->state->GetEndpoint(0);
            trb = ep->transfer_ring().SaveState().trbs;
            st = ep->transfer_ring().CompleteTRB(trb, &completed_ctx);
          }
          if (completed_ctx && completed_ctx->request.has_value()) {
            ep->RequestComplete(st == ZX_OK ? ZX_OK : ZX_ERR_CANCELED, 0,
                                std::move(*completed_ctx->request));
          }
          reentrant->completed_trb.store(trb, std::memory_order_release);
          reentrant->complete_status.store(st, std::memory_order_release);
        }
        reentrant->status.store(r.request()->response.status, std::memory_order_release);
        reentrant->done.Signal();
      },
      xhci));
  RequestQueue(std::move(*req), xhci);

  const uint64_t initial_gen = ReadRingDeq(state).gen;
  auto release_hold = HoldCommands(doorbell);
  auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(kDevId, kEpAddr));
  ASSERT_TRUE(doorbell->command_queued.signaled());
  auto pending = xhci->GetCommandRing()->TakePendingTRBs();
  ASSERT_EQ(pending.size_slow(), 1u);
  auto stop = pending.pop_front();
  ASSERT_EQ(Control::FromTRB(stop->trb).Type(), Control::StopEndpointCommand);

  doorbell->command_queued.Reset();
  stop->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  EXPECT_TRUE(reentrant->done.signaled());
  EXPECT_STATUS(reentrant->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
  EXPECT_OK(reentrant->complete_status.load(std::memory_order_acquire));
  EXPECT_TRUE(reentrant->newer_done.signaled());
  EXPECT_OK(reentrant->newer_status.load(std::memory_order_acquire));
  // SetTRDequeuePointer is still submitted (an unordered generation bump may
  // be from an older cancel), but Success must not rewind dequeue_trb_ back to
  // the pre-callback snapshot.
  ASSERT_TRUE(doorbell->command_queued.signaled());
  pending = xhci->GetCommandRing()->TakePendingTRBs();
  ASSERT_EQ(pending.size_slow(), 1u);
  auto deq_cmd = pending.pop_front();
  ASSERT_EQ(Control::FromTRB(deq_cmd->trb).Type(), Control::SetTrDequeuePointerCommand);
  deq_cmd->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  EXPECT_TRUE(outcome->done);
  EXPECT_OK(outcome->status);
  const RingDeqState after = ReadRingDeq(state);
  EXPECT_EQ(after.deq, reentrant->completed_trb.load(std::memory_order_acquire));
  EXPECT_EQ(after.gen, initial_gen + 1);
}

TEST_F(XhciCancelAllDequeueTest, DoesNotRewindDequeueAfterInFlightCompletion) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();
  ConnectDevice(1, USB_SPEED_HIGH);
  constexpr uint32_t kDevId = 0;
  EnableEndpoint(kDevId, kEpAddr, false);
  xhci->RunUntilIdle();
  auto state = xhci->GetDeviceState(kDevId);
  ASSERT_TRUE(state);

  auto release_hold = HoldCommands(doorbell);
  PendingCancel cancel = StartCancelToDequeue(xhci, doorbell.get(), kDevId);
  ASSERT_NE(cancel.deq_cmd, nullptr);
  const RingDeqState pre_complete = ReadRingDeq(state);

  auto newer_req = QueueTrackedRequest(kDevId, kEpAddr, xhci);
  auto drain_newer = fit::defer([&] { DrainPending(state); });
  std::unique_ptr<TRBContext> completed_ctx;
  Endpoint* ep = nullptr;
  TRB* newer_trb = nullptr;
  zx_status_t complete_status = ZX_ERR_INTERNAL;
  {
    fbl::AutoLock _(&state->transaction_lock());
    ep = &state->GetEndpoint(0);
    newer_trb = ep->transfer_ring().SaveState().trbs;
    complete_status = ep->transfer_ring().CompleteTRB(newer_trb, &completed_ctx);
  }
  if (completed_ctx && completed_ctx->request.has_value()) {
    ep->RequestComplete(complete_status == ZX_OK ? ZX_OK : ZX_ERR_CANCELED, 0,
                        std::move(*completed_ctx->request));
  }
  ASSERT_OK(complete_status);
  drain_newer.cancel();
  EXPECT_TRUE(newer_req->done.signaled());
  EXPECT_OK(newer_req->status.load(std::memory_order_acquire));

  const RingDeqState post_complete = ReadRingDeq(state);
  EXPECT_EQ(post_complete.deq, newer_trb);
  EXPECT_EQ(post_complete.gen, pre_complete.gen + 1);

  cancel.deq_cmd->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  EXPECT_TRUE(cancel.outcome->done);
  EXPECT_OK(cancel.outcome->status);
  const RingDeqState final_state = ReadRingDeq(state);
  EXPECT_EQ(final_state.deq, newer_trb);
  EXPECT_NE(final_state.deq, pre_complete.enq);
  EXPECT_EQ(final_state.gen, post_complete.gen);
  EXPECT_TRUE(final_state.at_enq);
}

TEST_F(XhciCancelAllDequeueTest, SkipsDequeueAdvanceOnTeardownGuards) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  ASSERT_NO_FATAL_FAILURE(RunGuardCase(
      "halted", 1, doorbell, [this](uint32_t, const auto&) { SetControllerEnabled(false); }));
  ASSERT_NO_FATAL_FAILURE(RunGuardCase(
      "uninstalled", 2, doorbell,
      [xhci](uint32_t dev_id, const auto& state) {
        xhci->ClearDeviceStateIfMatches(dev_id, state.get());
      },
      /*reset_hci_on_exit=*/true));
  ASSERT_NO_FATAL_FAILURE(
      RunGuardCase("disconnecting", 3, doorbell, [](uint32_t, const auto& state) {
        fbl::AutoLock _(&state->transaction_lock());
        state->Disconnect();
      }));
  ASSERT_NO_FATAL_FAILURE(RunGuardCase("slot_zero", 4, doorbell, [](uint32_t, const auto& state) {
    fbl::AutoLock _(&state->transaction_lock());
    state->SetDeviceInformation(0, 0, std::nullopt);
  }));
}

TEST_F(XhciCancelAllDequeueTest, SkipsDequeueAdvanceOnRingLifecycleChange) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  ASSERT_NO_FATAL_FAILURE(RunGuardCase("reinit", 1, doorbell, [xhci](uint32_t, const auto& state) {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_OK(state->GetEndpoint(0).transfer_ring().DeinitIfActive());
    ASSERT_OK(state->InitEndpoint(kEpAddr, &xhci->interrupter(state->GetInterrupterTarget()).ring(),
                                  nullptr));
  }));
  ASSERT_NO_FATAL_FAILURE(RunGuardCase("deinit", 2, doorbell, [](uint32_t, const auto& state) {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_OK(state->GetEndpoint(0).transfer_ring().DeinitIfActive());
  }));
}

TEST_F(XhciCancelAllDequeueTest, CompleteCancelToSnapshotUsesFakePhysToVirt) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();
  ConnectDevice(1, USB_SPEED_HIGH);
  constexpr uint32_t kDevId = 0;
  EnableEndpoint(kDevId, kEpAddr, false);
  xhci->RunUntilIdle();
  auto state = xhci->GetDeviceState(kDevId);
  ASSERT_TRUE(state);

  auto first = QueueTrackedRequest(kDevId, kEpAddr, xhci);
  auto drain_all = fit::defer([&] { DrainPending(state); });
  zx::result<TransferRing::EnqueueSnapshot> snap = zx::error(ZX_ERR_INTERNAL);
  TRB* initial_deq = nullptr;
  TRB* expected_deq = nullptr;
  uint64_t initial_gen = 0;
  {
    fbl::AutoLock _(&state->transaction_lock());
    auto& ring = state->GetEndpoint(0).transfer_ring();
    initial_gen = ring.dequeue_generation();
    initial_deq = ring.dequeue_trb_for_testing();
    expected_deq = ring.SaveState().trbs;
    snap = ring.PeekEnqueueSnapshot(0);
    ring.set_resynchronize(true);
  }
  ASSERT_OK(snap.status_value());
  EXPECT_EQ(snap->last_pending_seq, 1u);
  EXPECT_NE(expected_deq, initial_deq);

  auto second = QueueTrackedRequest(kDevId, kEpAddr, xhci);
  Endpoint* ep = nullptr;
  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> retired;
  bool resync_after = true;
  {
    fbl::AutoLock _(&state->transaction_lock());
    ep = &state->GetEndpoint(0);
    retired = ep->transfer_ring().CompleteCancelToSnapshot(*snap, /*advance_dequeue=*/true);
    resync_after = ep->transfer_ring().resynchronize();
  }
  size_t retired_count = 0;
  while (auto ctx = retired.pop_front()) {
    ++retired_count;
    if (ctx->request.has_value()) {
      ep->RequestComplete(ZX_ERR_CANCELED, 0, std::move(*ctx->request));
    }
  }
  EXPECT_EQ(retired_count, 1u);
  EXPECT_TRUE(first->done.signaled());
  EXPECT_STATUS(first->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
  EXPECT_FALSE(second->done.signaled());
  EXPECT_FALSE(resync_after);

  RingDeqState after = ReadRingDeq(state);
  EXPECT_EQ(after.deq, expected_deq);
  EXPECT_EQ(after.gen, initial_gen);
  EXPECT_FALSE(after.at_enq);

  EXPECT_EQ(DrainPending(state), 1u);
  EXPECT_TRUE(second->done.signaled());
  EXPECT_STATUS(second->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);

  // Exercise AddTRB()'s sequence assignment, unmapped lookup, and non-contig
  // FakeTRB resolution through the inline CompleteCancelToSnapshot() path.
  zx::result<TransferRing::EnqueueSnapshot> add_snap = zx::error(ZX_ERR_INTERNAL);
  TRB* add_deq = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    auto& ring = state->GetEndpoint(0).transfer_ring();
    auto ctx = ring.AllocateContext();
    ASSERT_NE(ctx, nullptr);
    ASSERT_OK(ring.AddTRB(TRB{}, std::move(ctx)));
    add_deq = ring.SaveState().trbs;
    add_snap = ring.PeekEnqueueSnapshot(0);
  }
  ASSERT_OK(add_snap.status_value());
  EXPECT_EQ(add_snap->last_pending_seq, 3u);
  EXPECT_NE(add_deq, expected_deq);

  ASSERT_EQ(FindTRBByPhys(0x1000), nullptr);
  TransferRing::EnqueueSnapshot unmapped = *add_snap;
  unmapped.crcr = CRCR::Get(0).FromValue(0x1000);
  {
    fbl::AutoLock _(&state->transaction_lock());
    auto& ring = state->GetEndpoint(0).transfer_ring();
    EXPECT_EQ(ring.CompleteCancelToSnapshot(unmapped, /*advance_dequeue=*/true).size_slow(), 1u);
    EXPECT_EQ(ring.dequeue_trb_for_testing(), expected_deq);
    EXPECT_TRUE(ring.CompleteCancelToSnapshot(*add_snap, /*advance_dequeue=*/true).is_empty());
  }
  after = ReadRingDeq(state);
  EXPECT_EQ(after.deq, add_deq);
  EXPECT_EQ(after.gen, initial_gen);

  drain_all.cancel();
}

TEST_F(XhciMmioHarness, CancelAllAsyncReturnsErrorAfterCompletingOnPeekFailure) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  ConnectDevice(1, USB_SPEED_HIGH);
  constexpr uint32_t kDevId = 0;
  constexpr uint8_t kEpAddr = 0x01;
  EnableEndpoint(kDevId, kEpAddr, false);
  xhci->RunUntilIdle();
  auto state = xhci->GetDeviceState(kDevId);
  ASSERT_TRUE(state);

  auto req = QueueTrackedRequest(kDevId, kEpAddr, xhci);
  ASSERT_FALSE(req->done.signaled());

  auto release_hold = HoldCommands(doorbell);
  auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(kDevId, kEpAddr));
  ASSERT_TRUE(doorbell->command_queued.signaled());
  auto pending = xhci->GetCommandRing()->TakePendingTRBs();
  ASSERT_EQ(pending.size_slow(), 1u);
  auto stop = pending.pop_front();
  ASSERT_EQ(Control::FromTRB(stop->trb).Type(), Control::StopEndpointCommand);

  TRB unmapped_trb{};
  TransferRing::State saved{};
  {
    fbl::AutoLock _(&state->transaction_lock());
    auto& ring = state->GetEndpoint(0).transfer_ring();
    saved = ring.SaveState();
    ring.Restore(TransferRing::State{.trbs = &unmapped_trb, .pcs = saved.pcs});
  }
  auto restore_ring = fit::defer([&] {
    fbl::AutoLock _(&state->transaction_lock());
    state->GetEndpoint(0).transfer_ring().Restore(saved);
  });

  doorbell->command_queued.Reset();
  stop->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  EXPECT_TRUE(req->done.signaled());
  EXPECT_EQ(req->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
  EXPECT_FALSE(doorbell->command_queued.signaled());
  EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  EXPECT_TRUE(outcome->done);
  EXPECT_STATUS(outcome->status, ZX_ERR_BAD_STATE);
}

TEST_F(XhciMmioHarness, ResetEndpointAndCancelAllHoldTransactionLockAndCompleteDequeue) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(0, 1, false);
  xhci->RunUntilIdle();
  auto state = xhci->GetDeviceState(0);
  ASSERT_TRUE(state);
  EXPECT_FALSE(xhci->IsDeviceStateInstalled(0, nullptr));
  EXPECT_FALSE(xhci->IsDeviceStateInstalled(1, nullptr));
  EXPECT_FALSE(
      xhci->IsDeviceStateInstalled(static_cast<uint32_t>(xhci->DeviceStateCount()), state.get()));
  EXPECT_TRUE(xhci->IsDeviceStateInstalled(0, state.get()));

  // Probe state->transaction_lock() from another thread so C11 mtx_trylock is
  // never invoked on the thread that holds the non-recursive mutex.
  auto is_transaction_lock_held = [&]() -> bool {
    int trylock_rc = thrd_error;
    std::thread probe([&]() __TA_NO_THREAD_SAFETY_ANALYSIS {
      trylock_rc = mtx_trylock(state->transaction_lock().GetInternal());
      if (trylock_rc == thrd_success) {
        mtx_unlock(state->transaction_lock().GetInternal());
      }
    });
    probe.join();
    return trylock_rc == thrd_busy;
  };

  struct ProbeState {
    std::atomic<bool> active{false};
    std::atomic<bool> saw_doorbell{false};
    std::atomic<bool> lock_held{false};
  };
  auto probe = std::make_shared<ProbeState>();
  // Install a probe listener that records transaction_lock_ state synchronously
  // during Doorbell 0 writes; restore before local state leaves scope.
  auto clear_listener = fit::defer([this] { SetDoorbellListener([](uint8_t, uint8_t) {}); });
  SetDoorbellListener([&, probe](uint8_t db, uint8_t /*target*/) {
    if (db != 0 || !probe->active.load(std::memory_order_acquire)) {
      return;
    }
    probe->lock_held.store(is_transaction_lock_held(), std::memory_order_release);
    probe->saw_doorbell.store(true, std::memory_order_release);
  });

  auto reset_probe = [&] {
    probe->saw_doorbell.store(false, std::memory_order_release);
    probe->lock_held.store(false, std::memory_order_release);
    probe->active.store(true, std::memory_order_release);
  };

  // 1. UsbHciResetEndpointAsync holds transaction_lock_ across both
  // ResetEndpoint and SetTRDequeuePointer and clears stall on success.
  {
    fbl::AutoLock _(&state->transaction_lock());
    state->GetEndpoint(0).transfer_ring().set_stall(true);
  }
  reset_probe();
  auto reset_outcome = ScheduleAsync(xhci->UsbHciResetEndpointAsync(0, 0x01, state));
  ASSERT_TRUE(probe->saw_doorbell.load(std::memory_order_acquire));
  EXPECT_TRUE(probe->lock_held.load(std::memory_order_acquire));
  auto pending = xhci->GetCommandRing()->TakePendingTRBs();
  ASSERT_EQ(pending.size_slow(), 1u);
  auto reset_cmd = pending.pop_front();
  ASSERT_EQ(Control::FromTRB(reset_cmd->trb).Type(), Control::ResetEndpointCommand);

  reset_probe();
  reset_cmd->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  ASSERT_TRUE(probe->saw_doorbell.load(std::memory_order_acquire));
  EXPECT_TRUE(probe->lock_held.load(std::memory_order_acquire));
  pending = xhci->GetCommandRing()->TakePendingTRBs();
  ASSERT_EQ(pending.size_slow(), 1u);
  auto reset_deq = pending.pop_front();
  ASSERT_EQ(Control::FromTRB(reset_deq->trb).Type(), Control::SetTrDequeuePointerCommand);

  reset_deq->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  EXPECT_TRUE(reset_outcome->done);
  EXPECT_OK(reset_outcome->status);
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_FALSE(state->GetEndpoint(0).transfer_ring().stalled());
  }

  // 2. UsbHciCancelAllAsync holds transaction_lock_ across both StopEndpoint
  // and SetTRDequeuePointer, drains pending TRBs, and completes SetTRDequeue
  // (both Success -> ZX_OK and ContextStateError -> ZX_ERR_IO).
  auto run_cancel_dequeue = [&](CommandCompletionEvent* deq_event, zx_status_t expected_status) {
    probe->active.store(false, std::memory_order_release);
    auto req = QueueTrackedRequest(0, 0x01, xhci);
    ASSERT_FALSE(req->done.signaled());

    reset_probe();
    auto cancel_outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(0, 0x01));
    ASSERT_TRUE(probe->saw_doorbell.load(std::memory_order_acquire));
    EXPECT_TRUE(probe->lock_held.load(std::memory_order_acquire));
    auto cmds = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(cmds.size_slow(), 1u);
    auto stop_cmd = cmds.pop_front();
    ASSERT_EQ(Control::FromTRB(stop_cmd->trb).Type(), Control::StopEndpointCommand);

    reset_probe();
    stop_cmd->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(req->done.signaled());
    EXPECT_EQ(req->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
    ASSERT_TRUE(probe->saw_doorbell.load(std::memory_order_acquire));
    EXPECT_TRUE(probe->lock_held.load(std::memory_order_acquire));
    cmds = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(cmds.size_slow(), 1u);
    auto deq_cmd = cmds.pop_front();
    ASSERT_EQ(Control::FromTRB(deq_cmd->trb).Type(), Control::SetTrDequeuePointerCommand);
    SetTRDequeuePointer deq_trb;
    static_cast<TRB&>(deq_trb) = *deq_cmd->trb;
    EXPECT_EQ(deq_trb.SLOT(), 1u);
    EXPECT_EQ(deq_trb.ENDPOINT(), static_cast<uint32_t>(XhciEndpointIndex(0x01) + 1));
    EXPECT_NE(deq_trb.ptr, 0u);
    EXPECT_EQ(deq_trb.DCS(), 1u);
    EXPECT_EQ(deq_trb.SCT(), 0u);

    deq_cmd->completer->complete_ok(deq_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(cancel_outcome->done);
    EXPECT_EQ(cancel_outcome->status, expected_status);
  };

  ASSERT_NO_FATAL_FAILURE(run_cancel_dequeue(&doorbell->success_event, ZX_OK));
  ASSERT_NO_FATAL_FAILURE(run_cancel_dequeue(&doorbell->error_event, ZX_ERR_IO));
  probe->active.store(false, std::memory_order_release);
}

TEST_F(XhciMmioHarness, ResetEndpointDisconnectDuringSetTRDequeueDoesNotClearStall) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(0, 1, false);
  ConnectDevice(2, USB_SPEED_HIGH);
  EnableEndpoint(1, 1, false);
  xhci->RunUntilIdle();
  auto state = xhci->GetDeviceState(0);
  auto state2 = xhci->GetDeviceState(1);
  ASSERT_TRUE(state);
  ASSERT_TRUE(state2);

  // Stop auto-completing commands so ResetEndpoint and SetTRDequeuePointer stay
  // queued on the command ring for deterministic step-by-step completion.
  SetDoorbellListener([](uint8_t, uint8_t) {});

  // 1. Disconnecting while SetTRDequeuePointer is in flight rejects the
  //    completion without clearing stalled_ even though ring remains active.
  {
    fbl::AutoLock _(&state->transaction_lock());
    state->GetEndpoint(0).transfer_ring().set_stall(true);
  }
  auto outcome = ScheduleAsync(xhci->UsbHciResetEndpointAsync(0, 0x01, state));
  auto pending = xhci->GetCommandRing()->TakePendingTRBs();
  ASSERT_EQ(pending.size_slow(), 1u);
  auto reset_cmd = pending.pop_front();
  reset_cmd->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  pending = xhci->GetCommandRing()->TakePendingTRBs();
  ASSERT_EQ(pending.size_slow(), 1u);
  auto deq_cmd = pending.pop_front();
  ASSERT_EQ(Control::FromTRB(deq_cmd->trb).Type(), Control::SetTrDequeuePointerCommand);

  {
    fbl::AutoLock _(&state->transaction_lock());
    state->Disconnect();
  }
  deq_cmd->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  EXPECT_TRUE(outcome->done);
  EXPECT_STATUS(outcome->status, ZX_ERR_IO_NOT_PRESENT);
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_TRUE(state->GetEndpoint(0).transfer_ring().stalled());
  }

  // 2. Uninstalling DeviceState from device_state_ while SetTRDequeuePointer
  //    is in flight also rejects the completion without clearing stalled_.
  {
    fbl::AutoLock _(&state2->transaction_lock());
    state2->GetEndpoint(0).transfer_ring().set_stall(true);
  }
  auto outcome2 = ScheduleAsync(xhci->UsbHciResetEndpointAsync(1, 0x01, state2));
  pending = xhci->GetCommandRing()->TakePendingTRBs();
  ASSERT_EQ(pending.size_slow(), 1u);
  pending.pop_front()->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  pending = xhci->GetCommandRing()->TakePendingTRBs();
  ASSERT_EQ(pending.size_slow(), 1u);
  auto deq_cmd2 = pending.pop_front();
  ASSERT_EQ(Control::FromTRB(deq_cmd2->trb).Type(), Control::SetTrDequeuePointerCommand);

  xhci->ClearDeviceStateIfMatches(1, state2.get());
  deq_cmd2->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  EXPECT_TRUE(outcome2->done);
  EXPECT_STATUS(outcome2->status, ZX_ERR_IO_NOT_PRESENT);
  {
    fbl::AutoLock _(&state2->transaction_lock());
    EXPECT_TRUE(state2->GetEndpoint(0).transfer_ring().stalled());
    state2->GetEndpoint(0).transfer_ring().DeinitIfActive();
  }
  state2->ResetHci();
}

TEST_F(XhciMmioHarness, ResetEndpointAndCancelAllAllocateContextOomAndHaltedPrecedence) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(0, 1, false);
  xhci->RunUntilIdle();
  auto state = xhci->GetDeviceState(0);
  ASSERT_TRUE(state);
  SetDoorbellListener([](uint8_t, uint8_t) {});

  auto restore_alloc =
      fit::defer([xhci] { xhci->GetCommandRing()->SetFailAllocateContextForTesting(false); });

  // 1. ResetEndpoint entry: running OOM -> ZX_ERR_NO_MEMORY; halted + OOM -> ZX_ERR_IO_NOT_PRESENT.
  {
    fbl::AutoLock _(&state->transaction_lock());
    state->GetEndpoint(0).transfer_ring().set_stall(true);
  }
  xhci->GetCommandRing()->SetFailAllocateContextForTesting(true);
  auto oom_reset = ScheduleAsync(xhci->UsbHciResetEndpointAsync(0, 0x01, state));
  EXPECT_TRUE(oom_reset->done);
  EXPECT_STATUS(oom_reset->status, ZX_ERR_NO_MEMORY);
  EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());

  SetControllerEnabled(false);
  auto restore_enable = fit::defer([this] { SetControllerEnabled(true); });
  auto halted_reset = ScheduleAsync(xhci->UsbHciResetEndpointAsync(0, 0x01, state));
  EXPECT_TRUE(halted_reset->done);
  EXPECT_STATUS(halted_reset->status, ZX_ERR_IO_NOT_PRESENT);
  SetControllerEnabled(true);
  restore_enable.cancel();

  // 2. ResetEndpoint SetTRDequeuePointer: running OOM -> ZX_ERR_NO_MEMORY;
  //    stopping + OOM -> ZX_ERR_IO_NOT_PRESENT (stall stays set).
  auto run_reset_to_dequeue = [&](bool stop_before_dequeue, zx_status_t expected) {
    xhci->GetCommandRing()->SetFailAllocateContextForTesting(false);
    auto outcome = ScheduleAsync(xhci->UsbHciResetEndpointAsync(0, 0x01, state));
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto reset_cmd = pending.pop_front();
    xhci->GetCommandRing()->SetFailAllocateContextForTesting(true);
    if (stop_before_dequeue) {
      xhci->SetRunningForTesting(false);
    }
    auto restore_running = fit::defer([xhci, stop_before_dequeue] {
      if (stop_before_dequeue) {
        xhci->SetRunningForTesting(true);
      }
    });
    reset_cmd->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(outcome->done);
    EXPECT_STATUS(outcome->status, expected);
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_TRUE(state->GetEndpoint(0).transfer_ring().stalled());
  };
  ASSERT_NO_FATAL_FAILURE(run_reset_to_dequeue(/*stop_before_dequeue=*/false, ZX_ERR_NO_MEMORY));
  ASSERT_NO_FATAL_FAILURE(
      run_reset_to_dequeue(/*stop_before_dequeue=*/true, ZX_ERR_IO_NOT_PRESENT));
  {
    fbl::AutoLock _(&state->transaction_lock());
    state->GetEndpoint(0).transfer_ring().set_stall(false);
  }

  // 3. CancelAll StopEndpoint: running OOM -> ZX_ERR_NO_MEMORY (request stays queued),
  //    stopping (!running_) + OOM -> ZX_ERR_IO_NOT_PRESENT (request stays queued),
  //    halted + OOM -> drains pending request with ZX_ERR_CANCELED and returns ZX_OK.
  auto req = QueueTrackedRequest(0, 0x01, xhci);
  ASSERT_FALSE(req->done.signaled());

  xhci->GetCommandRing()->SetFailAllocateContextForTesting(true);
  auto oom_cancel = ScheduleAsync(xhci->UsbHciCancelAllAsync(0, 0x01));
  EXPECT_TRUE(oom_cancel->done);
  EXPECT_STATUS(oom_cancel->status, ZX_ERR_NO_MEMORY);
  EXPECT_FALSE(req->done.signaled());

  xhci->SetRunningForTesting(false);
  auto stopping_cancel = ScheduleAsync(xhci->UsbHciCancelAllAsync(0, 0x01));
  xhci->SetRunningForTesting(true);
  EXPECT_TRUE(stopping_cancel->done);
  EXPECT_STATUS(stopping_cancel->status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_FALSE(req->done.signaled());

  SetControllerEnabled(false);
  auto halted_cancel = ScheduleAsync(xhci->UsbHciCancelAllAsync(0, 0x01));
  SetControllerEnabled(true);
  EXPECT_TRUE(halted_cancel->done);
  EXPECT_OK(halted_cancel->status);
  EXPECT_TRUE(req->done.signaled());
  EXPECT_STATUS(req->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);

  // 4. CancelAll SetTRDequeuePointer: running OOM -> ZX_ERR_NO_MEMORY;
  //    halted + OOM -> ZX_ERR_IO_NOT_PRESENT (both after draining the pending request).
  auto run_cancel_to_dequeue = [&](bool halt_before_dequeue, zx_status_t expected) {
    auto queued = QueueTrackedRequest(0, 0x01, xhci);

    xhci->GetCommandRing()->SetFailAllocateContextForTesting(false);
    auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(0, 0x01));
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    auto stop_cmd = pending.pop_front();
    xhci->GetCommandRing()->SetFailAllocateContextForTesting(true);
    if (halt_before_dequeue) {
      SetControllerEnabled(false);
    }
    auto restore_en = fit::defer([this, halt_before_dequeue] {
      if (halt_before_dequeue) {
        SetControllerEnabled(true);
      }
    });
    stop_cmd->completer->complete_ok(&doorbell->success_event);
    xhci->RunUntilIdle();
    EXPECT_TRUE(queued->done.signaled());
    EXPECT_STATUS(queued->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
    EXPECT_TRUE(outcome->done);
    EXPECT_STATUS(outcome->status, expected);
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  };
  ASSERT_NO_FATAL_FAILURE(run_cancel_to_dequeue(/*halt_before_dequeue=*/false, ZX_ERR_NO_MEMORY));
  ASSERT_NO_FATAL_FAILURE(
      run_cancel_to_dequeue(/*halt_before_dequeue=*/true, ZX_ERR_IO_NOT_PRESENT));
}

// Fixture for disabling endpoint 1 (OUT) on device 0. Its doorbell listener completes and counts
// the Configure Endpoint commands the driver issues, and can reject a chosen one.
class XhciDisabledEndpointHarness : public XhciMmioHarness {
 public:
  // Connects device 0, enables endpoint 1 and installs the doorbell listener.
  void SetUpEnabledEndpoint() {
    ConnectDevice(1, USB_SPEED_HIGH);
    EnableEndpoint(0, 1, false);
    CompleteSetupCommands();
    SetDoorbellListener(DoorbellListener());
  }

  void EnableThenDisableEndpoint() {
    SetUpEnabledEndpoint();
    ASSERT_OK(Disable());
    ASSERT_EQ(configure_endpoint_count_, 1);
    ASSERT_FALSE(RingActive());
  }

  // Completes the Address Device and Configure Endpoint commands issued by ConnectDevice() and
  // EnableEndpoint().
  void CompleteSetupCommands() {
    success_event_.set_CompletionCode(CommandCompletionEvent::Success);
    error_event_.set_CompletionCode(CommandCompletionEvent::ContextStateError);
    cr_ = crcr_next();
    EXPECT_EQ(Control::FromTRB(cr_).Type(), Control::AddressDeviceCommand);
    EXPECT_OK(CompleteCommand(cr_, &success_event_));
    cr_ = FakeTRB::get(cr_->next);
    EXPECT_EQ(Control::FromTRB(cr_).Type(), Control::ConfigureEndpointCommand);
    EXPECT_OK(CompleteCommand(cr_, &success_event_));
  }

  // Completes each command the driver rings the command doorbell for and counts it.
  fit::function<void(uint8_t, uint8_t)> DoorbellListener() {
    return [this](uint8_t doorbell, uint8_t target) {
      if (doorbell != 0) {
        return;
      }
      cr_ = FakeTRB::get(cr_->next);
      switch (Control::FromTRB(cr_).Type()) {
        case Control::ConfigureEndpointCommand:
          ++configure_endpoint_count_;
          EXPECT_OK(CompleteCommand(cr_, configure_endpoint_count_ == rejected_configure_
                                             ? &error_event_
                                             : &success_event_));
          break;
        case Control::StopEndpointCommand:
          EXPECT_OK(CompleteCommand(cr_, &success_event_));
          break;
        default:
          break;
      }
    };
  }

  zx_status_t Disable() {
    usb_endpoint_descriptor_t ep_desc = {};
    ep_desc.b_endpoint_address = 1;
    ep_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
    // UsbHciEnableEndpoint() disables the endpoint when `enable` is false.
    return driver_test().driver()->UsbHciEnableEndpoint(0, &ep_desc, nullptr, /*enable=*/false);
  }

  bool RingActive() {
    auto state = driver_test().driver()->GetDeviceState(0);
    EXPECT_TRUE(state);
    fbl::AutoLock l(&state->transaction_lock());
    return state->GetEndpoint(0).transfer_ring().active();
  }

  uint64_t RingToken() {
    auto state = driver_test().driver()->GetDeviceState(0);
    EXPECT_TRUE(state);
    fbl::AutoLock l(&state->transaction_lock());
    return state->GetEndpoint(0).transfer_ring().token();
  }

  uint32_t ContextEntries() {
    auto state = driver_test().driver()->GetDeviceState(0);
    EXPECT_TRUE(state);
    fbl::AutoLock l(&state->transaction_lock());
    return ReadSlotContext(*state->GetInputContext(), driver_test().driver()->slot_size_bytes())
        .CONTEXT_ENTRIES();
  }

  int configure_endpoint_count_ = 0;
  // The Configure Endpoint command with this count (1-based, counted from when the doorbell
  // listener is installed) is completed with Context State Error. 0 rejects none.
  int rejected_configure_ = 0;

 private:
  CommandCompletionEvent success_event_;
  CommandCompletionEvent error_event_;
  FakeTRB* cr_ = nullptr;
};

// Disabling an endpoint twice must not fail. A client that sets its interface to the idle
// setting (which disables the endpoint) and then closes its endpoint connection makes the driver
// disable the endpoint a second time.
TEST_F(XhciDisabledEndpointHarness, DisableEndpointTwiceIsNoOp) {
  ASSERT_NO_FATAL_FAILURE(EnableThenDisableEndpoint());

  EXPECT_OK(Disable());
  EXPECT_EQ(configure_endpoint_count_, 1);
  EXPECT_TRUE(driver_test().driver()->Running());
}

// Two disables that overlap both pass the already-disabled check, because the ring is only torn
// down when the first command completes. The second must still succeed.
TEST_F(XhciDisabledEndpointHarness, OverlappingDisablesBothSucceed) {
  SetUpEnabledEndpoint();

  auto first = driver_test().driver()->UsbHciDisableEndpoint(0, 1);
  auto second = driver_test().driver()->UsbHciDisableEndpoint(0, 1);
  EXPECT_EQ(configure_endpoint_count_, 2);

  EXPECT_OK(driver_test().driver()->RunSynchronously(0, std::move(first)));
  EXPECT_OK(driver_test().driver()->RunSynchronously(0, std::move(second)));
  EXPECT_FALSE(RingActive());
  EXPECT_TRUE(driver_test().driver()->Running());
}

// The controller can reject the second of two overlapping disables with Context State Error,
// because the first already removed the endpoint. That is still a successful disable.
TEST_F(XhciDisabledEndpointHarness, OverlappingDisableRejectedByControllerSucceeds) {
  SetUpEnabledEndpoint();
  rejected_configure_ = 2;

  auto first = driver_test().driver()->UsbHciDisableEndpoint(0, 1);
  auto second = driver_test().driver()->UsbHciDisableEndpoint(0, 1);
  EXPECT_EQ(configure_endpoint_count_, 2);

  // The second disable recorded CONTEXT_ENTRIES == 1, written by the first, as the value to roll
  // back to. Enabling endpoint 2 now raises it, so a rollback by the rejected disable would
  // visibly lower it again.
  EnableEndpoint(0, 2, false);
  const uint32_t entries_with_ep2 = ContextEntries();
  ASSERT_GT(entries_with_ep2, 1u);

  EXPECT_OK(driver_test().driver()->RunSynchronously(0, std::move(first)));
  EXPECT_OK(driver_test().driver()->RunSynchronously(0, std::move(second)));
  EXPECT_FALSE(RingActive());
  EXPECT_TRUE(driver_test().driver()->Running());
  EXPECT_EQ(ContextEntries(), entries_with_ep2);
}

// A disable can complete after another disable has torn the ring down and the endpoint has been
// enabled again. It must leave the new ring, and the slot context the enable wrote, alone.
TEST_F(XhciDisabledEndpointHarness, DisableCompletingAfterReenableLeavesNewRing) {
  ASSERT_NO_FATAL_FAILURE(EnableThenDisableEndpoint());

  for (const bool reject_second : {false, true}) {
    SCOPED_TRACE(reject_second ? "second disable rejected" : "second disable succeeds");
    if (reject_second) {
      // The enable below is the next Configure Endpoint, then the two disables.
      rejected_configure_ = configure_endpoint_count_ + 3;
    }
    EnableEndpoint(0, 1, false);
    ASSERT_TRUE(RingActive());
    const uint64_t old_token = RingToken();

    auto first = driver_test().driver()->UsbHciDisableEndpoint(0, 1);
    auto second = driver_test().driver()->UsbHciDisableEndpoint(0, 1);
    EXPECT_OK(driver_test().driver()->RunSynchronously(0, std::move(first)));
    ASSERT_FALSE(RingActive());

    EnableEndpoint(0, 1, false);
    ASSERT_TRUE(RingActive());
    ASSERT_NE(RingToken(), old_token);
    const uint64_t new_token = RingToken();
    const uint32_t entries = ContextEntries();
    auto request = QueueTrackedRequest(0, 0x01, driver_test().driver());

    EXPECT_OK(driver_test().driver()->RunSynchronously(0, std::move(second)));
    EXPECT_TRUE(RingActive());
    EXPECT_EQ(RingToken(), new_token);
    EXPECT_EQ(ContextEntries(), entries);
    EXPECT_FALSE(request->done.signaled());
    EXPECT_TRUE(driver_test().driver()->Running());

    ASSERT_OK(Disable());
    ASSERT_FALSE(RingActive());
  }
}

// Disabling an endpoint completes any requests still queued on it, instead of leaving them
// stranded on the torn-down ring.
TEST_F(XhciDisabledEndpointHarness, DisableCancelsQueuedRequests) {
  SetUpEnabledEndpoint();

  auto request = QueueTrackedRequest(0, 0x01, driver_test().driver());
  ASSERT_FALSE(request->done.signaled());

  ASSERT_OK(Disable());
  EXPECT_TRUE(request->done.signaled());
  EXPECT_EQ(request->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
  EXPECT_FALSE(RingActive());
}

// The sequence Endpoint::OnUnbound runs when a client closes its connection to an endpoint that
// was already disabled: cancel everything, then disable. The cancel may fail; the disable must not.
TEST_F(XhciDisabledEndpointHarness, UnbindSequenceAfterDisableKeepsControllerRunning) {
  ASSERT_NO_FATAL_FAILURE(EnableThenDisableEndpoint());

  (void)driver_test().driver()->UsbHciCancelAll(0, 1);
  EXPECT_OK(Disable());
  EXPECT_EQ(configure_endpoint_count_, 1);
  EXPECT_TRUE(driver_test().driver()->Running());
}

TEST_F(XhciMmioHarness, GetMaxDeviceCount) { ASSERT_EQ(GetMaxDeviceCount(), 34UL); }

namespace {

// NOLINTNEXTLINE(performance-unnecessary-value-param)
TEST_F(XhciMmioHarness, StopWithHCHaltedTimeout) {
  UsbXhci* xhci = driver_test().driver();
  // Hold HCHalted == 0 to simulate MMIO unmapping or an unhalted controller during Stop().
  // InstallUnhaltedDeathTestControlOn restores HCHalted == 1 on scope exit so TearDown() stops
  // cleanly.
  auto death_ctrl = InstallUnhaltedDeathTestControlOn(
      driver_test(), xhci, "STOP_HALT_POLLED", /*should_exit=*/{},
      /*can_log_sentinel=*/[xhci] { return xhci->interrupter(0).active(); });

  ASSERT_DEATH(
      {
        death_ctrl->EnterDeathChild();
        (void)driver_test().StopDriver();
      },
      "STOP_HALT_POLLED.*xHCI controller failed to halt with DMA buffers pinned");
}

TEST_F(XhciMmioHarness, RunSynchronouslyDoesNotAbortPendingCommandsWhenRunning) {
  // Queue a command TRB on the command ring via ConnectDevice.
  ConnectDevice(1, USB_SPEED_HIGH);
  auto cr = crcr_next();
  ASSERT_NE(cr, nullptr);
  EXPECT_EQ(Control::FromTRB(cr).Type(), Control::AddressDeviceCommand);

  // Schedule a promise via RunSynchronously that takes 300ms to resolve while the controller is
  // healthy and running (!IsHaltedOrStopping()).
  fpromise::bridge<void, zx_status_t> slow_bridge;
  std::thread completer_thread([completer = std::move(slow_bridge.completer)] mutable {
    zx::nanosleep(zx::deadline_after(zx::msec(300)));
    completer.complete_ok();
  });

  zx_status_t sync_status =
      driver_test().driver()->RunSynchronously(0, slow_bridge.consumer.promise().box());
  completer_thread.join();

  // RunSynchronously must wait for the promise to complete with ZX_OK and must NOT abort pending
  // commands on the command ring after 250ms while the controller is still running.
  EXPECT_OK(sync_status);

  CommandCompletionEvent event;
  event.set_CompletionCode(CommandCompletionEvent::Success);
  EXPECT_OK(CompleteCommand(cr, &event));

  // Also verify that if the controller halts while RunSynchronously is waiting on a non-command
  // promise, early return does not cause stack-use-after-return when the promise later resolves.
  constexpr auto kUsbSts = 8 * sizeof(uint32_t);
  constexpr uint8_t kCapLength = 0x1c;
  driver_test().RunInEnvironmentTypeContext([&](XhciTestEnvironment& env) {
    env.fake_device().region()[kUsbSts].SetReadCallback([=] {
      auto sts = USBSTS::Get(kCapLength).FromValue(0);
      sts.set_HCHalted(1);
      return sts.reg_value();
    });
  });

  fpromise::bridge<void, zx_status_t> halted_bridge;
  EXPECT_EQ(driver_test().driver()->RunSynchronously(0, halted_bridge.consumer.promise().box()),
            ZX_ERR_IO_NOT_PRESENT);
  // Resolving the promise after RunSynchronously has returned must safely update heap-shared state
  // without touching a popped stack frame.
  halted_bridge.completer.complete_ok();
  driver_test().driver()->RunUntilIdle(0);
}

TEST_F(XhciMmioHarness, DeviceOnlineUsesOneBasedPortIndex) {
  // GetPortState() uses 1-based port indexing matching the xHCI specification.
  std::optional<HubInfo> hub;
  driver_test().driver()->SetDeviceInformation(1, 1, hub);
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    driver_test().driver()->GetPortState(1).is_USB3 = true;
    driver_test().driver()->GetPortState(2).is_USB3 = false;
  }

  bus_.reset();
  EXPECT_OK(driver_test().driver()->DeviceOnline(1, 1, USB_SPEED_SUPER));
  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([this]() { bus_.wait(); }));
  ASSERT_EQ(bus_.devices().count(0), 1u);
  EXPECT_EQ(bus_.devices().at(0).hub_id, GetMaxDeviceCount() - 1);

  // Also verify port 2 (USB 2.0) routes to the USB 2.0 root hub (GetMaxDeviceCount()).
  driver_test().driver()->SetDeviceInformation(2, 2, hub);
  bus_.reset();
  EXPECT_OK(driver_test().driver()->DeviceOnline(2, 2, USB_SPEED_HIGH));
  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([this]() { bus_.wait(); }));
  ASSERT_EQ(bus_.devices().count(1), 1u);
  EXPECT_EQ(bus_.devices().at(1).hub_id, GetMaxDeviceCount() - 2);
}

TEST_F(XhciMmioHarness, GetPortStateUsesOneBasedPortIndex) {
  fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
  driver_test().driver()->GetPortState(1).slot_id = 42;
  driver_test().driver()->GetPortState(2).slot_id = 84;

  EXPECT_EQ(driver_test().driver()->GetPortState(1).slot_id, 42);
  EXPECT_EQ(driver_test().driver()->GetPortState(2).slot_id, 84);
}

TEST_F(XhciMmioHarness, DeviceOfflineWithBoundFidlEndpointAndPendingRequest) {
  ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(0, 1, true);

  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  auto cr = crcr_next();
  EXPECT_EQ(Control::FromTRB(cr).Type(), Control::AddressDeviceCommand);
  EXPECT_OK(CompleteCommand(cr, &success_event));
  cr = FakeTRB::get(cr->next);
  EXPECT_EQ(Control::FromTRB(cr).Type(), Control::ConfigureEndpointCommand);
  EXPECT_OK(CompleteCommand(cr, &success_event));

  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);
  auto [ep_client_end, ep_server_end] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();

  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
    fidl::WireSyncClient<fuchsia_hardware_usb_hci::UsbHci> hci_client(std::move(*hci_client_end));
    auto connect_res = hci_client->ConnectToEndpoint(0, 1U | 0x80U, std::move(ep_server_end));
    ASSERT_TRUE(connect_res.ok());
    ASSERT_TRUE(connect_res->is_ok());
  }));

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> ep_client(std::move(ep_client_end));

  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
    std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
    vmo_info.emplace_back(
        std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(1).size(zx_system_get_page_size())));
    auto reg_res = ep_client->RegisterVmos({std::move(vmo_info)});
    ASSERT_TRUE(reg_res.is_ok());

    std::vector<fuchsia_hardware_usb_request::Request> requests;
    requests.emplace_back()
        .defer_completion(false)
        .information(fuchsia_hardware_usb_request::RequestInfo::WithBulk(
            fuchsia_hardware_usb_request::BulkRequestInfo()))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(zx_system_get_page_size())
        .vmo_id(1);
    auto queue_res = ep_client->QueueRequests(std::move(requests));
    ASSERT_TRUE(queue_res.is_ok());
  }));

  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      auto pending_cmds = driver_test().driver()->GetCommandRing()->TakePendingTRBs();
      for (auto& cmd : pending_cmds) {
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(&success_event);
        }
      }
    }
  });

  RunDeviceOffline(1);
  EXPECT_FALSE(driver_test().driver()->GetDeviceState(0));

  // Verify FIDL calls and channel unbind after DeviceOffline dropped device_state_[0] do not
  // trigger a Use-After-Free or null pointer dereference.
  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
    auto cancel_res = ep_client->CancelAll();
    ASSERT_TRUE(cancel_res.is_error());
    ASSERT_TRUE(cancel_res.error_value().is_domain_error());
    EXPECT_EQ(cancel_res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
    ep_client = {};
  }));
  driver_test().runtime().RunUntilIdle();
}

struct __PACKED TestFullConfigDescriptor {
  usb_configuration_descriptor_t config;
  usb_interface_descriptor_t interface;
  usb_endpoint_descriptor_t ep_in;
  usb_endpoint_descriptor_t ep_out;
};

constexpr TestFullConfigDescriptor kTestFullConfigDesc = {
    .config = {
        .b_length = sizeof(usb_configuration_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
        .w_total_length = htole16(sizeof(TestFullConfigDescriptor)),
        .b_num_interfaces = 1,
        .b_configuration_value = 1,
        .i_configuration = 0,
        .bm_attributes = 0xC0,
        .b_max_power = 50,
    },
    .interface = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 2,
        .b_interface_class = USB_CLASS_VENDOR,
        .b_interface_sub_class = 0,
        .b_interface_protocol = 0,
        .i_interface = 0,
    },
    .ep_in = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x81,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = htole16(512),
        .b_interval = 0,
    },
    .ep_out = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x02,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = htole16(512),
        .b_interval = 0,
    },
};

constexpr usb_device_descriptor_t kTestDeviceDesc = {
    .b_length = sizeof(usb_device_descriptor_t),
    .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice),
    .bcd_usb = htole16(0x0200),
    .b_device_class = 0,
    .b_device_sub_class = 0,
    .b_device_protocol = 0,
    .b_max_packet_size0 = 64,
    .id_vendor = htole16(0x18d1),
    .id_product = htole16(0x5026),
    .bcd_device = htole16(0x0100),
    .i_manufacturer = 0,
    .i_product = 0,
    .i_serial_number = 0,
    .b_num_configurations = 1,
};

const usb_hci_protocol_ops_t kTestXhciBanjoOps = {
    .request_queue = [](void* ctx, usb_request_t* usb_request,
                        const usb_request_complete_callback_t* complete_cb) {
      static_cast<UsbXhci*>(ctx)->UsbHciRequestQueue(usb_request, complete_cb);
    },
    .set_bus_interface = [](void* ctx, const usb_bus_interface_protocol_t* bus_intf) {
      static_cast<UsbXhci*>(ctx)->UsbHciSetBusInterface(bus_intf);
    },
    .get_max_device_count = [](void* ctx) {
      return static_cast<UsbXhci*>(ctx)->UsbHciGetMaxDeviceCount();
    },
    .enable_endpoint = [](void* ctx, uint32_t device_id, const usb_endpoint_descriptor_t* ep_desc,
                          const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable) {
      return static_cast<UsbXhci*>(ctx)->UsbHciEnableEndpoint(device_id, ep_desc, ss_com_desc,
                                                              enable);
    },
    .get_current_frame = [](void* ctx) {
      return static_cast<UsbXhci*>(ctx)->UsbHciGetCurrentFrame();
    },
    .configure_hub = [](void* ctx, uint32_t device_id, usb_speed_t speed,
                        const usb_hub_descriptor_t* desc, bool multi_tt) {
      return static_cast<UsbXhci*>(ctx)->UsbHciConfigureHub(device_id, speed, desc, multi_tt);
    },
    .hub_device_added = [](void* ctx, uint32_t device_id, uint32_t port, usb_speed_t speed) {
      return static_cast<UsbXhci*>(ctx)->UsbHciHubDeviceAdded(device_id, port, speed);
    },
    .hub_device_removed = [](void* ctx, uint32_t device_id, uint32_t port) {
      return static_cast<UsbXhci*>(ctx)->UsbHciHubDeviceRemoved(device_id, port);
    },
    .hub_device_reset = [](void* ctx, uint32_t device_id, uint32_t port) {
      return static_cast<UsbXhci*>(ctx)->UsbHciHubDeviceReset(device_id, port);
    },
    .reset_endpoint = [](void* ctx, uint32_t device_id, uint8_t ep_address) {
      return static_cast<UsbXhci*>(ctx)->UsbHciResetEndpoint(device_id, ep_address);
    },
    .reset_device = [](void* ctx, uint32_t hub_address, uint32_t device_id) {
      return static_cast<UsbXhci*>(ctx)->UsbHciResetDevice(hub_address, device_id);
    },
    .get_max_transfer_size = [](void* ctx, uint32_t device_id, uint8_t ep_address) {
      return static_cast<UsbXhci*>(ctx)->UsbHciGetMaxTransferSize(device_id, ep_address);
    },
    .cancel_all = [](void* ctx, uint32_t device_id, uint8_t ep_address) {
      return static_cast<UsbXhci*>(ctx)->UsbHciCancelAll(device_id, ep_address);
    },
    .get_request_size = [](void* ctx) {
      return static_cast<UsbXhci*>(ctx)->UsbHciGetRequestSize();
    },
};

// Implements the usb-bus UsbDevice role (EP0 control enumeration + fuchsia.hardware.usb.Usb server
// forwarding EnableEndpoint via UsbHci Banjo and ConnectToEndpoint via UsbHci FIDL).
class TestUsbBusDevice : public fidl::Server<fuchsia_hardware_usb::Usb> {
 public:
  TestUsbBusDevice(ddk::UsbHciProtocolClient hci_banjo,
                   fidl::ClientEnd<fuchsia_hardware_usb_hci::UsbHci> hci_fidl, uint32_t device_id,
                   usb_speed_t speed)
      : hci_banjo_(hci_banjo),
        hci_fidl_(std::move(hci_fidl)),
        device_id_(device_id),
        speed_(speed),
        parent_req_size_(hci_banjo_.GetRequestSize()) {}

  zx_status_t Init() {
    size_t actual = 0;
    zx_status_t status = Control(
        kStandardDeviceIn, fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
        static_cast<uint16_t>(
            static_cast<uint32_t>(fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice)) << 8u),
        0, nullptr, 0, &device_desc_, sizeof(device_desc_), &actual);
    if (status != ZX_OK || actual != sizeof(device_desc_)) {
      return status != ZX_OK ? status : ZX_ERR_IO;
    }

    usb_configuration_descriptor_t cfg_hdr = {};
    status = Control(
        kStandardDeviceIn, fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
        static_cast<uint16_t>(
            static_cast<uint32_t>(fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration))
            << 8u),
        0, nullptr, 0, &cfg_hdr, sizeof(cfg_hdr), &actual);
    if (status != ZX_OK || actual != sizeof(cfg_hdr)) {
      return status != ZX_OK ? status : ZX_ERR_IO;
    }

    config_desc_.resize(letoh16(cfg_hdr.w_total_length));
    status = Control(
        kStandardDeviceIn, fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
        static_cast<uint16_t>(
            static_cast<uint32_t>(fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration))
            << 8u),
        0, nullptr, 0, config_desc_.data(), config_desc_.size(), &actual);
    if (status != ZX_OK || actual != config_desc_.size()) {
      return status != ZX_OK ? status : ZX_ERR_IO;
    }

    return Control(kStandardDeviceOut,
                   fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
                   cfg_hdr.b_configuration_value, 0, nullptr, 0, nullptr, 0, nullptr);
  }

  void Bind(async_dispatcher_t* dispatcher, fidl::ServerEnd<fuchsia_hardware_usb::Usb> server_end) {
    bindings_.AddBinding(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void ConnectToEndpoint(ConnectToEndpointRequest& request,
                         ConnectToEndpointCompleter::Sync& completer) override {
    auto res = hci_fidl_->ConnectToEndpoint(device_id_, request.ep_addr(), std::move(request.ep()));
    if (!res.ok()) {
      completer.Reply(fit::as_error(res.status()));
      return;
    }
    if (res->is_error()) {
      completer.Reply(fit::as_error(res->error_value()));
      return;
    }
    completer.Reply(fit::ok());
  }

  void GetDeviceSpeed(GetDeviceSpeedCompleter::Sync& completer) override {
    completer.Reply({{.speed = static_cast<fdescriptor::UsbSpeed>(speed_)}});
  }
  void GetDeviceId(GetDeviceIdCompleter::Sync& completer) override {
    completer.Reply({{.device_id = device_id_}});
  }
  void GetDeviceDescriptor(GetDeviceDescriptorCompleter::Sync& completer) override {
    fdescriptor::UsbDeviceDescriptor desc{{
        .b_length = device_desc_.b_length,
        .b_descriptor_type = device_desc_.b_descriptor_type,
        .bcd_usb = le16toh(device_desc_.bcd_usb),
        .b_device_class = device_desc_.b_device_class,
        .b_device_sub_class = device_desc_.b_device_sub_class,
        .b_device_protocol = device_desc_.b_device_protocol,
        .b_max_packet_size0 = device_desc_.b_max_packet_size0,
        .id_vendor = le16toh(device_desc_.id_vendor),
        .id_product = le16toh(device_desc_.id_product),
        .bcd_device = le16toh(device_desc_.bcd_device),
        .i_manufacturer = device_desc_.i_manufacturer,
        .i_product = device_desc_.i_product,
        .i_serial_number = device_desc_.i_serial_number,
        .b_num_configurations = device_desc_.b_num_configurations,
    }};
    completer.Reply({{.descriptor = desc}});
  }
  void GetConfigurationDescriptor(GetConfigurationDescriptorRequest& request,
                                  GetConfigurationDescriptorCompleter::Sync& completer) override {
    completer.Reply(fit::ok(
        fuchsia_hardware_usb::UsbGetConfigurationDescriptorResponse{{.descriptor = config_desc_}}));
  }
  void GetDescriptors(GetDescriptorsCompleter::Sync& completer) override {
    completer.Reply(
        fit::ok(fuchsia_hardware_usb::UsbGetDescriptorsResponse{{.descriptors = config_desc_}}));
  }
  void GetStringDescriptor(GetStringDescriptorRequest& request,
                           GetStringDescriptorCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetConfiguration(GetConfigurationCompleter::Sync& completer) override {
    completer.Reply({{.configuration = 1}});
  }
  void SetConfiguration(SetConfigurationRequest& request,
                        SetConfigurationCompleter::Sync& completer) override {
    completer.Reply(fit::ok());
  }
  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override {
    completer.Reply(fit::ok());
  }
  void ControlTransfer(ControlTransferRequest& request,
                       ControlTransferCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void EnableEndpoint(EnableEndpointRequest& request,
                      EnableEndpointCompleter::Sync& completer) override {
    const usb_endpoint_descriptor_t ep_desc = {
        .b_length = request.ep_desc().b_length(),
        .b_descriptor_type = request.ep_desc().b_descriptor_type(),
        .b_endpoint_address = request.ep_desc().b_endpoint_address(),
        .bm_attributes = request.ep_desc().bm_attributes(),
        .w_max_packet_size = htole16(request.ep_desc().w_max_packet_size()),
        .b_interval = request.ep_desc().b_interval(),
    };
    zx_status_t status = hci_banjo_.EnableEndpoint(device_id_, &ep_desc, nullptr, request.enable());
    if (status != ZX_OK) {
      completer.Reply(fit::as_error(status));
      return;
    }
    completer.Reply(fit::ok());
  }
  void ResetEndpoint(ResetEndpointRequest& request,
                     ResetEndpointCompleter::Sync& completer) override {
    zx_status_t status = hci_banjo_.ResetEndpoint(device_id_, request.ep_address());
    if (status != ZX_OK) {
      completer.Reply(fit::as_error(status));
      return;
    }
    completer.Reply(fit::ok());
  }
  void GetCurrentFrame(GetCurrentFrameCompleter::Sync& completer) override {
    completer.Reply({{.frame = hci_banjo_.GetCurrentFrame()}});
  }
  void GetMaxTransferSize(GetMaxTransferSizeRequest& request,
                          GetMaxTransferSizeCompleter::Sync& completer) override {
    const size_t size = hci_banjo_.GetMaxTransferSize(device_id_, request.ep_address());
    if (size == 0) {
      completer.Reply(fit::as_error(ZX_ERR_IO_NOT_PRESENT));
      return;
    }
    completer.Reply(fit::ok(fuchsia_hardware_usb::UsbGetMaxTransferSizeResponse{{.size = size}}));
  }
  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_usb::Usb> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

 private:
  zx_status_t Control(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                      const void* write_buf, size_t write_size, void* read_buf, size_t read_size,
                      size_t* out_actual) {
    const bool is_out = usb_request_is_out(request_type);
    const size_t length = is_out ? write_size : read_size;
    std::optional<usb::Request<void>> req;
    zx_status_t status = usb::Request<void>::Alloc(&req, length, 0, parent_req_size_);
    if (status != ZX_OK || !req.has_value()) {
      return status != ZX_OK ? status : ZX_ERR_INTERNAL;
    }
    usb::Request<void>& req_val = *req;
    req_val.request()->setup.bm_request_type = request_type;
    req_val.request()->setup.b_request = request;
    req_val.request()->setup.w_value = value;
    req_val.request()->setup.w_index = index;
    req_val.request()->setup.w_length = static_cast<uint16_t>(length);
    req_val.request()->header.device_id = device_id_;
    req_val.request()->header.ep_address = 0;
    req_val.request()->header.length = length;
    if (is_out && length > 0) {
      ZX_ASSERT(req_val.CopyTo(write_buf, length, 0) == static_cast<ssize_t>(length));
    }
    sync_completion_t completion;
    usb_request_complete_callback_t complete_cb = {
        .callback = [](void* ctx, usb_request_t*) {
          sync_completion_signal(static_cast<sync_completion_t*>(ctx));
        },
        .ctx = &completion,
    };
    hci_banjo_.RequestQueue(req_val.request(), &complete_cb);
    sync_completion_wait(&completion, ZX_TIME_INFINITE);
    status = req_val.request()->response.status;
    if (status == ZX_OK && !is_out) {
      const size_t actual = req_val.request()->response.actual;
      if (length > 0 && actual > 0) {
        auto copy_res = req_val.CachedCopyFrom(read_buf, actual, 0);
        ZX_ASSERT(copy_res.is_ok() && copy_res.value() == actual);
      }
      if (out_actual) {
        *out_actual = actual;
      }
    }
    req_val.Release();
    return status;
  }

  ddk::UsbHciProtocolClient hci_banjo_;
  fidl::WireSyncClient<fuchsia_hardware_usb_hci::UsbHci> hci_fidl_;
  uint32_t device_id_;
  usb_speed_t speed_;
  size_t parent_req_size_;
  usb_device_descriptor_t device_desc_ = {};
  std::vector<uint8_t> config_desc_;
  fidl::ServerBindingGroup<fuchsia_hardware_usb::Usb> bindings_;
};

// Multi-driver integration test covering UsbXhci <-> UsbBus/UsbDevice <-> FIDL Usb/Endpoint
// across repeated M1/M4 attach and M2 unplug cycles with in-flight FIDL and Banjo transfers.
TEST_F(XhciMmioHarness, UsbBusAndUsbDeviceMultiCycleHotplugWithInFlightFidlEndpoint) {
  UsbXhci* xhci = driver_test().driver();
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);

  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      auto pending_cmds = xhci->GetCommandRing()->TakePendingTRBs();
      for (auto& cmd : pending_cmds) {
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(&success_event);
        }
      }
      return;
    }
    // Auto-complete EP0 control requests queued during device enumeration (GET_DESCRIPTOR and
    // SET_CONFIGURATION) so enumeration succeeds end-to-end.
    if (target == 1) {
      auto state = xhci->GetDeviceState(doorbell - 1);
      if (!state) {
        return;
      }
      fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> pending_trbs;
      Endpoint* ep0 = nullptr;
      {
        fbl::AutoLock _(&state->transaction_lock());
        ep0 = &state->GetEndpoint();
        pending_trbs = ep0->transfer_ring().TakePendingTRBs();
      }
      for (auto& trb : pending_trbs) {
        if (!trb.request.has_value()) {
          continue;
        }
        size_t actual = 0;
        if (std::holds_alternative<Request>(*trb.request)) {
          auto& req = std::get<Request>(*trb.request);
          const usb_setup_t& setup = req.request()->setup;
          if (setup.b_request == fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor)) {
            const uint8_t desc_type =
                static_cast<uint8_t>(static_cast<uint32_t>(setup.w_value) >> 8u);
            if (desc_type == fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice)) {
              actual = std::min<size_t>(setup.w_length, sizeof(kTestDeviceDesc));
              EXPECT_EQ(static_cast<size_t>(req.CopyTo(&kTestDeviceDesc, actual, 0)), actual);
            } else if (desc_type ==
                       fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration)) {
              actual = std::min<size_t>(setup.w_length, sizeof(kTestFullConfigDesc));
              EXPECT_EQ(static_cast<size_t>(req.CopyTo(&kTestFullConfigDesc, actual, 0)), actual);
            }
          }
        }
        ep0->RequestComplete(ZX_OK, actual, std::move(*trb.request));
      }
    }
  });

  usb_hci_protocol_t hci_proto = {
      .ops = &kTestXhciBanjoOps,
      .ctx = xhci,
  };
  ddk::UsbHciProtocolClient hci_banjo_client(&hci_proto);

  auto usb_bus_dispatcher = driver_test().runtime().StartBackgroundDispatcher();

  for (size_t cycle = 0; cycle < 2; ++cycle) {
    SCOPED_TRACE(::testing::Message() << "Hotplug cycle " << cycle);

    // 1. Simulate physical USB device attach on port 1.
    FakeUsbDevice fake_dev = ConnectDevice(1, USB_SPEED_HIGH);
    const uint32_t device_id = fake_dev.device_id;
    const uint8_t slot_id = static_cast<uint8_t>(device_id + 1);

    zx::result hci_fidl_client =
        driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
    ASSERT_OK(hci_fidl_client);

    // 2. Enumerate the attached device over EP0 and bind its fuchsia.hardware.usb.Usb server.
    std::unique_ptr<TestUsbBusDevice> bus_device;
    auto [usb_client_end, usb_server_end] = fidl::Endpoints<fuchsia_hardware_usb::Usb>::Create();
    EXPECT_OK(fdf::RunOnDispatcherSync(usb_bus_dispatcher->async_dispatcher(), [&] {
      bus_device = std::make_unique<TestUsbBusDevice>(hci_banjo_client, std::move(*hci_fidl_client),
                                                      device_id, fake_dev.speed);
      ASSERT_OK(bus_device->Init());
      bus_device->Bind(usb_bus_dispatcher->async_dispatcher(), std::move(usb_server_end));
    }));

    // 3. Connect to Bulk IN endpoint 0x81 through the fuchsia.hardware.usb.Usb server (matching
    // starnix/modules/usbfs), which enables the endpoint in UsbXhci and binds the FIDL Endpoint
    // server in xhci-endpoint.cc.
    auto [ep_client_end, ep_server_end] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    fidl::SyncClient<fuchsia_hardware_usb::Usb> usb_client(std::move(usb_client_end));

    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
      auto desc_res = usb_client->GetDeviceDescriptor();
      ASSERT_TRUE(desc_res.is_ok());

      fdescriptor::UsbEndpointDescriptor ep_in_desc{{
          .b_length = sizeof(usb_endpoint_descriptor_t),
          .b_descriptor_type = static_cast<uint8_t>(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = 0x81,
          .bm_attributes = std::to_underlying(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = 512,
          .b_interval = 0,
      }};
      fdescriptor::UsbSsEpCompDescriptor ss_comp{};
      auto enable_res = usb_client->EnableEndpoint(
          {{.ep_desc = ep_in_desc, .ss_com_desc = ss_comp, .enable = true}});
      ASSERT_TRUE(enable_res.is_ok());

      auto connect_res =
          usb_client->ConnectToEndpoint({{.ep_addr = 0x81, .ep = std::move(ep_server_end)}});
      ASSERT_TRUE(connect_res.is_ok());
    }));

    fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> ep_client(std::move(ep_client_end));

    // 4. Register VMOs and queue an in-flight FIDL bulk request on 0x81 (pins BTI PMT in xhci).
    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
      std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
      vmo_info.emplace_back(std::move(
          fuchsia_hardware_usb_endpoint::VmoInfo().id(1).size(zx_system_get_page_size())));
      auto reg_res = ep_client->RegisterVmos({std::move(vmo_info)});
      ASSERT_TRUE(reg_res.is_ok());

      std::vector<fuchsia_hardware_usb_request::Request> requests;
      requests.emplace_back()
          .defer_completion(false)
          .information(fuchsia_hardware_usb_request::RequestInfo::WithBulk(
              fuchsia_hardware_usb_request::BulkRequestInfo()))
          .data()
          .emplace()
          .emplace_back()
          .offset(0)
          .size(zx_system_get_page_size())
          .vmo_id(1);
      auto queue_res = ep_client->QueueRequests(std::move(requests));
      ASSERT_TRUE(queue_res.is_ok());
    }));

    // 5. Also enable Bulk OUT endpoint 0x02 and queue an in-flight Banjo usb::Request with a VMO
    // (which UsbXhci pins via PhysMap(hci_->bti())) so both FIDL and Banjo requests are pending on
    // transfer rings when DeviceOffline runs.
    EnableEndpoint(device_id, 2, false);
    driver_test().driver()->RunUntilIdle();

    libsync::Completion banjo_req_completed;
    zx_status_t banjo_completion_status = ZX_OK;
    std::optional<usb::Request<void>> banjo_req;
    ASSERT_OK(usb::Request<void>::Alloc(&banjo_req, zx_system_get_page_size(), 0x02,
                                        driver_test().driver()->UsbHciGetRequestSize()));
    ASSERT_TRUE(banjo_req.has_value());
    usb::Request<void>& banjo_req_val = *banjo_req;
    banjo_req_val.request()->header.device_id = device_id;
    banjo_req_val.request()->header.ep_address = 0x02;
    banjo_req_val.request()->header.length = zx_system_get_page_size();
    usb_request_complete_callback_t banjo_cb = {
        .callback = [](void* ctx, usb_request_t* req) {
          auto* state_pair = static_cast<std::pair<zx_status_t*, libsync::Completion*>*>(ctx);
          *state_pair->first = req->response.status;
          usb::Request<void> owned_req(req, sizeof(usb_request_t));
          state_pair->second->Signal();
        },
        .ctx = nullptr,
    };
    std::pair<zx_status_t*, libsync::Completion*> cb_ctx(&banjo_completion_status,
                                                         &banjo_req_completed);
    banjo_cb.ctx = &cb_ctx;
    driver_test().driver()->UsbHciRequestQueue(banjo_req_val.take(), &banjo_cb);

    // 6. Simulate physical cable unplug / role transition while both FIDL and Banjo transfers are
    // in flight and the FIDL Endpoint channel is still bound.
    RunDeviceOffline(slot_id);
    EXPECT_FALSE(driver_test().driver()->GetDeviceState(device_id));

    // Both the in-flight Banjo request and the in-flight FIDL request must have been unmapped and
    // completed with ZX_ERR_IO_NOT_PRESENT by UsbXhci::DeviceOffline.
    EXPECT_OK(banjo_req_completed.Wait(zx::sec(5)));
    EXPECT_EQ(banjo_completion_status, ZX_ERR_IO_NOT_PRESENT);

    // 7. Tear down the bus device node and close the FIDL Endpoint channel AFTER
    // device_state_[device_id] has already been dropped by UsbXhci::DeviceOffline.
    EXPECT_OK(fdf::RunOnDispatcherSync(usb_bus_dispatcher->async_dispatcher(),
                                       [&] { bus_device.reset(); }));

    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
      auto cancel_res = ep_client->CancelAll();
      ASSERT_TRUE(cancel_res.is_error());
      ASSERT_TRUE(cancel_res.error_value().is_domain_error());
      EXPECT_EQ(cancel_res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
      ep_client = {};
      usb_client = {};
    }));
    driver_test().runtime().RunUntilIdle();
  }
}

TEST_F(XhciMmioHarness, HubDeviceRemovedWhenBusInvalidDoesNotAssert) {
  // 1. Connect a simulated USB hub on root hub port 1.
  FakeUsbDevice hub_dev = ConnectDevice(1, USB_SPEED_HIGH);
  const uint32_t hub_id = hub_dev.device_id;
  auto hub_state = driver_test().driver()->GetDeviceState(hub_id);
  ASSERT_TRUE(hub_state);
  EXPECT_EQ(driver_test().driver()->UsbHciHubDeviceRemoved(hub_id, 1), ZX_OK);

  // 2. Connect a child device on root hub port 2 (to allocate device state and slot).
  FakeUsbDevice child_dev = ConnectDevice(2, USB_SPEED_FULL);
  const uint32_t child_device_id = child_dev.device_id;
  auto child_state = driver_test().driver()->GetDeviceState(child_device_id);
  ASSERT_TRUE(child_state);

  // 3. Configure the hub state so child_device_id is attached downstream of hub port 1.
  HubInfo hub_info = {};
  hub_info.port_to_device[0] = static_cast<uint8_t>(child_device_id);
  {
    fbl::AutoLock _(&hub_state->transaction_lock());
    hub_state->GetHubLocked() = hub_info;
  }

  // 4. Simulate bus unbind prior to xhci shutdown by closing the UsbHciInterface channel
  // (matching DFv2 bottom-up unbind where usb-bus closes its UsbHciInterface server).
  CloseBusInterface();

  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      auto pending_cmds = driver_test().driver()->GetCommandRing()->TakePendingTRBs();
      for (auto& cmd : pending_cmds) {
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(&success_event);
        }
      }
    }
  });

  // 5. Invoke UsbHciHubDeviceRemoved for the child device on hub port 1.
  // Without the fix, ZX_ASSERT(bus_.is_valid()) fails fatally because bus_ was cleared.
  // With the fix, UsbHciHubDeviceRemoved returns ZX_OK safely.
  EXPECT_OK(driver_test().driver()->UsbHciHubDeviceRemoved(hub_id, 1));
}

class Xhci64SlotMmioHarness : public XhciHarness {
 protected:
  void SetUp() override {
    bus_.set_max_slots(64);
    driver_test().RunInEnvironmentTypeContext(
        [](XhciTestEnvironment& env) { env.fake_device().set_max_slots(64); });
    ASSERT_TRUE(driver_test()
                    .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
                      xhci_config::Config fake_config;
                      fake_config.enable_suspend() = false;
                      args.config(fake_config.ToVmo());
                    })
                    .is_ok());
    ASSERT_OK(driver_test().driver()->TestInit(this));
    RegisterBusInterface();
  }

  void TearDown() override { ASSERT_TRUE(driver_test().StopDriver().is_ok()); }
};

TEST_F(Xhci64SlotMmioHarness, RepeatedHotplugOn64SlotControllerDisablesSlotBeforeUnpinningDma) {
  UsbXhci* xhci = driver_test().driver();
  ASSERT_EQ(GetMaxDeviceCount(), 66UL);

  const zx_paddr_t dcbaa_phys = driver_test().RunInEnvironmentTypeContext<zx_paddr_t>(
      [](XhciTestEnvironment& env) { return env.fake_device().dcbaa_phys(); });
  ASSERT_NE(dcbaa_phys, 0u);
  auto* dcbaa = static_cast<uint64_t*>(
      reinterpret_cast<FakeVMO*>(dcbaa_phys)->virt);  // NOLINT(performance-no-int-to-ptr)

  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);

  uint64_t hw_enabled_slots = 0;
  size_t disable_slot_count = 0;
  std::atomic<bool> expect_inflight_dma{false};
  std::atomic<bool> saw_disable_before_unpin{false};
  libsync::Completion inflight_req_completed;

  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      auto pending_cmds = xhci->GetCommandRing()->TakePendingTRBs();
      for (auto& cmd : pending_cmds) {
        if (cmd.trb && Control::FromTRB(cmd.trb).Type() == Control::DisableSlot) {
          const uint8_t disabled_slot =
              static_cast<uint8_t>(reinterpret_cast<DisableSlot*>(cmd.trb)->slot());
          EXPECT_GE(disabled_slot, 1u);
          EXPECT_LE(disabled_slot, 64u);
          const uint64_t slot_bit = uint64_t{1} << (disabled_slot - 1u);
          EXPECT_NE(hw_enabled_slots & slot_bit, 0u);
          if (expect_inflight_dma.load(std::memory_order_acquire)) {
            EXPECT_FALSE(inflight_req_completed.signaled());
            saw_disable_before_unpin.store(!inflight_req_completed.signaled(),
                                           std::memory_order_release);
          }
          hw_enabled_slots &= ~slot_bit;
          FreeSlot(disabled_slot);
          ++disable_slot_count;
        }
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(&success_event);
        }
      }
    }
  });

  // Attach an external hub on root hub port 2 so we exercise both root-hub DeviceOffline and
  // downstream-hub UsbHciHubDeviceRemoved across >64 hotplug cycles.
  FakeUsbDevice hub_dev = ConnectDevice(2, USB_SPEED_HIGH);
  const uint32_t hub_id = hub_dev.device_id;
  const uint8_t hub_slot = static_cast<uint8_t>(hub_id + 1);
  ASSERT_GE(hub_slot, 1u);
  ASSERT_LE(hub_slot, 64u);
  hw_enabled_slots |= (uint64_t{1} << (hub_slot - 1u));
  auto hub_state = xhci->GetDeviceState(hub_id);
  ASSERT_TRUE(hub_state);
  {
    fbl::AutoLock _(&hub_state->transaction_lock());
    HubInfo hub_info = {};
    hub_info.hub_state = hub_state;
    hub_info.speed = USB_SPEED_HIGH;
    hub_info.hub_speed = USB_SPEED_HIGH;
    hub_info.rh_port = 2;
    hub_state->GetHubLocked() = hub_info;
  }

  constexpr size_t kHotplugCycles = 100;
  for (size_t cycle = 0; cycle < kHotplugCycles; ++cycle) {
    const bool via_hub = (cycle % 2) == 1;
    uint32_t dev_id = 0;
    uint8_t slot = 0;

    if (!via_hub) {
      FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_SUPER);
      dev_id = dev.device_id;
      slot = static_cast<uint8_t>(dev_id + 1);
    } else {
      slot = AllocateSlot();
      ASSERT_GE(slot, 1u);
      ASSERT_LE(slot, 64u);
      dev_id = slot - 1;
      HubInfo child_hub_info = {};
      child_hub_info.hub_state = hub_state;
      child_hub_info.speed = USB_SPEED_HIGH;
      child_hub_info.hub_speed = USB_SPEED_HIGH;
      child_hub_info.rh_port = 2;
      child_hub_info.parent_port_number = 1;
      xhci->SetDeviceInformation(slot, 1, child_hub_info);
      xhci->ScheduleTask(0, xhci->AddressDeviceCommand(slot, 1, child_hub_info, true));
      xhci->RunUntilIdle();
      bus_.reset();
      ASSERT_OK(xhci->DeviceOnline(slot, 1, USB_SPEED_HIGH));
      EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([this] { bus_.wait(); }));
    }

    ASSERT_GE(slot, 1u);
    ASSERT_LE(slot, 64u);
    const uint64_t slot_bit = uint64_t{1} << (slot - 1u);
    ASSERT_EQ(hw_enabled_slots & slot_bit, 0u) << "Hardware slot leaked on cycle " << cycle;
    hw_enabled_slots |= slot_bit;
    EXPECT_NE(dcbaa[slot], 0u);

    EnableEndpoint(dev_id, 1, false);
    xhci->RunUntilIdle();

    inflight_req_completed.Reset();
    saw_disable_before_unpin.store(false, std::memory_order_release);
    zx_status_t completion_status = ZX_OK;

    std::optional<usb::Request<void>> req;
    ASSERT_OK(usb::Request<void>::Alloc(&req, zx_system_get_page_size(), 0x01,
                                        xhci->UsbHciGetRequestSize()));
    req->request()->header.device_id = dev_id;
    req->request()->header.ep_address = 0x01;
    req->request()->header.length = zx_system_get_page_size();

    struct CallbackCtx {
      zx_status_t* status;
      libsync::Completion* done;
      size_t parent_req_size;
    } cb_ctx{
        .status = &completion_status,
        .done = &inflight_req_completed,
        .parent_req_size = xhci->UsbHciGetRequestSize(),
    };
    usb_request_complete_callback_t complete_cb = {
        .callback = [](void* ctx, usb_request_t* r) {
          auto* state = static_cast<CallbackCtx*>(ctx);
          *state->status = r->response.status;
          usb::Request<void> owned(r, state->parent_req_size);
          state->done->Signal();
        },
        .ctx = &cb_ctx,
    };
    xhci->UsbHciRequestQueue(req->take(), &complete_cb);
    ASSERT_FALSE(inflight_req_completed.signaled());

    expect_inflight_dma.store(true, std::memory_order_release);
    if (!via_hub) {
      RunDeviceOffline(slot);
      fbl::AutoLock l(&xhci->port_state_mutex());
      EXPECT_EQ(xhci->GetPortState(1).slot_id, 0u);
    } else {
      EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync(
          [&] { EXPECT_OK(xhci->UsbHciHubDeviceRemoved(hub_id, 1)); }));
      {
        fbl::AutoLock _(&hub_state->transaction_lock());
        EXPECT_EQ(hub_state->GetHubLocked()->port_to_device[0], std::nullopt);
      }
    }
    expect_inflight_dma.store(false, std::memory_order_release);

    EXPECT_TRUE(saw_disable_before_unpin.load(std::memory_order_acquire))
        << "Slot was not disabled prior to unpinning in-flight DMA on cycle " << cycle;
    EXPECT_OK(inflight_req_completed.Wait(zx::sec(5)));
    EXPECT_EQ(completion_status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(hw_enabled_slots & slot_bit, 0u);
    EXPECT_EQ(dcbaa[slot], 0u);
    EXPECT_FALSE(xhci->GetDeviceState(dev_id));
  }

  EXPECT_EQ(disable_slot_count, kHotplugCycles);
  EXPECT_EQ(hw_enabled_slots, uint64_t{1} << (hub_slot - 1u));

  // Finally unplug the root-hub-attached hub itself and verify its slot and PortState are freed.
  RunDeviceOffline(hub_slot);
  {
    fbl::AutoLock _(&hub_state->transaction_lock());
    EXPECT_FALSE(hub_state->GetHubLocked().has_value());
  }
  {
    fbl::AutoLock l(&xhci->port_state_mutex());
    EXPECT_EQ(xhci->GetPortState(2).slot_id, 0u);
  }
  EXPECT_EQ(dcbaa[hub_slot], 0u);
  EXPECT_EQ(hw_enabled_slots, 0u);
  EXPECT_EQ(disable_slot_count, kHotplugCycles + 1);
}

TEST_F(Xhci64SlotMmioHarness, UnpluggingExternalHubDisablesDownstreamChildSlotsBeforeUnpin) {
  UsbXhci* xhci = driver_test().driver();
  ASSERT_EQ(GetMaxDeviceCount(), 66UL);

  const zx_paddr_t dcbaa_phys = driver_test().RunInEnvironmentTypeContext<zx_paddr_t>(
      [](XhciTestEnvironment& env) { return env.fake_device().dcbaa_phys(); });
  ASSERT_NE(dcbaa_phys, 0u);
  auto* dcbaa = static_cast<uint64_t*>(
      reinterpret_cast<FakeVMO*>(dcbaa_phys)->virt);  // NOLINT(performance-no-int-to-ptr)

  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);

  uint64_t hw_enabled_slots = 0;
  bool saw_child_disable_before_unpin = false;
  bool saw_hub_disable = false;
  std::atomic<bool> expect_inflight_dma{false};
  libsync::Completion inflight_req_completed;

  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      auto pending_cmds = xhci->GetCommandRing()->TakePendingTRBs();
      for (auto& cmd : pending_cmds) {
        if (cmd.trb && Control::FromTRB(cmd.trb).Type() == Control::DisableSlot) {
          const uint8_t disabled_slot =
              static_cast<uint8_t>(reinterpret_cast<DisableSlot*>(cmd.trb)->slot());
          if (disabled_slot == 2) {  // child_slot is 2
            if (expect_inflight_dma.load(std::memory_order_acquire)) {
              saw_child_disable_before_unpin = !inflight_req_completed.signaled();
            }
          }
          if (disabled_slot == 1) {  // hub_slot is 1
            saw_hub_disable = true;
          }
          hw_enabled_slots &= ~(uint64_t{1} << (disabled_slot - 1u));
          success_event.set_SlotID(disabled_slot);
          FreeSlot(disabled_slot);
        }
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(&success_event);
        }
      }
    }
  });

  FakeUsbDevice hub_dev = ConnectDevice(2, USB_SPEED_HIGH);
  const uint32_t hub_id = hub_dev.device_id;
  const uint8_t hub_slot = static_cast<uint8_t>(hub_id + 1);
  ASSERT_EQ(hub_slot, 1u);
  hw_enabled_slots |= (uint64_t{1} << (hub_slot - 1u));
  auto hub_state = xhci->GetDeviceState(hub_id);
  ASSERT_TRUE(hub_state);
  {
    fbl::AutoLock _(&hub_state->transaction_lock());
    HubInfo hub_info = {};
    hub_info.hub_state = hub_state;
    hub_info.speed = USB_SPEED_HIGH;
    hub_info.hub_speed = USB_SPEED_HIGH;
    hub_info.rh_port = 2;
    hub_state->GetHubLocked() = hub_info;
  }

  uint8_t child_slot = AllocateSlot();
  ASSERT_EQ(child_slot, 2u);
  uint32_t child_id = child_slot - 1;
  HubInfo child_hub_info = {};
  child_hub_info.hub_state = hub_state;
  child_hub_info.speed = USB_SPEED_HIGH;
  child_hub_info.hub_speed = USB_SPEED_HIGH;
  child_hub_info.rh_port = 2;
  child_hub_info.parent_port_number = 1;
  xhci->SetDeviceInformation(child_slot, 1, child_hub_info);
  xhci->ScheduleTask(0, xhci->AddressDeviceCommand(child_slot, 1, child_hub_info, true));
  xhci->RunUntilIdle();
  bus_.reset();
  ASSERT_OK(xhci->DeviceOnline(child_slot, 1, USB_SPEED_HIGH));
  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([this] { bus_.wait(); }));
  hw_enabled_slots |= (uint64_t{1} << (child_slot - 1u));

  EnableEndpoint(child_id, 1, false);
  xhci->RunUntilIdle();

  zx_status_t completion_status = ZX_OK;
  std::optional<usb::Request<void>> req;
  ASSERT_OK(usb::Request<void>::Alloc(&req, zx_system_get_page_size(), 0x01,
                                      xhci->UsbHciGetRequestSize()));
  req->request()->header.device_id = child_id;
  req->request()->header.ep_address = 0x01;
  req->request()->header.length = zx_system_get_page_size();

  struct CallbackCtx {
    zx_status_t* status;
    libsync::Completion* done;
    size_t parent_req_size;
  } cb_ctx{
      .status = &completion_status,
      .done = &inflight_req_completed,
      .parent_req_size = xhci->UsbHciGetRequestSize(),
  };
  usb_request_complete_callback_t complete_cb = {
      .callback = [](void* ctx, usb_request_t* r) {
        auto* state = static_cast<CallbackCtx*>(ctx);
        *state->status = r->response.status;
        usb::Request<void> owned(r, state->parent_req_size);
        state->done->Signal();
      },
      .ctx = &cb_ctx,
  };
  xhci->UsbHciRequestQueue(req->take(), &complete_cb);
  ASSERT_FALSE(inflight_req_completed.signaled());

  expect_inflight_dma.store(true, std::memory_order_release);
  RunDeviceOffline(hub_slot);
  EXPECT_EQ(bus_.devices().count(hub_id), 0u);
  EXPECT_EQ(bus_.devices().count(child_id), 0u);

  EXPECT_TRUE(saw_child_disable_before_unpin)
      << "Child slot was not disabled prior to unpinning in-flight DMA on hub unplug";
  EXPECT_TRUE(saw_hub_disable) << "Hub slot was not disabled on hub unplug";

  EXPECT_OK(inflight_req_completed.Wait(zx::sec(5)));
  EXPECT_EQ(completion_status, ZX_ERR_IO_NOT_PRESENT);

  {
    fbl::AutoLock l(&xhci->port_state_mutex());
    EXPECT_EQ(xhci->GetPortState(2).slot_id, 0u);
  }
  EXPECT_EQ(dcbaa[hub_slot], 0u);
  EXPECT_EQ(dcbaa[child_slot], 0u);
  EXPECT_FALSE(xhci->GetDeviceState(hub_id));
  EXPECT_FALSE(xhci->GetDeviceState(child_id));
  EXPECT_EQ(hw_enabled_slots, 0u);
}

TEST_F(XhciMmioHarness, IrqCountClampedToPDevDeviceInfo) {
  // Verify that UsbXhci clamps irq_count_ to the PDev IRQ count instead of allocating
  // excess interrupters beyond what the platform device provides.
  EXPECT_EQ(driver_test().driver()->irq_count(), 1u);
}

class XhciMultiInterrupterMmioHarness : public XhciMmioHarness {
 public:
  void SetUp() override {
    driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
      env.set_irq_count(2);
      env.fake_device().set_max_intrs(2);
    });
    XhciMmioHarness::SetUp();
  }
};

TEST_F(XhciMultiInterrupterMmioHarness, InitiateControllerHaltMasksAllInterrupters) {
  UsbXhci* xhci = driver_test().driver();
  ASSERT_EQ(xhci->irq_count(), 2u);

  constexpr uint8_t kCapLength = 0x1c;
  static constexpr uint32_t kImanRsvdP = 0x4u;
  struct Iman1State {
    std::atomic<uint32_t> reg{0};
    std::atomic<size_t> writes{0};
    std::atomic<bool> ip_written_one{false};
    std::atomic<bool> read_all_ones{false};
  };
  auto iman1 = std::make_shared<Iman1State>();
  driver_test().RunInEnvironmentTypeContext([iman1](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    auto& iman1_reg = env.fake_device().region()[IMAN::Get(rtsoff, 1).addr()];
    iman1_reg.SetReadCallback([iman1] {
      if (iman1->read_all_ones.load(std::memory_order_acquire)) {
        return std::numeric_limits<uint32_t>::max();
      }
      return iman1->reg.load(std::memory_order_acquire);
    });
    iman1_reg.SetWriteCallback([iman1](uint64_t value) {
      const uint32_t written = static_cast<uint32_t>(value);
      if ((written & 1u) != 0u) {
        iman1->ip_written_one.store(true, std::memory_order_release);
      }
      iman1->writes.fetch_add(1, std::memory_order_acq_rel);
      FakeDevice::StoreImanRw1c(&iman1->reg, written);
    });

    env.fake_device().reset_iman0_tracking();
    env.fake_device().set_iman0(
        IMAN::Get(rtsoff, 0).FromValue(kImanRsvdP).set_IP(1).set_IE(1).reg_value());
    iman1->reg.store(IMAN::Get(rtsoff, 1).FromValue(kImanRsvdP).set_IP(1).set_IE(1).reg_value(),
                     std::memory_order_release);
    USBCMD::Get(kCapLength).ReadFrom(&mmio).set_ENABLE(1).set_INTE(1).WriteTo(&mmio);
  });

  xhci->Shutdown(ZX_ERR_BAD_STATE);
  EXPECT_TRUE(WaitUntil([this] { return !HasXhciChildNode(); }));

  driver_test().RunInEnvironmentTypeContext([iman1](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    const IMAN iman0 = IMAN::Get(rtsoff, 0).ReadFrom(&mmio);
    EXPECT_EQ(iman0.IE(), 0u);
    EXPECT_EQ(iman0.IP(), 1u);
    EXPECT_EQ(iman0.reg_value() & kImanRsvdP, kImanRsvdP);
    EXPECT_FALSE(env.fake_device().iman0_ip_written_one());

    const IMAN iman1_after = IMAN::Get(rtsoff, 1).ReadFrom(&mmio);
    EXPECT_EQ(iman1_after.IE(), 0u);
    EXPECT_EQ(iman1_after.IP(), 1u);
    EXPECT_EQ(iman1_after.reg_value() & kImanRsvdP, kImanRsvdP);
    EXPECT_EQ(iman1->writes.load(std::memory_order_acquire), 1u);
    EXPECT_FALSE(iman1->ip_written_one.load(std::memory_order_acquire));

    // Confirm InitiateControllerHalt() also skips 0xFFFFFFFF on secondary IMAN registers.
    iman1->writes.store(0, std::memory_order_release);
    iman1->read_all_ones.store(true, std::memory_order_release);
  });
  xhci->Shutdown(ZX_OK);
  EXPECT_EQ(iman1->writes.load(std::memory_order_acquire), 0u);
}

TEST_F(XhciMmioHarness, ConnectToEndpointBoundsCheck) {
  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);

  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
    fidl::WireSyncClient<fuchsia_hardware_usb_hci::UsbHci> hci_client(std::move(*hci_client_end));

    // 1. Invalid device_id (out of bounds).
    {
      auto [ep_client_end, ep_server_end] =
          fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
      auto res = hci_client->ConnectToEndpoint(1000, 1U | 0x80U, std::move(ep_server_end));
      ASSERT_TRUE(res.ok());
      ASSERT_TRUE(res->is_error());
      EXPECT_EQ(res->error_value(), ZX_ERR_NOT_FOUND);
    }

    // 2. Invalid endpoint address: ep 0 (EP0 is control, not connected via ConnectToEndpoint).
    {
      auto [ep_client_end, ep_server_end] =
          fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
      auto res = hci_client->ConnectToEndpoint(0, 0, std::move(ep_server_end));
      ASSERT_TRUE(res.ok());
      ASSERT_TRUE(res->is_error());
      EXPECT_EQ(res->error_value(), ZX_ERR_NOT_FOUND);
    }

    // 3. Invalid endpoint address: 0x80 (ep 0 IN).
    {
      auto [ep_client_end, ep_server_end] =
          fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
      auto res = hci_client->ConnectToEndpoint(0, 0x80, std::move(ep_server_end));
      ASSERT_TRUE(res.ok());
      ASSERT_TRUE(res->is_error());
      EXPECT_EQ(res->error_value(), ZX_ERR_NOT_FOUND);
    }

    // 4. Invalid endpoint address: 0x10 (out of USB endpoint index range).
    {
      auto [ep_client_end, ep_server_end] =
          fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
      auto res = hci_client->ConnectToEndpoint(0, 0x10, std::move(ep_server_end));
      ASSERT_TRUE(res.ok());
      ASSERT_TRUE(res->is_error());
      EXPECT_EQ(res->error_value(), ZX_ERR_NOT_FOUND);
    }
  }));
}

TEST_F(XhciMmioHarness, ConnectToEndpointRejectsAlreadyBound) {
  auto doorbell = InstallCommandDoorbellListener();
  ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(0, 1, true);

  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);
  auto [ep_client_end1, ep_server_end1] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [ep_client_end2, ep_server_end2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();

  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
    fidl::WireSyncClient<fuchsia_hardware_usb_hci::UsbHci> hci_client(std::move(*hci_client_end));

    auto res1 = hci_client->ConnectToEndpoint(0, 1U | 0x80U, std::move(ep_server_end1));
    ASSERT_TRUE(res1.ok());
    ASSERT_TRUE(res1->is_ok());

    auto res2 = hci_client->ConnectToEndpoint(0, 1U | 0x80U, std::move(ep_server_end2));
    ASSERT_TRUE(res2.ok());
    ASSERT_TRUE(res2->is_error());
    EXPECT_EQ(res2->error_value(), ZX_ERR_ALREADY_BOUND);
  }));

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> ep_client1(std::move(ep_client_end1));
  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync(
      [&] { ASSERT_TRUE(ep_client1->GetInfo().is_ok()); }));

  RunDeviceOffline(1);
  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] { ep_client1 = {}; }));
  driver_test().runtime().RunUntilIdle();
}

TEST_F(XhciMmioHarness, ControlValidationErrors) {
  ConnectDevice(1, USB_SPEED_HIGH);

  bool ep0_rang = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 1 && target == 1) {
      ep0_rang = true;
    }
  });

  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);

  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
    fidl::SyncClient<fuchsia_hardware_usb_hci::UsbHci> hci_client(std::move(*hci_client_end));

    // 1. Invalid device_id (out of bounds).
    {
      auto res = hci_client->Control({{
          .device_id = 1000,
          .setup = fdescriptor::UsbSetup().bm_request_type(kStandardDeviceIn).w_length(0),
          .write = {},
      }});
      ASSERT_TRUE(res.is_error());
      ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
      EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
    }

    // 2. IN transfer with non-empty write payload.
    {
      auto res = hci_client->Control({{
          .device_id = 0,
          .setup = fdescriptor::UsbSetup().bm_request_type(kStandardDeviceIn).w_length(4),
          .write = {0x01, 0x02, 0x03, 0x04},
      }});
      ASSERT_TRUE(res.is_error());
      ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
      EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
    }

    // 3. IN transfer with w_length exceeding kMaxControlRequestLen.
    {
      auto res = hci_client->Control({{
          .device_id = 0,
          .setup = fdescriptor::UsbSetup()
                       .bm_request_type(kStandardDeviceIn)
                       .w_length(static_cast<uint16_t>(
                           fuchsia_hardware_usb_hci::kMaxControlRequestLen + 1)),
          .write = {},
      }});
      ASSERT_TRUE(res.is_error());
      ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
      EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
    }

    // 4. OUT transfer with write.size() < w_length.
    {
      auto res = hci_client->Control({{
          .device_id = 0,
          .setup = fdescriptor::UsbSetup().bm_request_type(kStandardDeviceOut).w_length(8),
          .write = {0xAA, 0xBB},
      }});
      ASSERT_TRUE(res.is_error());
      ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
      EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
    }

    // 5. OUT transfer with write.size() > w_length.
    {
      auto res = hci_client->Control({{
          .device_id = 0,
          .setup = fdescriptor::UsbSetup().bm_request_type(kStandardDeviceOut).w_length(2),
          .write = {0xAA, 0xBB, 0xCC, 0xDD},
      }});
      ASSERT_TRUE(res.is_error());
      ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
      EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
    }
  }));

  EXPECT_FALSE(ep0_rang);
}

TEST_F(XhciMmioHarness, ControlWhenNotRunningReturnsIoNotPresent) {
  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);

  driver_test().driver()->Shutdown(ZX_OK);

  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
    fidl::SyncClient<fuchsia_hardware_usb_hci::UsbHci> hci_client(std::move(*hci_client_end));
    auto res = hci_client->Control({{
        .device_id = 0,
        .setup = fdescriptor::UsbSetup().bm_request_type(kStandardDeviceIn).w_length(0),
        .write = {},
    }});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
  }));
}

TEST_F(XhciMmioHarness, ControlInOutAndShortRead) {
  ConnectDevice(1, USB_SPEED_HIGH);

  // Locate slot 1's EP0 transfer ring from the AddressDevice command's input context.
  auto cr = crcr_next();
  ASSERT_EQ(Control::FromTRB(cr).Type(), Control::AddressDeviceCommand);
  fbl::RefPtr<DeviceState> state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);
  EndpointContext ep0_ctx = {};
  {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_TRUE(state->GetInputContext());
    ASSERT_EQ(state->GetInputContext()->phys()[0], cr->ptr);
    ep0_ctx = ReadEndpointContext(*state->GetInputContext(), 64, 0);
  }
  const zx_paddr_t ring_phys =
      static_cast<zx_paddr_t>(static_cast<uint64_t>(ep0_ctx.dequeue_pointer_a) |
                              (static_cast<uint64_t>(ep0_ctx.dequeue_pointer_b) << 32)) &
      (~1ULL);
  FakeTRB* cursor = FakeTRB::get(ring_phys);
  TransferRing* ring = reinterpret_cast<TransferRing*>(cursor->ptr);

  size_t doorbell_count = 0;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 1 && target == 1) {
      doorbell_count++;
    }
  });

  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);
  fidl::Client<fuchsia_hardware_usb_hci::UsbHci> hci_client(
      std::move(*hci_client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // 1. Full IN transfer.
  {
    constexpr uint16_t kInLen = 18;
    const size_t expected_doorbells = doorbell_count + 1;
    bool done = false;
    std::vector<uint8_t> read_data;
    hci_client
        ->Control({{
            .device_id = 0,
            .setup =
                fdescriptor::UsbSetup()
                    .bm_request_type(kStandardDeviceIn)
                    .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                    .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                    .w_index(0)
                    .w_length(kInLen),
            .write = {},
        }})
        .ThenExactlyOnce([&](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::Control>& result) {
          EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
          if (result.is_ok()) {
            read_data = std::move(result->read());
          }
          done = true;
        });

    driver_test().runtime().RunUntil([&] { return doorbell_count == expected_doorbells; });

    cursor = FakeTRB::get(cursor->next);
    auto* setup_trb = static_cast<struct Setup*>(static_cast<TRB*>(cursor));
    ASSERT_EQ(setup_trb->length(), 8UL);
    ASSERT_EQ(setup_trb->IDT(), 1UL);
    ASSERT_EQ(setup_trb->TRT(), Setup::IN);

    cursor = FakeTRB::get(cursor->next);
    auto* data_trb = static_cast<ControlData*>(static_cast<TRB*>(cursor));
    ASSERT_EQ(data_trb->DIRECTION(), 1UL);
    ASSERT_EQ(data_trb->LENGTH(), kInLen);
    ASSERT_NE(data_trb->ptr, 0ULL);

    cursor = FakeTRB::get(cursor->next);
    auto* status_trb = static_cast<Status*>(static_cast<TRB*>(cursor));
    ASSERT_EQ(status_trb->DIRECTION(), 0UL);
    ASSERT_TRUE(status_trb->IOC());

    std::vector<uint8_t> expected(kInLen);
    for (uint16_t i = 0; i < kInLen; ++i) {
      expected[i] = static_cast<uint8_t>(0x30 + i);
    }
    std::unique_ptr<TRBContext> context;
    ASSERT_OK(ring->CompleteTRB(cursor, &context));
    auto& req = std::get<Request>(*context->request);
    ASSERT_EQ(req.CopyTo(expected.data(), expected.size(), 0), expected.size());
    req.Complete(ZX_OK, kInLen);

    driver_test().runtime().RunUntil([&] { return done; });
    EXPECT_EQ(read_data, expected);
  }

  // 2. Short IN read (actual < w_length).
  {
    constexpr uint16_t kRequestedLen = 32;
    constexpr size_t kActualLen = 11;
    const size_t expected_doorbells = doorbell_count + 1;
    bool done = false;
    std::vector<uint8_t> read_data;
    hci_client
        ->Control({{
            .device_id = 0,
            .setup = fdescriptor::UsbSetup()
                         .bm_request_type(kStandardDeviceIn)
                         .b_request(0xA1)
                         .w_value(0x0002)
                         .w_index(0x0001)
                         .w_length(kRequestedLen),
            .write = {},
        }})
        .ThenExactlyOnce([&](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::Control>& result) {
          EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
          if (result.is_ok()) {
            read_data = std::move(result->read());
          }
          done = true;
        });

    driver_test().runtime().RunUntil([&] { return doorbell_count == expected_doorbells; });

    cursor = FakeTRB::get(cursor->next);
    auto* setup_trb = static_cast<struct Setup*>(static_cast<TRB*>(cursor));
    ASSERT_EQ(setup_trb->TRT(), Setup::IN);

    cursor = FakeTRB::get(cursor->next);
    auto* data_trb = static_cast<ControlData*>(static_cast<TRB*>(cursor));
    ASSERT_EQ(data_trb->DIRECTION(), 1UL);
    ASSERT_EQ(data_trb->LENGTH(), kRequestedLen);
    ASSERT_NE(data_trb->ptr, 0ULL);

    std::vector<uint8_t> buf(kRequestedLen, 0xEE);
    std::vector<uint8_t> expected(kActualLen);
    for (size_t i = 0; i < kActualLen; ++i) {
      buf[i] = static_cast<uint8_t>(0x70 + i);
      expected[i] = buf[i];
    }

    cursor = FakeTRB::get(cursor->next);
    std::unique_ptr<TRBContext> context;
    ASSERT_OK(ring->CompleteTRB(cursor, &context));
    auto& req = std::get<Request>(*context->request);
    ASSERT_EQ(req.CopyTo(buf.data(), buf.size(), 0), buf.size());
    req.Complete(ZX_OK, kActualLen);

    driver_test().runtime().RunUntil([&] { return done; });
    EXPECT_EQ(read_data, expected);
  }

  // 3. OUT transfer with payload.
  {
    const std::vector<uint8_t> kOutPayload = {0xDE, 0xAD, 0xBE, 0xEF, 0x11, 0x22, 0x33};
    const size_t expected_doorbells = doorbell_count + 1;
    bool done = false;
    std::vector<uint8_t> read_data = {0xFF};
    hci_client
        ->Control({{
            .device_id = 0,
            .setup = fdescriptor::UsbSetup()
                         .bm_request_type(kStandardDeviceOut)
                         .b_request(0x55)
                         .w_value(0x1234)
                         .w_index(0x0003)
                         .w_length(static_cast<uint16_t>(kOutPayload.size())),
            .write = kOutPayload,
        }})
        .ThenExactlyOnce([&](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::Control>& result) {
          EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
          if (result.is_ok()) {
            read_data = std::move(result->read());
          }
          done = true;
        });

    driver_test().runtime().RunUntil([&] { return doorbell_count == expected_doorbells; });

    cursor = FakeTRB::get(cursor->next);
    auto* setup_trb = static_cast<struct Setup*>(static_cast<TRB*>(cursor));
    ASSERT_EQ(setup_trb->TRT(), Setup::OUT);

    cursor = FakeTRB::get(cursor->next);
    auto* data_trb = static_cast<ControlData*>(static_cast<TRB*>(cursor));
    ASSERT_EQ(data_trb->DIRECTION(), 0UL);
    ASSERT_EQ(data_trb->LENGTH(), kOutPayload.size());
    ASSERT_NE(data_trb->ptr, 0ULL);

    cursor = FakeTRB::get(cursor->next);
    auto* status_trb = static_cast<Status*>(static_cast<TRB*>(cursor));
    ASSERT_EQ(status_trb->DIRECTION(), 1UL);
    ASSERT_TRUE(status_trb->IOC());

    std::unique_ptr<TRBContext> context;
    ASSERT_OK(ring->CompleteTRB(cursor, &context));
    auto& req = std::get<Request>(*context->request);
    std::vector<uint8_t> observed_out(kOutPayload.size());
    ASSERT_EQ(req.CopyFrom(observed_out.data(), observed_out.size(), 0), observed_out.size());
    EXPECT_EQ(observed_out, kOutPayload);
    req.Complete(ZX_OK, kOutPayload.size());

    driver_test().runtime().RunUntil([&] { return done; });
    EXPECT_TRUE(read_data.empty());
  }

  // 4. Zero-length (no data stage) control transfer.
  {
    const size_t expected_doorbells = doorbell_count + 1;
    bool done = false;
    std::vector<uint8_t> read_data = {0xFF};
    hci_client
        ->Control({{
            .device_id = 0,
            .setup =
                fdescriptor::UsbSetup()
                    .bm_request_type(kStandardDeviceOut)
                    .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration))
                    .w_value(1)
                    .w_index(0)
                    .w_length(0),
            .write = {},
        }})
        .ThenExactlyOnce([&](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::Control>& result) {
          EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
          if (result.is_ok()) {
            read_data = std::move(result->read());
          }
          done = true;
        });

    driver_test().runtime().RunUntil([&] { return doorbell_count == expected_doorbells; });

    cursor = FakeTRB::get(cursor->next);
    auto* setup_trb = static_cast<struct Setup*>(static_cast<TRB*>(cursor));
    ASSERT_EQ(setup_trb->TRT(), Setup::NoDataStage);

    cursor = FakeTRB::get(cursor->next);
    auto* status_trb = static_cast<Status*>(static_cast<TRB*>(cursor));
    ASSERT_EQ(status_trb->DIRECTION(), 1UL);
    ASSERT_TRUE(status_trb->IOC());

    std::unique_ptr<TRBContext> context;
    ASSERT_OK(ring->CompleteTRB(cursor, &context));
    std::get<Request>(*context->request).Complete(ZX_OK, 0);

    driver_test().runtime().RunUntil([&] { return done; });
    EXPECT_TRUE(read_data.empty());
  }
}

TEST_F(XhciMmioHarness, ControlErrorPropagation) {
  ConnectDevice(1, USB_SPEED_HIGH);

  auto cr = crcr_next();
  ASSERT_EQ(Control::FromTRB(cr).Type(), Control::AddressDeviceCommand);
  fbl::RefPtr<DeviceState> state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);
  EndpointContext ep0_ctx = {};
  {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_TRUE(state->GetInputContext());
    ep0_ctx = ReadEndpointContext(*state->GetInputContext(), 64, 0);
  }
  const zx_paddr_t ring_phys =
      static_cast<zx_paddr_t>(static_cast<uint64_t>(ep0_ctx.dequeue_pointer_a) |
                              (static_cast<uint64_t>(ep0_ctx.dequeue_pointer_b) << 32)) &
      (~1ULL);
  FakeTRB* cursor = FakeTRB::get(ring_phys);
  TransferRing* ring = reinterpret_cast<TransferRing*>(cursor->ptr);

  size_t doorbell_count = 0;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 1 && target == 1) {
      doorbell_count++;
    }
  });

  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);
  fidl::Client<fuchsia_hardware_usb_hci::UsbHci> hci_client(
      std::move(*hci_client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  constexpr zx_status_t kErrorStatuses[] = {
      ZX_ERR_IO_REFUSED,
      ZX_ERR_CANCELED,
      ZX_ERR_IO_NOT_PRESENT,
      ZX_ERR_IO,
  };
  for (zx_status_t err_status : kErrorStatuses) {
    const size_t expected_doorbells = doorbell_count + 1;
    bool done = false;
    zx_status_t observed_status = ZX_OK;
    hci_client
        ->Control({{
            .device_id = 0,
            .setup =
                fdescriptor::UsbSetup()
                    .bm_request_type(kStandardDeviceIn)
                    .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                    .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                    .w_index(0)
                    .w_length(8),
            .write = {},
        }})
        .ThenExactlyOnce([&](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::Control>& result) {
          if (result.is_error() && result.error_value().is_domain_error()) {
            observed_status = result.error_value().domain_error();
          } else if (result.is_error()) {
            ADD_FAILURE() << result.error_value().FormatDescription();
            observed_status = result.error_value().framework_error().status();
          } else {
            ADD_FAILURE() << "Expected Control to fail with " << zx_status_get_string(err_status);
          }
          done = true;
        });

    driver_test().runtime().RunUntil([&] { return doorbell_count == expected_doorbells; });

    // Setup -> Data -> Status
    cursor = FakeTRB::get(cursor->next);
    cursor = FakeTRB::get(cursor->next);
    cursor = FakeTRB::get(cursor->next);
    std::unique_ptr<TRBContext> context;
    ASSERT_OK(ring->CompleteTRB(cursor, &context));
    std::get<Request>(*context->request).Complete(err_status, 0);

    driver_test().runtime().RunUntil([&] { return done; });
    EXPECT_EQ(observed_status, err_status);
  }
}

TEST_F(XhciMmioHarness, ConnectToEndpointConnectedStateUnbind) {
  auto doorbell = InstallCommandDoorbellListener();
  ConnectDevice(1, USB_SPEED_HIGH);

  UsbXhci* xhci = driver_test().driver();
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  auto state = xhci->GetDeviceState(0);
  ASSERT_TRUE(state);
  const int base_refs = state->ref_count_debug();

  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);
  fidl::WireSyncClient<fuchsia_hardware_usb_hci::UsbHci> hci_client(std::move(*hci_client_end));

  auto connect_endpoint = [&](uint8_t ep_addr, bool expect_get_info_ok) {
    auto [client_end, server_end] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
      auto res = hci_client->ConnectToEndpoint(0, ep_addr, std::move(server_end));
      ASSERT_TRUE(res.ok());
      ASSERT_TRUE(res->is_ok());
    }));
    fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> ep_client(std::move(client_end));
    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
      auto info = ep_client->GetInfo();
      if (expect_get_info_ok) {
        ASSERT_TRUE(info.is_ok()) << info.error_value().FormatDescription();
      } else {
        ASSERT_TRUE(info.is_error());
        ASSERT_TRUE(info.error_value().is_domain_error()) << info.error_value().FormatDescription();
        EXPECT_EQ(info.error_value().domain_error(), ZX_ERR_NOT_SUPPORTED);
      }
    }));
    return ep_client;
  };

  auto make_ep_desc = [](uint8_t ep_addr, fdescriptor::EndpointType type) {
    usb_endpoint_descriptor_t desc = {};
    desc.b_length = sizeof(desc);
    desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
    desc.b_endpoint_address = ep_addr;
    desc.bm_attributes = fidl::ToUnderlying(type);
    desc.w_max_packet_size = htole16(64);
    desc.b_interval = 1;
    return desc;
  };

  // Case 1: Never-enabled endpoint unbinding while connected must not submit StopEndpoint or
  // ConfigureEndpoint commands.
  {
    constexpr uint8_t kNeverEnabledEp = 0x82;
    const uint8_t ep_idx = XhciEndpointIndex(kNeverEnabledEp) - 1;
    {
      fbl::AutoLock _(&state->transaction_lock());
      EXPECT_EQ(state->TryGetEndpoint(ep_idx), nullptr);
    }

    auto ep_client = connect_endpoint(kNeverEnabledEp, /*expect_get_info_ok=*/false);
    {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ep = state->GetEndpoint(ep_idx);
      EXPECT_TRUE(ep.IsBound());
      EXPECT_FALSE(ep.transfer_ring().active());
    }
    EXPECT_EQ(state->ref_count_debug(), base_refs + 1);

    const size_t stops_before = doorbell->stop_endpoint_commands.load(std::memory_order_relaxed);
    const size_t cfgs_before =
        doorbell->configure_endpoint_commands.load(std::memory_order_relaxed);

    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
      auto cancel_res = ep_client->CancelAll();
      ASSERT_TRUE(cancel_res.is_error());
      ASSERT_TRUE(cancel_res.error_value().is_domain_error())
          << cancel_res.error_value().FormatDescription();
      EXPECT_EQ(cancel_res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
      ep_client = {};
    }));
    driver_test().runtime().RunUntilIdle();

    {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ep = state->GetEndpoint(ep_idx);
      EXPECT_FALSE(ep.IsBound());
      EXPECT_FALSE(ep.transfer_ring().active());
    }
    EXPECT_EQ(state->ref_count_debug(), base_refs);
    EXPECT_EQ(doorbell->stop_endpoint_commands.load(std::memory_order_relaxed), stops_before);
    EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_relaxed), cfgs_before);
  }

  // Case 2: Synchronously disabled endpoint unbinding while connected must not submit redundant
  // StopEndpoint or ConfigureEndpoint commands.
  {
    constexpr uint8_t kDisabledEp = 0x02;
    const uint8_t ep_idx = XhciEndpointIndex(kDisabledEp) - 1;
    const usb_endpoint_descriptor_t ep_desc =
        make_ep_desc(kDisabledEp, fdescriptor::EndpointType::kIsochronous);

    const size_t cfgs_before_enable =
        doorbell->configure_endpoint_commands.load(std::memory_order_relaxed);
    ASSERT_OK(xhci->UsbHciEnableEndpoint(0, &ep_desc, nullptr, /*enable=*/true));
    EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_relaxed),
              cfgs_before_enable + 1);

    auto ep_client = connect_endpoint(kDisabledEp, /*expect_get_info_ok=*/true);
    {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ep = state->GetEndpoint(ep_idx);
      EXPECT_TRUE(ep.IsBound());
      EXPECT_TRUE(ep.transfer_ring().active());
    }
    EXPECT_EQ(state->ref_count_debug(), base_refs + 1);

    ASSERT_OK(xhci->UsbHciEnableEndpoint(0, &ep_desc, nullptr, /*enable=*/false));
    EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_relaxed),
              cfgs_before_enable + 2);
    {
      fbl::AutoLock _(&state->transaction_lock());
      EXPECT_FALSE(state->GetEndpoint(ep_idx).transfer_ring().active());
    }

    const size_t stops_before = doorbell->stop_endpoint_commands.load(std::memory_order_relaxed);
    const size_t cfgs_before =
        doorbell->configure_endpoint_commands.load(std::memory_order_relaxed);

    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
      auto cancel_res = ep_client->CancelAll();
      ASSERT_TRUE(cancel_res.is_error());
      ASSERT_TRUE(cancel_res.error_value().is_domain_error())
          << cancel_res.error_value().FormatDescription();
      EXPECT_EQ(cancel_res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
      ep_client = {};
    }));
    driver_test().runtime().RunUntilIdle();

    {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ep = state->GetEndpoint(ep_idx);
      EXPECT_FALSE(ep.IsBound());
      EXPECT_FALSE(ep.transfer_ring().active());
    }
    EXPECT_EQ(state->ref_count_debug(), base_refs);
    EXPECT_EQ(doorbell->stop_endpoint_commands.load(std::memory_order_relaxed), stops_before);
    EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_relaxed), cfgs_before);
  }

  // Case 3: Active endpoint unbinding while connected must still issue StopEndpoint and
  // ConfigureEndpoint (drop) and deinitialize the transfer ring.
  {
    constexpr uint8_t kActiveEp = 0x81;
    const uint8_t xhci_idx = XhciEndpointIndex(kActiveEp);
    const uint8_t ep_idx = xhci_idx - 1;
    const usb_endpoint_descriptor_t ep_desc =
        make_ep_desc(kActiveEp, fdescriptor::EndpointType::kBulk);

    ASSERT_OK(xhci->UsbHciEnableEndpoint(0, &ep_desc, nullptr, /*enable=*/true));
    auto ep_client = connect_endpoint(kActiveEp, /*expect_get_info_ok=*/true);
    {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ep = state->GetEndpoint(ep_idx);
      EXPECT_TRUE(ep.IsBound());
      EXPECT_TRUE(ep.transfer_ring().active());
    }
    EXPECT_EQ(state->ref_count_debug(), base_refs + 1);

    const size_t stops_before = doorbell->stop_endpoint_commands.load(std::memory_order_relaxed);
    const size_t cfgs_before =
        doorbell->configure_endpoint_commands.load(std::memory_order_relaxed);

    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] { ep_client = {}; }));
    driver_test().runtime().RunUntilIdle();

    {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ep = state->GetEndpoint(ep_idx);
      EXPECT_FALSE(ep.IsBound());
      EXPECT_FALSE(ep.transfer_ring().active());
      const InputControlContext control = ReadInputControlContext(*state->GetInputContext());
      EXPECT_EQ(control.drop_flags, 1u << (xhci_idx + 1));
    }
    EXPECT_EQ(state->ref_count_debug(), base_refs);
    EXPECT_EQ(doorbell->stop_endpoint_commands.load(std::memory_order_relaxed), stops_before + 1);
    EXPECT_EQ(doorbell->last_stop_endpoint_slot.load(std::memory_order_relaxed), 1u);
    EXPECT_EQ(doorbell->last_stop_endpoint_dci.load(std::memory_order_relaxed), xhci_idx + 1);
    EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_relaxed),
              cfgs_before + 1);

    // A subsequent disable call after OnUnbound already disabled the endpoint must be a no-op.
    EXPECT_OK(xhci->UsbHciEnableEndpoint(0, &ep_desc, nullptr, /*enable=*/false));
    EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_relaxed),
              cfgs_before + 1);
  }

  state.reset();
  RunDeviceOffline(1);
}

TEST_F(XhciMmioHarness, DisableEndpointSkipsInactiveRing) {
  auto doorbell = InstallCommandDoorbellListener();
  ConnectDevice(1, USB_SPEED_HIGH);

  UsbXhci* xhci = driver_test().driver();
  auto state = xhci->GetDeviceState(0);
  ASSERT_TRUE(state);
  const size_t slot_size = xhci->slot_size_bytes();

  auto make_ep_desc = [](uint8_t ep_addr) {
    usb_endpoint_descriptor_t desc = {};
    desc.b_length = sizeof(desc);
    desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
    desc.b_endpoint_address = ep_addr;
    desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
    desc.w_max_packet_size = htole16(512);
    desc.b_interval = 1;
    return desc;
  };

  constexpr uint8_t kEp1In = 0x81;
  constexpr uint8_t kEp2In = 0x82;
  const usb_endpoint_descriptor_t ep1_desc = make_ep_desc(kEp1In);
  const usb_endpoint_descriptor_t ep2_desc = make_ep_desc(kEp2In);

  // 1. Disabling a never-enabled endpoint succeeds without allocating an Endpoint, mutating
  //    InputContext, or submitting a ConfigureEndpoint command.
  {
    InputControlContext prev_control = {};
    uint32_t prev_context_entries = 0;
    {
      fbl::AutoLock _(&state->transaction_lock());
      EXPECT_EQ(state->TryGetEndpoint(XhciEndpointIndex(kEp2In) - 1), nullptr);
      prev_control = ReadInputControlContext(*state->GetInputContext());
      prev_context_entries =
          ReadSlotContext(*state->GetInputContext(), slot_size).CONTEXT_ENTRIES();
    }
    const size_t cfgs_before =
        doorbell->configure_endpoint_commands.load(std::memory_order_relaxed);

    EXPECT_OK(xhci->UsbHciEnableEndpoint(0, &ep2_desc, nullptr, /*enable=*/false));
    EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_relaxed), cfgs_before);
    {
      fbl::AutoLock _(&state->transaction_lock());
      EXPECT_EQ(state->TryGetEndpoint(XhciEndpointIndex(kEp2In) - 1), nullptr);
      const InputControlContext control = ReadInputControlContext(*state->GetInputContext());
      EXPECT_EQ(control.drop_flags, prev_control.drop_flags);
      EXPECT_EQ(control.add_flags, prev_control.add_flags);
      EXPECT_EQ(ReadSlotContext(*state->GetInputContext(), slot_size).CONTEXT_ENTRIES(),
                prev_context_entries);
    }
  }

  // 2. Enable and disable kEp1In, then enable kEp2In and disable kEp1In a second time. The
  //    duplicate disable must be a no-op and leave InputContext (configured for kEp2In) untouched.
  ASSERT_OK(xhci->UsbHciEnableEndpoint(0, &ep1_desc, nullptr, /*enable=*/true));
  ASSERT_OK(xhci->UsbHciEnableEndpoint(0, &ep1_desc, nullptr, /*enable=*/false));
  ASSERT_OK(xhci->UsbHciEnableEndpoint(0, &ep2_desc, nullptr, /*enable=*/true));

  InputControlContext prev_control = {};
  uint32_t prev_context_entries = 0;
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_FALSE(state->GetEndpoint(XhciEndpointIndex(kEp1In) - 1).transfer_ring().active());
    EXPECT_TRUE(state->GetEndpoint(XhciEndpointIndex(kEp2In) - 1).transfer_ring().active());
    prev_control = ReadInputControlContext(*state->GetInputContext());
    prev_context_entries = ReadSlotContext(*state->GetInputContext(), slot_size).CONTEXT_ENTRIES();
    EXPECT_EQ(prev_context_entries, 5u);
  }
  const size_t cfgs_before_dup =
      doorbell->configure_endpoint_commands.load(std::memory_order_relaxed);

  EXPECT_OK(xhci->UsbHciEnableEndpoint(0, &ep1_desc, nullptr, /*enable=*/false));
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_relaxed), cfgs_before_dup);
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_TRUE(state->GetEndpoint(XhciEndpointIndex(kEp2In) - 1).transfer_ring().active());
    const InputControlContext control = ReadInputControlContext(*state->GetInputContext());
    EXPECT_EQ(control.drop_flags, prev_control.drop_flags);
    EXPECT_EQ(control.add_flags, prev_control.add_flags);
    EXPECT_EQ(ReadSlotContext(*state->GetInputContext(), slot_size).CONTEXT_ENTRIES(), 5u);
  }

  // 3. Disabling the still-active kEp2In endpoint still submits ConfigureEndpoint and clears it.
  EXPECT_OK(xhci->UsbHciEnableEndpoint(0, &ep2_desc, nullptr, /*enable=*/false));
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_relaxed),
            cfgs_before_dup + 1);
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_FALSE(state->GetEndpoint(XhciEndpointIndex(kEp2In) - 1).transfer_ring().active());
    EXPECT_EQ(ReadSlotContext(*state->GetInputContext(), slot_size).CONTEXT_ENTRIES(), 1u);
  }

  state.reset();
  RunDeviceOffline(1);
}

TEST_F(XhciMmioHarness, CancelControlValidationAndStoppedErrors) {
  bool cmd_doorbell_rang = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      cmd_doorbell_rang = true;
    }
  });

  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);

  std::optional<fidl::SyncClient<fuchsia_hardware_usb_hci::UsbHci>> hci_client;
  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
    hci_client.emplace(std::move(*hci_client_end));

    // 1. Out-of-bounds device_id.
    {
      auto res = (*hci_client)->CancelControl({{.device_id = 1000}});
      ASSERT_TRUE(res.is_error());
      ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
      EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
    }

    // 2. Valid device_id with no attached device.
    {
      auto res = (*hci_client)->CancelControl({{.device_id = 0}});
      ASSERT_TRUE(res.is_error());
      ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
      EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
    }
  }));

  // 3. Stopped controller.
  driver_test().driver()->Shutdown(ZX_OK);
  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
    auto res = (*hci_client)->CancelControl({{.device_id = 0}});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
  }));

  EXPECT_FALSE(cmd_doorbell_rang);
}

TEST_F(XhciMmioHarness, CancelControlCancelsPendingControlBeforeReplying) {
  ConnectDevice(1, USB_SPEED_HIGH);

  auto cr = crcr_next();
  ASSERT_EQ(Control::FromTRB(cr).Type(), Control::AddressDeviceCommand);
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  ASSERT_OK(CompleteCommand(cr, &success_event));

  size_t ep0_doorbells = 0;
  size_t stop_ep_count = 0;
  size_t set_dequeue_count = 0;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 1 && target == 1) {
      ep0_doorbells++;
      return;
    }
    if (doorbell == 0) {
      cr = FakeTRB::get(cr->next);
      switch (Control::FromTRB(cr).Type()) {
        case Control::StopEndpointCommand: {
          auto* stop_cmd = reinterpret_cast<StopEndpoint*>(cr);
          EXPECT_EQ(stop_cmd->ENDPOINT(), 1UL);
          EXPECT_EQ(stop_cmd->SLOT(), 1UL);
          stop_ep_count++;
          EXPECT_OK(CompleteCommand(cr, &success_event));
          break;
        }
        case Control::SetTrDequeuePointerCommand: {
          auto* set_cmd = reinterpret_cast<SetTRDequeuePointer*>(cr);
          EXPECT_EQ(set_cmd->ENDPOINT(), 1UL);
          EXPECT_EQ(set_cmd->SLOT(), 1UL);
          set_dequeue_count++;
          EXPECT_OK(CompleteCommand(cr, &success_event));
          break;
        }
        default:
          ADD_FAILURE() << "Unexpected command TRB type: " << Control::FromTRB(cr).Type();
          break;
      }
    }
  });

  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);
  fidl::Client<fuchsia_hardware_usb_hci::UsbHci> hci_client(
      std::move(*hci_client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // 1. Pending Control transfer is replied with ZX_ERR_CANCELED strictly before CancelControl
  // replies ZX_OK.
  bool control_done = false;
  bool cancel_done = false;
  bool control_completed_before_cancel = false;
  zx_status_t control_status = ZX_OK;

  hci_client
      ->Control({{
          .device_id = 0,
          .setup = fdescriptor::UsbSetup()
                       .bm_request_type(kStandardDeviceIn)
                       .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                       .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                       .w_index(0)
                       .w_length(8),
          .write = {},
      }})
      .ThenExactlyOnce([&](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::Control>& result) {
        ASSERT_TRUE(result.is_error());
        ASSERT_TRUE(result.error_value().is_domain_error())
            << result.error_value().FormatDescription();
        control_status = result.error_value().domain_error();
        control_done = true;
      });

  driver_test().runtime().RunUntil([&] { return ep0_doorbells == 1; });
  EXPECT_FALSE(control_done);

  hci_client->CancelControl({{.device_id = 0}})
      .ThenExactlyOnce([&](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::CancelControl>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
        control_completed_before_cancel = control_done;
        cancel_done = true;
      });

  driver_test().runtime().RunUntil([&] { return control_done && cancel_done; });
  EXPECT_EQ(control_status, ZX_ERR_CANCELED);
  EXPECT_TRUE(control_completed_before_cancel);
  EXPECT_EQ(stop_ep_count, 1u);
  EXPECT_EQ(set_dequeue_count, 1u);

  // 2. Calling CancelControl again with no pending EP0 transfers succeeds without issuing
  // SetTRDequeuePointer.
  bool idle_cancel_done = false;
  hci_client->CancelControl({{.device_id = 0}})
      .ThenExactlyOnce([&](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::CancelControl>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
        idle_cancel_done = true;
      });

  driver_test().runtime().RunUntil([&] { return idle_cancel_done; });
  EXPECT_EQ(stop_ep_count, 2u);
  EXPECT_EQ(set_dequeue_count, 1u);
}

TEST_F(XhciMmioHarness, CancelControlPropagatesStopEndpointError) {
  ConnectDevice(1, USB_SPEED_HIGH);

  auto cr = crcr_next();
  ASSERT_EQ(Control::FromTRB(cr).Type(), Control::AddressDeviceCommand);
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  ASSERT_OK(CompleteCommand(cr, &success_event));

  CommandCompletionEvent fail_event;
  fail_event.set_CompletionCode(CommandCompletionEvent::ContextStateError);
  bool got_stop_endpoint = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell != 0) {
      return;
    }
    cr = FakeTRB::get(cr->next);
    if (Control::FromTRB(cr).Type() == Control::StopEndpointCommand) {
      got_stop_endpoint = true;
      EXPECT_OK(CompleteCommand(cr, &fail_event));
    }
  });

  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);

  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
    fidl::SyncClient<fuchsia_hardware_usb_hci::UsbHci> hci_client(std::move(*hci_client_end));
    auto res = hci_client->CancelControl({{.device_id = 0}});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_IO);
  }));

  EXPECT_TRUE(got_stop_endpoint);
  EXPECT_TRUE(driver_test().driver()->Running());
}

TEST_F(XhciMmioHarness, CancelControlCompletesOnControllerShutdown) {
  ConnectDevice(1, USB_SPEED_HIGH);

  auto cr = crcr_next();
  ASSERT_EQ(Control::FromTRB(cr).Type(), Control::AddressDeviceCommand);
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  ASSERT_OK(CompleteCommand(cr, &success_event));

  size_t ep0_doorbells = 0;
  bool stop_ep_queued = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 1 && target == 1) {
      ep0_doorbells++;
      return;
    }
    if (doorbell == 0) {
      cr = FakeTRB::get(cr->next);
      if (Control::FromTRB(cr).Type() == Control::StopEndpointCommand) {
        // Leave StopEndpoint pending on the command ring to simulate a halt before completion.
        stop_ep_queued = true;
      }
    }
  });

  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);
  fidl::Client<fuchsia_hardware_usb_hci::UsbHci> hci_client(
      std::move(*hci_client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  bool control_done = false;
  zx_status_t control_status = ZX_OK;
  hci_client
      ->Control({{
          .device_id = 0,
          .setup = fdescriptor::UsbSetup()
                       .bm_request_type(kStandardDeviceIn)
                       .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                       .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                       .w_index(0)
                       .w_length(8),
          .write = {},
      }})
      .ThenExactlyOnce([&](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::Control>& result) {
        ASSERT_TRUE(result.is_error());
        ASSERT_TRUE(result.error_value().is_domain_error())
            << result.error_value().FormatDescription();
        control_status = result.error_value().domain_error();
        control_done = true;
      });

  driver_test().runtime().RunUntil([&] { return ep0_doorbells == 1; });

  bool cancel_done = false;
  hci_client->CancelControl({{.device_id = 0}})
      .ThenExactlyOnce([&](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::CancelControl>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
        cancel_done = true;
      });

  driver_test().runtime().RunUntil([&] { return stop_ep_queued; });
  EXPECT_FALSE(control_done);
  EXPECT_FALSE(cancel_done);

  // Halting/shutting down the controller drains both the pending StopEndpoint command and the
  // pending EP0 Control request without requiring StopDriver().
  driver_test().driver()->Shutdown(ZX_OK);

  driver_test().runtime().RunUntil([&] { return control_done && cancel_done; });
  EXPECT_EQ(control_status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciMmioHarness, RequestQueueBoundsCheck) {
  ConnectDevice(1, USB_SPEED_HIGH);

  // 1. Invalid device_id
  {
    bool invoked = false;
    std::optional<TestRequest> request;
    AllocateRequest(&request, 0, 64, 1, [&](TestRequest req) {
      invoked = true;
      EXPECT_EQ(req.request()->response.status, ZX_ERR_INVALID_ARGS);
    });
    request->request()->header.device_id = 1000;
    RequestQueue(std::move(*request));
    EXPECT_TRUE(invoked);
  }

  // 2. Invalid ep_address (0x80)
  {
    bool invoked = false;
    std::optional<TestRequest> request;
    AllocateRequest(&request, 0, 64, 0x80, [&](TestRequest req) {
      invoked = true;
      EXPECT_EQ(req.request()->response.status, ZX_ERR_INVALID_ARGS);
    });
    request->request()->header.device_id = 0;
    RequestQueue(std::move(*request));
    EXPECT_TRUE(invoked);
  }

  // 3. Invalid ep_address (0x10)
  {
    bool invoked = false;
    std::optional<TestRequest> request;
    AllocateRequest(&request, 0, 64, 0x10, [&](TestRequest req) {
      invoked = true;
      EXPECT_EQ(req.request()->response.status, ZX_ERR_INVALID_ARGS);
    });
    request->request()->header.device_id = 0;
    RequestQueue(std::move(*request));
    EXPECT_TRUE(invoked);
  }
}

TEST_F(XhciMmioHarness, ResetEndpointBoundsCheck) {
  ConnectDevice(1, USB_SPEED_HIGH);
  EXPECT_EQ(driver_test().driver()->UsbHciResetEndpoint(1000, 1), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(driver_test().driver()->UsbHciResetEndpoint(0, 0x80), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(driver_test().driver()->UsbHciResetEndpoint(0, 0x10), ZX_ERR_INVALID_ARGS);
}

TEST_F(XhciMmioHarness, CancelAllBoundsAndEP0) {
  ConnectDevice(1, USB_SPEED_HIGH);

  // 1. Invalid device_id
  EXPECT_EQ(driver_test().driver()->UsbHciCancelAll(1000, 1), ZX_ERR_INVALID_ARGS);

  // 2. Invalid ep_address (0x80)
  EXPECT_EQ(driver_test().driver()->UsbHciCancelAll(0, 0x80), ZX_ERR_INVALID_ARGS);

  // 3. Invalid ep_address (0x10)
  EXPECT_EQ(driver_test().driver()->UsbHciCancelAll(0, 0x10), ZX_ERR_INVALID_ARGS);

  // 4. CancelAll on EP0 (ep_address == 0)
  // Complete AddressDeviceCommand
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  auto cr = crcr_next();
  ASSERT_NE(cr, nullptr);
  EXPECT_EQ(Control::FromTRB(cr).Type(), Control::AddressDeviceCommand);
  EXPECT_OK(CompleteCommand(cr, &success_event));

  // Now execute CancelAll on EP0 (ep_address == 0).
  // This sends StopEndpoint for DCI 1 (ENDPOINT == 1).
  bool got_stop_endpoint = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      cr = FakeTRB::get(cr->next);
      Control control = Control::FromTRB(cr);
      switch (control.Type()) {
        case Control::StopEndpointCommand: {
          auto stop = reinterpret_cast<StopEndpoint*>(cr);
          EXPECT_EQ(stop->ENDPOINT(), 1u);
          EXPECT_EQ(stop->SLOT(), 1u);
          got_stop_endpoint = true;
          EXPECT_OK(CompleteCommand(cr, &success_event));
        } break;
      }
    }
  });

  zx_status_t status = driver_test().driver()->UsbHciCancelAll(0, 0);
  EXPECT_TRUE(got_stop_endpoint);
  EXPECT_OK(status);
}

TEST_F(XhciMmioHarness, DestructorCompletesPendingCommandWithIoNotPresent) {
  ConnectDevice(1, USB_SPEED_HIGH);
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  auto cr = crcr_next();
  ASSERT_NE(cr, nullptr);
  ASSERT_OK(CompleteCommand(cr, &success_event));

  UsbXhci* xhci = driver_test().driver();
  auto context = xhci->GetCommandRing()->AllocateContext();
  ASSERT_TRUE(context);
  fpromise::bridge<TRB*, zx_status_t> bridge;
  context->completer = std::move(bridge.completer);

  bool completed = false;
  zx_status_t completion_error = ZX_OK;
  xhci->ScheduleTask(0, bridge.consumer.promise()
                            .then([&](fpromise::result<TRB*, zx_status_t>& result)
                                      -> fpromise::result<void, zx_status_t> {
                              completed = true;
                              if (result.is_error()) {
                                completion_error = result.error();
                              }
                              return fpromise::ok();
                            })
                            .box());

  TRB cmd{};
  ASSERT_OK(xhci->GetCommandRing()->AddTRB(cmd, std::move(context)));

  // Also queue an EP0 transfer request whose completion wakes an interrupter task that queues a
  // follow-up command (modeling EnumerateDevice's GetDeviceDescriptor failure scheduling
  // DisableSlotCommand during teardown).
  fpromise::bridge<void, void> ep0_bridge;
  bool followup_cmd_completed = false;
  zx_status_t followup_cmd_error = ZX_OK;
  xhci->ScheduleTask(
      0, ep0_bridge.consumer.promise()
             .then([&](fpromise::result<void, void>&) -> fpromise::result<void, zx_status_t> {
               auto followup_ctx = xhci->GetCommandRing()->AllocateContext();
               EXPECT_TRUE(followup_ctx);
               fpromise::bridge<TRB*, zx_status_t> followup_bridge;
               followup_ctx->completer = std::move(followup_bridge.completer);
               xhci->ScheduleTask(0, followup_bridge.consumer.promise()
                                         .then([&](fpromise::result<TRB*, zx_status_t>& res)
                                                   -> fpromise::result<void, zx_status_t> {
                                           followup_cmd_completed = true;
                                           if (res.is_error()) {
                                             followup_cmd_error = res.error();
                                           }
                                           return fpromise::ok();
                                         })
                                         .box());
               TRB followup_trb{};
               EXPECT_OK(xhci->GetCommandRing()->AddTRB(followup_trb, std::move(followup_ctx)));
               return fpromise::ok();
             })
             .box());

  bool ep0_req_completed = false;
  std::optional<TestRequest> ep0_req;
  ASSERT_OK(AllocateRequest(&ep0_req, 0, 8, 0, [&](TestRequest req) {
    ep0_req_completed = true;
    EXPECT_EQ(req.request()->response.status, ZX_ERR_IO_NOT_PRESENT);
    ep0_bridge.completer.complete_ok();
  }));
  RequestQueue(std::move(*ep0_req));

  // Verify that StopDriver() and ShutdownAndDestroyDriver() drain the pending command with
  // ZX_ERR_IO_NOT_PRESENT and run the stopped interrupter's executor after both command ring and
  // transfer ring drains so follow-up commands scheduled by transfer completions also drain.
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  driver_test().ShutdownAndDestroyDriver();
  EXPECT_TRUE(completed);
  EXPECT_EQ(completion_error, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(ep0_req_completed);
  EXPECT_TRUE(followup_cmd_completed);
  EXPECT_EQ(followup_cmd_error, ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciMmioHarness, DestructorDoesNotInstantiateUnusedEndpointsOrLeakConfiguredHub) {
  ConnectDevice(1, USB_SPEED_HIGH);
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  auto cr = crcr_next();
  ASSERT_NE(cr, nullptr);
  ASSERT_OK(CompleteCommand(cr, &success_event));

  UsbXhci* xhci = driver_test().driver();
  auto root_hub_state = xhci->GetDeviceState(0);
  ASSERT_TRUE(root_hub_state);

  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      cr = FakeTRB::get(cr->next);
      ASSERT_NE(cr, nullptr);
      EXPECT_OK(CompleteCommand(cr, &success_event));
    }
  });

  usb_hub_descriptor_t hub_desc = {};
  hub_desc.b_nbr_ports = 4;
  ASSERT_OK(xhci->UsbHciConfigureHub(0, USB_SPEED_HIGH, &hub_desc, true));

  // Set up a nested hub on slot 2 parented to root_hub_state.
  const uint8_t child_slot = AllocateSlot();
  ASSERT_EQ(child_slot, 2u);
  HubInfo parent_hub_info(root_hub_state, 0, USB_SPEED_HIGH, true);
  parent_hub_info.speed = USB_SPEED_HIGH;
  parent_hub_info.rh_port = 1;
  parent_hub_info.parent_port_number = 1;
  parent_hub_info.route_string = 1;
  xhci->SetDeviceInformation(child_slot, 1, parent_hub_info);
  (void)xhci->AddressDeviceCommand(child_slot, 1, parent_hub_info, true);

  auto child_hub_state = xhci->GetDeviceState(1);
  ASSERT_TRUE(child_hub_state);
  ASSERT_OK(xhci->UsbHciConfigureHub(1, USB_SPEED_HIGH, &hub_desc, false));

  {
    fbl::AutoLock _(&root_hub_state->transaction_lock());
    ASSERT_TRUE(root_hub_state->GetHubLocked().has_value());
    EXPECT_EQ(root_hub_state->GetHubLocked()->hub_state.get(), nullptr);
    for (uint8_t i = 0; i < kMaxEndpoints; i++) {
      EXPECT_EQ(root_hub_state->TryGetEndpoint(i), nullptr);
    }
  }
  {
    fbl::AutoLock _(&child_hub_state->transaction_lock());
    ASSERT_TRUE(child_hub_state->GetHubLocked().has_value());
    EXPECT_EQ(child_hub_state->GetHubLocked()->hub_state.get(), root_hub_state.get());
    EXPECT_EQ(child_hub_state->GetHubLocked()->hub_depth, 1u);
    for (uint8_t i = 0; i < kMaxEndpoints; i++) {
      EXPECT_EQ(child_hub_state->TryGetEndpoint(i), nullptr);
    }
  }

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  driver_test().ShutdownAndDestroyDriver();

  {
    fbl::AutoLock _(&root_hub_state->transaction_lock());
    EXPECT_FALSE(root_hub_state->GetHubLocked().has_value());
    for (uint8_t i = 0; i < kMaxEndpoints; i++) {
      EXPECT_EQ(root_hub_state->TryGetEndpoint(i), nullptr);
    }
  }
  {
    fbl::AutoLock _(&child_hub_state->transaction_lock());
    EXPECT_FALSE(child_hub_state->GetHubLocked().has_value());
    for (uint8_t i = 0; i < kMaxEndpoints; i++) {
      EXPECT_EQ(child_hub_state->TryGetEndpoint(i), nullptr);
    }
  }
}

TEST_F(XhciHarness, HciFinalizeZeroScratchpadBuffers) {
  driver_test().RunInEnvironmentTypeContext(
      [](XhciTestEnvironment& env) { env.fake_device().set_max_scratchpad_buffers(0, 0); });
  ASSERT_TRUE(driver_test()
                  .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
                    xhci_config::Config fake_config;
                    fake_config.enable_suspend() = false;
                    args.config(fake_config.ToVmo());
                  })
                  .is_ok());
  ASSERT_OK(driver_test().driver()->TestInit(this));

  zx_paddr_t dcbaa_phys = driver_test().RunInEnvironmentTypeContext<zx_paddr_t>(
      [](XhciTestEnvironment& env) { return env.fake_device().dcbaa_phys(); });
  ASSERT_NE(dcbaa_phys, 0u);
  uint64_t* dcbaa_virt = ddk_fake::PhysToVirt<uint64_t*>(dcbaa_phys);
  EXPECT_EQ(dcbaa_virt[0], 0u);

  ASSERT_TRUE(driver_test().StopDriver().is_ok());
}

TEST_F(XhciHarness, HciFinalizeMaxSinglePageScratchpadBuffers) {
  // Exercise the exact maximum count fitting in a single 4 KiB Scratchpad Buffer Array page
  // (512 * 8 == 4096 bytes when zx_system_get_page_size() == 4096). Previously, an erroneous +1
  // inflated 512 to 513 and failed HciFinalize() with ZX_ERR_NOT_SUPPORTED.
  const size_t max_entries = zx_system_get_page_size() / sizeof(uint64_t);
  if (max_entries > 1023) {
    GTEST_SKIP() << "System page size exceeds 10-bit HCSPARAMS2 scratchpad count range";
  }
  const auto low = static_cast<uint8_t>(max_entries & 0x1fu);
  const auto high = static_cast<uint8_t>(max_entries >> 5u);

  driver_test().RunInEnvironmentTypeContext([low, high](XhciTestEnvironment& env) {
    env.fake_device().set_max_scratchpad_buffers(low, high);
  });
  ASSERT_TRUE(driver_test()
                  .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
                    xhci_config::Config fake_config;
                    fake_config.enable_suspend() = false;
                    args.config(fake_config.ToVmo());
                  })
                  .is_ok());
  ASSERT_OK(driver_test().driver()->TestInit(this));

  zx_paddr_t dcbaa_phys = driver_test().RunInEnvironmentTypeContext<zx_paddr_t>(
      [](XhciTestEnvironment& env) { return env.fake_device().dcbaa_phys(); });
  ASSERT_NE(dcbaa_phys, 0u);
  uint64_t* dcbaa_virt = ddk_fake::PhysToVirt<uint64_t*>(dcbaa_phys);
  ASSERT_NE(dcbaa_virt[0], 0u);

  uint64_t* scratchpad_array = ddk_fake::PhysToVirt<uint64_t*>(dcbaa_virt[0]);
  EXPECT_NE(scratchpad_array[0], 0u);
  EXPECT_NE(scratchpad_array[max_entries - 1], 0u);

  ASSERT_TRUE(driver_test().StopDriver().is_ok());
}

TEST_F(XhciHarness, HciFinalizeScratchpadBufferCountExceedsPageReturnsNotSupported) {
  const size_t over_entries = (zx_system_get_page_size() / sizeof(uint64_t)) + 1;
  if (over_entries > 1023) {
    GTEST_SKIP() << "System page size exceeds 10-bit HCSPARAMS2 scratchpad count range";
  }
  const auto low = static_cast<uint8_t>(over_entries & 0x1fu);
  const auto high = static_cast<uint8_t>(over_entries >> 5u);

  driver_test().RunInEnvironmentTypeContext([low, high](XhciTestEnvironment& env) {
    env.fake_device().set_max_scratchpad_buffers(low, high);
  });
  ASSERT_TRUE(driver_test()
                  .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
                    xhci_config::Config fake_config;
                    fake_config.enable_suspend() = false;
                    args.config(fake_config.ToVmo());
                  })
                  .is_ok());
  EXPECT_EQ(driver_test().driver()->TestInit(this).status_value(), ZX_ERR_NOT_SUPPORTED);

  ASSERT_TRUE(driver_test().StopDriver().is_ok());
}

TEST_F(XhciHarness, HciFinalizeHighScratchpadBufferCount) {
  // Exercise an odd multi-field count: MAX_SCRATCHPAD_BUFFERS_LOW (3) |
  // (MAX_SCRATCHPAD_BUFFERS_HIGH (2) << 5) == 67, verifying that bit 0 does not mask an erroneous
  // +1 and all 67 entries (0..66) are populated.
  constexpr uint8_t kLow = 3;
  constexpr uint8_t kHigh = 2;
  constexpr size_t kExpectedCount = static_cast<size_t>(kLow) | (static_cast<size_t>(kHigh) << 5u);
  static_assert(kExpectedCount == 67);

  driver_test().RunInEnvironmentTypeContext(
      [](XhciTestEnvironment& env) { env.fake_device().set_max_scratchpad_buffers(kLow, kHigh); });
  ASSERT_TRUE(driver_test()
                  .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
                    xhci_config::Config fake_config;
                    fake_config.enable_suspend() = false;
                    args.config(fake_config.ToVmo());
                  })
                  .is_ok());
  ASSERT_OK(driver_test().driver()->TestInit(this));

  zx_paddr_t dcbaa_phys = driver_test().RunInEnvironmentTypeContext<zx_paddr_t>(
      [](XhciTestEnvironment& env) { return env.fake_device().dcbaa_phys(); });
  ASSERT_NE(dcbaa_phys, 0u);
  uint64_t* dcbaa_virt = ddk_fake::PhysToVirt<uint64_t*>(dcbaa_phys);
  ASSERT_NE(dcbaa_virt[0], 0u);

  uint64_t* scratchpad_array = ddk_fake::PhysToVirt<uint64_t*>(dcbaa_virt[0]);
  for (size_t i = 0; i < kExpectedCount; ++i) {
    EXPECT_NE(scratchpad_array[i], 0u) << "scratchpad_array[" << i << "] was left uninitialized";
  }
  EXPECT_EQ(scratchpad_array[kExpectedCount], 0u);

  ASSERT_TRUE(driver_test().StopDriver().is_ok());
}

TEST_F(XhciMmioHarness, ConfigureHubWithActiveEndpointAndDisableEndpoint) {
  usb_hub_descriptor_t hs_hub_desc = {};
  hs_hub_desc.b_nbr_ports = 4;
  hs_hub_desc.w_hub_characteristics = htole16(0x0040);  // TTT = 2

  // Invalid device_id, null descriptor, and unallocated slot checks.
  EXPECT_EQ(driver_test().driver()->UsbHciConfigureHub(1000, USB_SPEED_HIGH, &hs_hub_desc, true),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(driver_test().driver()->UsbHciConfigureHub(0, USB_SPEED_HIGH, nullptr, true),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(driver_test().driver()->UsbHciConfigureHub(0, USB_SPEED_HIGH, &hs_hub_desc, true),
            ZX_ERR_IO_NOT_PRESENT);

  ConnectDevice(1, USB_SPEED_FULL);
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  CommandCompletionEvent param_error_event;
  param_error_event.set_CompletionCode(CommandCompletionEvent::ParameterError);

  auto cr = crcr_next();
  ASSERT_NE(cr, nullptr);
  ASSERT_EQ(Control::FromTRB(cr).Type(), Control::AddressDeviceCommand);
  ASSERT_OK(CompleteCommand(cr, &success_event));

  CommandCompletionEvent* next_event = &success_event;
  size_t configure_cmd_count = 0;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      cr = FakeTRB::get(cr->next);
      ASSERT_NE(cr, nullptr);
      if (Control::FromTRB(cr).Type() == Control::ConfigureEndpointCommand) {
        ++configure_cmd_count;
      }
      EXPECT_OK(CompleteCommand(cr, next_event));
    }
  });

  // Enable interrupt IN endpoint 0x81 first so CONTEXT_ENTRIES becomes 3.
  usb_endpoint_descriptor_t int_ep_desc = {};
  int_ep_desc.b_length = sizeof(usb_endpoint_descriptor_t);
  int_ep_desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  int_ep_desc.b_endpoint_address = 0x81;
  int_ep_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt);
  int_ep_desc.w_max_packet_size = htole16(8);
  int_ep_desc.b_interval = 4;

  ASSERT_OK(driver_test().driver()->UsbHciEnableEndpoint(0, &int_ep_desc, nullptr, true));
  ASSERT_EQ(configure_cmd_count, 1u);

  // Verify both command failure rollback (preserving CONTEXT_ENTRIES) and High-Speed / Full-Speed
  // TTT handling on success.
  usb_hub_descriptor_t fs_hub_desc = {};
  fs_hub_desc.b_nbr_ports = 7;
  fs_hub_desc.w_hub_characteristics = htole16(0x0060);

  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);
  const size_t slot_size = driver_test().driver()->slot_size_bytes();

  next_event = &param_error_event;
  EXPECT_EQ(driver_test().driver()->UsbHciConfigureHub(0, USB_SPEED_FULL, &fs_hub_desc, false),
            ZX_ERR_IO);
  EXPECT_EQ(configure_cmd_count, 2u);
  {
    fbl::AutoLock l(&state->transaction_lock());
    EXPECT_FALSE(state->GetHubLocked().has_value());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    EXPECT_EQ(control.drop_flags, 0u);
    EXPECT_EQ(control.add_flags, 0u);
    const SlotContext slot_ctx = ReadSlotContext(input_context, slot_size);
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), 3u);
    EXPECT_EQ(slot_ctx.HUB(), 0u);
    EXPECT_EQ(slot_ctx.PORT_COUNT(), 0u);
    EXPECT_EQ(slot_ctx.PORTNO(), 1u);
    EXPECT_EQ(slot_ctx.SPEED(), USB_SPEED_FULL);
  }

  next_event = &success_event;
  EXPECT_OK(driver_test().driver()->UsbHciConfigureHub(0, USB_SPEED_HIGH, &hs_hub_desc, true));
  EXPECT_EQ(configure_cmd_count, 3u);
  {
    fbl::AutoLock l(&state->transaction_lock());
    const SlotContext slot_ctx = ReadSlotContext(*state->GetInputContext(), slot_size);
    EXPECT_EQ(slot_ctx.HUB(), 1u);
    EXPECT_EQ(slot_ctx.PORT_COUNT(), 4u);
    EXPECT_EQ(slot_ctx.TTT(), 2u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 1u);
    EXPECT_EQ(slot_ctx.SPEED(), USB_SPEED_HIGH);
  }

  EXPECT_OK(driver_test().driver()->UsbHciConfigureHub(0, USB_SPEED_FULL, &fs_hub_desc, false));
  EXPECT_EQ(configure_cmd_count, 4u);

  {
    fbl::AutoLock l(&state->transaction_lock());
    ASSERT_TRUE(state->GetHubLocked().has_value());
    EXPECT_EQ(state->GetHubLocked()->hub_state.get(), nullptr);
    EXPECT_TRUE(state->GetHubLocked()->hub_configured);
    EXPECT_EQ(state->GetHubLocked()->hub_depth, 0u);
    for (const auto& dev_id : state->GetHubLocked()->port_to_device) {
      EXPECT_EQ(dev_id, std::nullopt);
    }
    state->GetHubLocked()->port_to_device[2] = 5;

    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    EXPECT_EQ(control.drop_flags, 0u);
    EXPECT_EQ(control.add_flags, 1u);
    const SlotContext slot_ctx = ReadSlotContext(input_context, slot_size);
    EXPECT_EQ(slot_ctx.HUB(), 1u);
    EXPECT_EQ(slot_ctx.PORT_COUNT(), 7u);
    EXPECT_EQ(slot_ctx.TTT(), 0u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 0u);
  }

  // Reconfiguring an already-configured hub must preserve hub_depth and port_to_device without
  // creating a self-referencing hub_state RefPtr cycle.
  EXPECT_OK(driver_test().driver()->UsbHciConfigureHub(0, USB_SPEED_FULL, &fs_hub_desc, false));
  EXPECT_EQ(configure_cmd_count, 5u);
  {
    fbl::AutoLock l(&state->transaction_lock());
    ASSERT_TRUE(state->GetHubLocked().has_value());
    EXPECT_EQ(state->GetHubLocked()->hub_state.get(), nullptr);
    EXPECT_TRUE(state->GetHubLocked()->hub_configured);
    EXPECT_EQ(state->GetHubLocked()->hub_depth, 0u);
    EXPECT_EQ(state->GetHubLocked()->port_to_device[2], 5u);
    EXPECT_EQ(state->GetHubLocked()->port_to_device[0], std::nullopt);
  }

  // Enable a second endpoint (0x82, index 4 -> DCI 5) so CONTEXT_ENTRIES becomes 5.
  usb_endpoint_descriptor_t second_ep_desc = int_ep_desc;
  second_ep_desc.b_endpoint_address = 0x82;
  ASSERT_OK(driver_test().driver()->UsbHciEnableEndpoint(0, &second_ep_desc, nullptr, true));
  EXPECT_EQ(configure_cmd_count, 6u);

  // Disabling 0x82 (DCI 5) while 0x81 (DCI 3) remains active must update CONTEXT_ENTRIES to 3.
  EXPECT_OK(driver_test().driver()->UsbHciEnableEndpoint(0, &second_ep_desc, nullptr, false));
  EXPECT_EQ(configure_cmd_count, 7u);
  {
    fbl::AutoLock l(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    EXPECT_EQ(control.drop_flags, 1u << 5u);
    EXPECT_EQ(control.add_flags, 1u);
    const SlotContext slot_ctx = ReadSlotContext(input_context, slot_size);
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), 3u);
    const EndpointContext disabled_ep =
        ReadEndpointContext(input_context, slot_size, XhciEndpointIndex(0x82));
    EXPECT_EQ(disabled_ep.a, 0u);
    EXPECT_EQ(disabled_ep.b, 0u);
    EXPECT_EQ(disabled_ep.dequeue_pointer_a, 0u);
    EXPECT_EQ(disabled_ep.dequeue_pointer_b, 0u);
    EXPECT_EQ(disabled_ep.c, 0u);
  }

  // Disabling the last remaining non-EP0 endpoint (0x81, DCI 3) must reset CONTEXT_ENTRIES to 1.
  EXPECT_OK(driver_test().driver()->UsbHciEnableEndpoint(0, &int_ep_desc, nullptr, false));
  EXPECT_EQ(configure_cmd_count, 8u);
  {
    fbl::AutoLock l(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    EXPECT_EQ(control.drop_flags, 1u << 3u);
    EXPECT_EQ(control.add_flags, 1u);
    const SlotContext slot_ctx = ReadSlotContext(input_context, slot_size);
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), 1u);
    const EndpointContext disabled_ep =
        ReadEndpointContext(input_context, slot_size, XhciEndpointIndex(0x81));
    EXPECT_EQ(disabled_ep.a, 0u);
    EXPECT_EQ(disabled_ep.b, 0u);
    EXPECT_EQ(disabled_ep.dequeue_pointer_a, 0u);
    EXPECT_EQ(disabled_ep.dequeue_pointer_b, 0u);
    EXPECT_EQ(disabled_ep.c, 0u);
  }

  // Configuring a nested Tier-2 hub attached downstream of slot 1 must preserve its parent
  // hub_state (pointing to slot 1 rather than creating a self-reference), increment hub_depth to 1
  // once, and preserve both on subsequent reconfiguration.
  const uint8_t tier2_slot = AllocateSlot();
  ASSERT_EQ(tier2_slot, 2u);
  HubInfo tier2_parent(state, 0, USB_SPEED_FULL, false);
  tier2_parent.speed = USB_SPEED_FULL;
  tier2_parent.rh_port = 1;
  tier2_parent.parent_port_number = 1;
  tier2_parent.route_string = 1;
  driver_test().driver()->SetDeviceInformation(tier2_slot, 1, tier2_parent);
  (void)driver_test().driver()->AddressDeviceCommand(tier2_slot, 1, tier2_parent, true);

  EXPECT_OK(driver_test().driver()->UsbHciConfigureHub(1, USB_SPEED_FULL, &fs_hub_desc, false));
  auto tier2_state = driver_test().driver()->GetDeviceState(1);
  ASSERT_TRUE(tier2_state);
  {
    fbl::AutoLock l(&tier2_state->transaction_lock());
    ASSERT_TRUE(tier2_state->GetHubLocked().has_value());
    EXPECT_EQ(tier2_state->GetHubLocked()->hub_state.get(), state.get());
    EXPECT_TRUE(tier2_state->GetHubLocked()->hub_configured);
    EXPECT_EQ(tier2_state->GetHubLocked()->hub_depth, 1u);
    tier2_state->GetHubLocked()->port_to_device[0] = 9;
  }

  EXPECT_OK(driver_test().driver()->UsbHciConfigureHub(1, USB_SPEED_FULL, &fs_hub_desc, false));
  {
    fbl::AutoLock l(&tier2_state->transaction_lock());
    ASSERT_TRUE(tier2_state->GetHubLocked().has_value());
    EXPECT_EQ(tier2_state->GetHubLocked()->hub_state.get(), state.get());
    EXPECT_TRUE(tier2_state->GetHubLocked()->hub_configured);
    EXPECT_EQ(tier2_state->GetHubLocked()->hub_depth, 1u);
    EXPECT_EQ(tier2_state->GetHubLocked()->port_to_device[0], 9u);
  }

  // If the device disconnects (ResetHci clears hub_ and marks disconnecting_) while ConfigureHub's
  // ConfigureEndpointCommand is in flight and the command fails, rollback must not resurrect hub_
  // or its parent hub_state reference.
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      cr = FakeTRB::get(cr->next);
      ASSERT_NE(cr, nullptr);
      if (Control::FromTRB(cr).Type() == Control::ConfigureEndpointCommand) {
        ++configure_cmd_count;
      }
      tier2_state->ResetHci();
      EXPECT_OK(CompleteCommand(cr, &param_error_event));
    }
  });
  EXPECT_EQ(driver_test().driver()->UsbHciConfigureHub(1, USB_SPEED_FULL, &fs_hub_desc, false),
            ZX_ERR_IO);
  {
    fbl::AutoLock l(&tier2_state->transaction_lock());
    EXPECT_TRUE(tier2_state->IsDisconnecting());
    EXPECT_FALSE(tier2_state->GetHubLocked().has_value());
  }
}

TEST_F(XhciMmioHarness, HighBandwidthAndSuperSpeedInterruptEsitPayload) {
  ConnectDevice(1, USB_SPEED_HIGH);
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);

  auto cr = crcr_next();
  ASSERT_NE(cr, nullptr);
  ASSERT_EQ(Control::FromTRB(cr).Type(), Control::AddressDeviceCommand);
  ASSERT_OK(CompleteCommand(cr, &success_event));

  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      cr = FakeTRB::get(cr->next);
      ASSERT_NE(cr, nullptr);
      EXPECT_OK(CompleteCommand(cr, &success_event));
    }
  });

  // High-Speed high-bandwidth interrupt endpoint: bits 12:11 == 2 (3 transactions per microframe)
  // and 1024-byte max packet size -> MaxBurstSize == 2, MAX_ESIT_PAYLOAD_LOW == 3072.
  usb_endpoint_descriptor_t hs_int_ep = {};
  hs_int_ep.b_length = sizeof(usb_endpoint_descriptor_t);
  hs_int_ep.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  hs_int_ep.b_endpoint_address = 0x81;
  hs_int_ep.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt);
  hs_int_ep.w_max_packet_size = htole16(static_cast<uint16_t>((2u << 11) | 1024u));
  hs_int_ep.b_interval = 1;

  ASSERT_OK(driver_test().driver()->UsbHciEnableEndpoint(0, &hs_int_ep, nullptr, true));

  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);
  const size_t slot_size = driver_test().driver()->slot_size_bytes();
  const uint8_t ep_index = XhciEndpointIndex(hs_int_ep.b_endpoint_address);
  {
    fbl::AutoLock l(&state->transaction_lock());
    const EndpointContext ep_ctx =
        ReadEndpointContext(*state->GetInputContext(), slot_size, ep_index);
    EXPECT_EQ(ep_ctx.MAX_PACKET_SIZE(), 1024u);
    EXPECT_EQ(ep_ctx.MaxBurstSize(), 2u);
    EXPECT_EQ(ep_ctx.MAX_ESIT_PAYLOAD_LOW(), 3072u);
  }

  ASSERT_OK(driver_test().driver()->UsbHciEnableEndpoint(0, &hs_int_ep, nullptr, false));

  // SuperSpeed interrupt endpoint with companion descriptor: b_max_burst == 3 and
  // w_bytes_per_interval == 2048 (distinct from 1024 * (3 + 1) == 4096) -> MaxBurstSize == 3,
  // MAX_ESIT_PAYLOAD_LOW == 2048.
  usb_endpoint_descriptor_t ss_int_ep = {};
  ss_int_ep.b_length = sizeof(usb_endpoint_descriptor_t);
  ss_int_ep.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  ss_int_ep.b_endpoint_address = 0x82;
  ss_int_ep.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt);
  ss_int_ep.w_max_packet_size = htole16(1024);
  ss_int_ep.b_interval = 1;

  usb_ss_ep_comp_descriptor_t ss_comp = {};
  ss_comp.b_length = sizeof(usb_ss_ep_comp_descriptor_t);
  ss_comp.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion);
  ss_comp.b_max_burst = 3;
  ss_comp.w_bytes_per_interval = htole16(2048);

  ASSERT_OK(driver_test().driver()->UsbHciEnableEndpoint(0, &ss_int_ep, &ss_comp, true));

  const uint8_t ss_ep_index = XhciEndpointIndex(ss_int_ep.b_endpoint_address);
  {
    fbl::AutoLock l(&state->transaction_lock());
    const EndpointContext ep_ctx =
        ReadEndpointContext(*state->GetInputContext(), slot_size, ss_ep_index);
    EXPECT_EQ(ep_ctx.MAX_PACKET_SIZE(), 1024u);
    EXPECT_EQ(ep_ctx.MaxBurstSize(), 3u);
    EXPECT_EQ(ep_ctx.MAX_ESIT_PAYLOAD_LOW(), 2048u);
  }

  ASSERT_OK(driver_test().driver()->UsbHciEnableEndpoint(0, &ss_int_ep, &ss_comp, false));

  // When w_bytes_per_interval is 0, MAX_ESIT_PAYLOAD_LOW falls back to
  // max_packet_size * (max_burst + 1) == 1024 * (3 + 1) == 4096.
  ss_comp.w_bytes_per_interval = 0;
  ASSERT_OK(driver_test().driver()->UsbHciEnableEndpoint(0, &ss_int_ep, &ss_comp, true));
  {
    fbl::AutoLock l(&state->transaction_lock());
    const EndpointContext ep_ctx =
        ReadEndpointContext(*state->GetInputContext(), slot_size, ss_ep_index);
    EXPECT_EQ(ep_ctx.MAX_PACKET_SIZE(), 1024u);
    EXPECT_EQ(ep_ctx.MaxBurstSize(), 3u);
    EXPECT_EQ(ep_ctx.MAX_ESIT_PAYLOAD_LOW(), 4096u);
  }
}

TEST_F(XhciMmioHarness, EnableEndpointReturnsNoMemoryOnAllocateContextFailure) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  constexpr uint8_t kBulkOutEp = 0x02;
  const uint8_t ep_idx = static_cast<uint8_t>(XhciEndpointIndex(kBulkOutEp) - 1);
  usb_endpoint_descriptor_t ep_desc = {};
  ep_desc.b_length = sizeof(ep_desc);
  ep_desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  ep_desc.b_endpoint_address = kBulkOutEp;
  ep_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  ep_desc.w_max_packet_size = htole16(512);

  {
    fbl::AutoLock _(&state->transaction_lock());
    WriteInputControlContext(*state->GetInputContext(), {.drop_flags = 0x55u, .add_flags = 0xaau});
  }
  xhci->GetCommandRing()->SetFailAllocateContextForTesting(true);
  auto clear_alloc_fail =
      fit::defer([xhci] { xhci->GetCommandRing()->SetFailAllocateContextForTesting(false); });
  EXPECT_STATUS(xhci->UsbHciEnableEndpoint(dev.device_id, &ep_desc, nullptr, true),
                ZX_ERR_NO_MEMORY);

  auto assert_untouched = [&] {
    EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 0u);
    fbl::AutoLock _(&state->transaction_lock());
    const InputControlContext control = ReadInputControlContext(*state->GetInputContext());
    EXPECT_EQ(control.drop_flags, 0x55u);
    EXPECT_EQ(control.add_flags, 0xaau);
    EXPECT_EQ(state->TryGetEndpoint(ep_idx), nullptr);
  };
  assert_untouched();

  // Verify the locked availability guard beats AllocateContext() OOM on the
  // 3-argument overload (which has no outer running_ check).
  {
    SCOPED_TRACE("stopping (!running_) + OOM");
    xhci->SetRunningForTesting(false);
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    auto outcome = ScheduleAsync(xhci->UsbHciEnableEndpoint(dev.device_id, &ep_desc, nullptr));
    EXPECT_TRUE(outcome->done);
    EXPECT_STATUS(outcome->status, ZX_ERR_IO_NOT_PRESENT);
    assert_untouched();
  }
  {
    SCOPED_TRACE("halted (!USBCMD.ENABLE) + OOM");
    SetControllerEnabled(false);
    auto restore_enable = fit::defer([this] { SetControllerEnabled(true); });
    auto outcome = ScheduleAsync(xhci->UsbHciEnableEndpoint(dev.device_id, &ep_desc, nullptr));
    EXPECT_TRUE(outcome->done);
    EXPECT_STATUS(outcome->status, ZX_ERR_IO_NOT_PRESENT);
    assert_untouched();
  }
  {
    SCOPED_TRACE("disconnecting + OOM");
    {
      fbl::AutoLock _(&state->transaction_lock());
      state->Disconnect();
    }
    auto outcome = ScheduleAsync(xhci->UsbHciEnableEndpoint(dev.device_id, &ep_desc, nullptr));
    EXPECT_TRUE(outcome->done);
    EXPECT_STATUS(outcome->status, ZX_ERR_IO_NOT_PRESENT);
    assert_untouched();
  }
  clear_alloc_fail.call();
}

TEST_F(XhciMmioHarness, EnableEndpointRollsBackSynchronouslyOnPreSubmitFailure) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  constexpr uint8_t kLowerEp = 0x01;
  const uint32_t expected_context_entries = static_cast<uint32_t>(XhciEndpointIndex(kLowerEp) + 1);
  usb_endpoint_descriptor_t lower_desc = {};
  lower_desc.b_length = sizeof(lower_desc);
  lower_desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  lower_desc.b_endpoint_address = kLowerEp;
  lower_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  lower_desc.w_max_packet_size = htole16(512);
  ASSERT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &lower_desc, nullptr, true));
  ASSERT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 1u);

  constexpr uint8_t kBulkOutEp = 0x02;
  const uint8_t ep_ctx_idx = XhciEndpointIndex(kBulkOutEp);
  const uint8_t ep_idx = static_cast<uint8_t>(ep_ctx_idx - 1);
  usb_endpoint_descriptor_t ep_desc = lower_desc;
  ep_desc.b_endpoint_address = kBulkOutEp;

  auto clear_add_trb_fail = fit::defer([] {
    g_fail_add_trb_ring.store(nullptr, std::memory_order_release);
    g_fail_add_trb_status.store(ZX_ERR_NO_MEMORY, std::memory_order_release);
  });
  for (const zx_status_t injected_error : {ZX_ERR_NO_MEMORY, ZX_ERR_IO_NOT_PRESENT}) {
    SCOPED_TRACE(zx_status_get_string(injected_error));
    ASSERT_FALSE(xhci->IsControllerHalted());
    g_fail_add_trb_status.store(injected_error, std::memory_order_release);
    g_fail_add_trb_ring.store(xhci->GetCommandRing(), std::memory_order_release);

    // Use the 3-argument async overload and inspect state before scheduling the
    // returned promise to prove pre-submit rollback runs synchronously under
    // transaction_lock() rather than in an async .then() continuation.
    auto promise = xhci->UsbHciEnableEndpoint(dev.device_id, &ep_desc, nullptr);
    g_fail_add_trb_ring.store(nullptr, std::memory_order_release);
    EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 1u);
    {
      fbl::AutoLock _(&state->transaction_lock());
      const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
      const InputControlContext control = ReadInputControlContext(input_context);
      const SlotContext slot_ctx = ReadSlotContext(input_context, xhci->slot_size_bytes());
      const EndpointContext ep_ctx =
          ReadEndpointContext(input_context, xhci->slot_size_bytes(), ep_ctx_idx);
      EXPECT_EQ(control.drop_flags, 0u);
      EXPECT_EQ(control.add_flags, 0u);
      EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), expected_context_entries);
      EXPECT_EQ(ep_ctx.EP_TYPE(), EndpointContext::Invalid);
      Endpoint* ep = state->TryGetEndpoint(ep_idx);
      ASSERT_NE(ep, nullptr);
      EXPECT_FALSE(ep->transfer_ring().active());
    }
    EXPECT_STATUS(xhci->RunSynchronously(0, std::move(promise)), injected_error);
  }
  clear_add_trb_fail.call();
  ASSERT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &ep_desc, nullptr, true));
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 2u);
}

TEST_F(XhciMmioHarness, EnableEndpointHoldsTransactionLockAcrossTrySubmitCommand) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  constexpr uint8_t kBulkOutEp = 0x02;
  const uint8_t ep_idx = static_cast<uint8_t>(XhciEndpointIndex(kBulkOutEp) - 1);
  usb_endpoint_descriptor_t ep_desc = {};
  ep_desc.b_length = sizeof(ep_desc);
  ep_desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  ep_desc.b_endpoint_address = kBulkOutEp;
  ep_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  ep_desc.w_max_packet_size = htole16(512);

  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  uint32_t cmd_count = 0;
  uint32_t last_cmd_type = 0;
  int trylock_result = thrd_error;
  auto clear_probe_listener = fit::defer([this] { SetDoorbellListener([](uint8_t, uint8_t) {}); });
  SetDoorbellListener([&](uint8_t db, uint8_t /*target*/) {
    if (db != 0) {
      return;
    }
    // Probe transaction_lock() from another thread while TrySubmitCommand()
    // rings doorbell 0; C11 mtx_trylock lacks a __TA_TRY_ACQUIRE annotation.
    std::thread probe([state, &trylock_result] __TA_NO_THREAD_SAFETY_ANALYSIS {
      trylock_result = mtx_trylock(state->transaction_lock().GetInternal());
      if (trylock_result == thrd_success) {
        mtx_unlock(state->transaction_lock().GetInternal());
      }
    });
    probe.join();
    for (auto& cmd : xhci->GetCommandRing()->TakePendingTRBs()) {
      ++cmd_count;
      if (cmd.trb) {
        last_cmd_type = Control::FromTRB(cmd.trb).Type();
      }
      if (cmd.completer.has_value()) {
        cmd.completer->complete_ok(&success_event);
      }
    }
  });

  ASSERT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &ep_desc, nullptr, true));
  clear_probe_listener.call();
  EXPECT_EQ(cmd_count, 1u);
  EXPECT_EQ(last_cmd_type, static_cast<uint32_t>(Control::ConfigureEndpointCommand));
  EXPECT_EQ(trylock_result, thrd_busy);
  {
    fbl::AutoLock _(&state->transaction_lock());
    Endpoint* ep = state->TryGetEndpoint(ep_idx);
    ASSERT_NE(ep, nullptr);
    EXPECT_TRUE(ep->transfer_ring().active());
  }
}

TEST_F(XhciMmioHarness, EnableEndpointFailureCancelsQueuedRequests) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  constexpr uint8_t kBulkOutEp = 0x02;
  const uint8_t ep_ctx_idx = XhciEndpointIndex(kBulkOutEp);
  const uint8_t ep_idx = static_cast<uint8_t>(ep_ctx_idx - 1);
  usb_endpoint_descriptor_t ep_desc = {};
  ep_desc.b_length = sizeof(ep_desc);
  ep_desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  ep_desc.b_endpoint_address = kBulkOutEp;
  ep_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  ep_desc.w_max_packet_size = htole16(512);

  std::unique_ptr<TRBContext> enable_cmd;
  std::shared_ptr<AsyncOutcome> outcome;
  {
    auto release_hold = HoldCommands(doorbell);
    outcome = ScheduleAsync(xhci->UsbHciEnableEndpoint(dev.device_id, &ep_desc, nullptr));
    EXPECT_FALSE(outcome->done);
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_FALSE(pending.is_empty());
    enable_cmd = pending.pop_front();
    ASSERT_TRUE(pending.is_empty());
    ASSERT_TRUE(enable_cmd->completer.has_value());
  }

  Endpoint* ep = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    ep = state->TryGetEndpoint(ep_idx);
    ASSERT_NE(ep, nullptr);
    ASSERT_TRUE(ep->transfer_ring().active());
  }

  // Queue a request while ConfigureEndpoint is still in flight and verify
  // rollback both cancels it and holds ScopedTransferCompletion across
  // RequestComplete().
  struct CompletionState {
    CompletionState(Endpoint* endpoint, fbl::Mutex* lock) : ep(endpoint), transaction_lock(lock) {}
    Endpoint* ep;
    fbl::Mutex* transaction_lock;
    libsync::Completion in_callback;
    libsync::Completion wait_done;
    std::atomic<bool> callback_ran{false};
    std::atomic<bool> transaction_lock_unlocked{false};
    std::atomic<bool> aborted{false};
    std::atomic<zx_status_t> status{ZX_OK};
    std::atomic<zx_off_t> actual{1};
  };
  auto completion = std::make_shared<CompletionState>(ep, &state->transaction_lock());
  std::thread waiter([completion] {
    completion->in_callback.Wait();
    if (!completion->aborted.load(std::memory_order_acquire)) {
      completion->ep->WaitForTransferCompletions();
    }
    completion->wait_done.Signal();
  });
  auto join_waiter = fit::defer([&] {
    completion->aborted.store(true, std::memory_order_release);
    completion->in_callback.Signal();
    if (waiter.joinable()) {
      waiter.join();
    }
  });

  std::optional<TestRequest> request;
  ASSERT_OK(AllocateRequest(&request, dev.device_id, 64, kBulkOutEp, [completion](TestRequest req) {
    if (completion->aborted.load(std::memory_order_acquire)) {
      return;
    }
    completion->transaction_lock_unlocked.store(IsMutexUnlocked(*completion->transaction_lock),
                                                std::memory_order_release);
    completion->status.store(req.request()->response.status, std::memory_order_release);
    completion->actual.store(req.request()->response.actual, std::memory_order_release);
    completion->callback_ran.store(true, std::memory_order_release);
    completion->in_callback.Signal();
    completion->ep->WaitForTransferCompletionWaiterForTesting();
    EXPECT_FALSE(completion->wait_done.signaled());
  }));
  ASSERT_TRUE(request.has_value());
  RequestQueue(std::move(*request));
  ASSERT_FALSE(completion->callback_ran.load(std::memory_order_acquire));

  CommandCompletionEvent bandwidth_error;
  bandwidth_error.set_CompletionCode(CommandCompletionEvent::BandwidthError);
  enable_cmd->completer->complete_ok(&bandwidth_error);
  xhci->RunUntilIdle();

  EXPECT_TRUE(outcome->done);
  EXPECT_STATUS(outcome->status, ZX_ERR_NO_RESOURCES);
  ASSERT_TRUE(completion->callback_ran.load(std::memory_order_acquire));
  EXPECT_TRUE(completion->transaction_lock_unlocked.load(std::memory_order_acquire));
  EXPECT_STATUS(completion->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
  EXPECT_EQ(completion->actual.load(std::memory_order_acquire), 0u);
  completion->wait_done.Wait();
  join_waiter.call();
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    const SlotContext slot_ctx = ReadSlotContext(input_context, xhci->slot_size_bytes());
    const EndpointContext ep_ctx =
        ReadEndpointContext(input_context, xhci->slot_size_bytes(), ep_ctx_idx);
    EXPECT_EQ(control.drop_flags, 0u);
    EXPECT_EQ(control.add_flags, 0u);
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), 1u);
    EXPECT_EQ(ep_ctx.EP_TYPE(), EndpointContext::Invalid);
    EXPECT_FALSE(ep->transfer_ring().active());
  }
}

TEST_F(XhciMmioHarness, EnableEndpointFailureAfterDisablePreservesInputContext) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  constexpr uint8_t kBulkOutEp = 0x02;
  const uint8_t ep_idx = static_cast<uint8_t>(XhciEndpointIndex(kBulkOutEp) - 1);
  usb_endpoint_descriptor_t first_desc = {};
  first_desc.b_length = sizeof(first_desc);
  first_desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  first_desc.b_endpoint_address = kBulkOutEp;
  first_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  first_desc.w_max_packet_size = htole16(512);

  std::unique_ptr<TRBContext> first_enable_cmd;
  std::shared_ptr<AsyncOutcome> first_outcome;
  {
    auto release_hold = HoldCommands(doorbell);
    first_outcome = ScheduleAsync(xhci->UsbHciEnableEndpoint(dev.device_id, &first_desc, nullptr));
    EXPECT_FALSE(first_outcome->done);
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_FALSE(pending.is_empty());
    first_enable_cmd = pending.pop_front();
    ASSERT_TRUE(pending.is_empty());
    ASSERT_TRUE(first_enable_cmd->completer.has_value());
  }

  uint64_t ring_token = 0;
  {
    fbl::AutoLock _(&state->transaction_lock());
    Endpoint* ep = state->TryGetEndpoint(ep_idx);
    ASSERT_NE(ep, nullptr);
    ASSERT_TRUE(ep->transfer_ring().active());
    ring_token = ep->transfer_ring().token();
  }

  // Disable without re-enabling (active() becomes false while token() stays
  // equal to ring_token), then seed distinct InputContext values.
  ASSERT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &first_desc, nullptr, false));
  {
    fbl::AutoLock _(&state->transaction_lock());
    Endpoint* ep = state->TryGetEndpoint(ep_idx);
    ASSERT_NE(ep, nullptr);
    ASSERT_FALSE(ep->transfer_ring().active());
    ASSERT_EQ(ep->transfer_ring().token(), ring_token);
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    WriteInputControlContext(input_context, {.drop_flags = 0x55u, .add_flags = 0xaau});
  }

  // Failing the stale enable must return early because !active() and leave
  // InputContext untouched.
  first_enable_cmd->completer->complete_ok(&doorbell->error_event);
  xhci->RunUntilIdle();

  EXPECT_TRUE(first_outcome->done);
  EXPECT_STATUS(first_outcome->status, ZX_ERR_IO);
  {
    fbl::AutoLock _(&state->transaction_lock());
    const InputControlContext control = ReadInputControlContext(*state->GetInputContext());
    EXPECT_EQ(control.drop_flags, 0x55u);
    EXPECT_EQ(control.add_flags, 0xaau);
  }
}

TEST_F(XhciMmioHarness, EnableEndpointFailureAfterReenablePreservesReplacementRing) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  constexpr uint8_t kBulkOutEp = 0x02;
  const uint8_t ep_ctx_idx = XhciEndpointIndex(kBulkOutEp);
  const uint8_t ep_idx = static_cast<uint8_t>(ep_ctx_idx - 1);
  usb_endpoint_descriptor_t first_desc = {};
  first_desc.b_length = sizeof(first_desc);
  first_desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  first_desc.b_endpoint_address = kBulkOutEp;
  first_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  first_desc.w_max_packet_size = htole16(512);

  std::unique_ptr<TRBContext> first_enable_cmd;
  std::shared_ptr<AsyncOutcome> first_outcome;
  {
    auto release_hold = HoldCommands(doorbell);
    first_outcome = ScheduleAsync(xhci->UsbHciEnableEndpoint(dev.device_id, &first_desc, nullptr));
    EXPECT_FALSE(first_outcome->done);
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_FALSE(pending.is_empty());
    first_enable_cmd = pending.pop_front();
    ASSERT_TRUE(pending.is_empty());
    ASSERT_TRUE(first_enable_cmd->completer.has_value());
  }

  uint64_t old_token = 0;
  {
    fbl::AutoLock _(&state->transaction_lock());
    Endpoint* ep = state->TryGetEndpoint(ep_idx);
    ASSERT_NE(ep, nullptr);
    ASSERT_TRUE(ep->transfer_ring().active());
    old_token = ep->transfer_ring().token();
  }

  // Tear down the first ring and re-enable the endpoint with a replacement ring
  // while the first ConfigureEndpoint command is still pending.
  ASSERT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &first_desc, nullptr, false));
  usb_endpoint_descriptor_t replacement_desc = first_desc;
  replacement_desc.w_max_packet_size = htole16(64);
  ASSERT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &replacement_desc, nullptr, true));

  uint64_t new_token = 0;
  {
    fbl::AutoLock _(&state->transaction_lock());
    Endpoint* ep = state->TryGetEndpoint(ep_idx);
    ASSERT_NE(ep, nullptr);
    ASSERT_TRUE(ep->transfer_ring().active());
    new_token = ep->transfer_ring().token();
  }
  EXPECT_NE(new_token, old_token);

  auto replacement_req = QueueTrackedRequest(dev.device_id, kBulkOutEp, xhci);
  ASSERT_FALSE(replacement_req->done.signaled());

  // Failing the stale first enable must not roll back InputContext, cancel the
  // replacement ring's request, or deinit the replacement transfer ring.
  first_enable_cmd->completer->complete_ok(&doorbell->error_event);
  xhci->RunUntilIdle();

  EXPECT_TRUE(first_outcome->done);
  EXPECT_STATUS(first_outcome->status, ZX_ERR_IO);
  EXPECT_FALSE(replacement_req->done.signaled());
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const SlotContext slot_ctx = ReadSlotContext(input_context, xhci->slot_size_bytes());
    const EndpointContext ep_ctx =
        ReadEndpointContext(input_context, xhci->slot_size_bytes(), ep_ctx_idx);
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), static_cast<uint32_t>(ep_ctx_idx + 1));
    EXPECT_EQ(ep_ctx.MAX_PACKET_SIZE(), 64u);
    Endpoint* ep = state->TryGetEndpoint(ep_idx);
    ASSERT_NE(ep, nullptr);
    EXPECT_TRUE(ep->transfer_ring().active());
    EXPECT_EQ(ep->transfer_ring().token(), new_token);
  }

  // Cleanly disable the replacement endpoint so its queued request completes.
  ASSERT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &replacement_desc, nullptr, false));
  EXPECT_TRUE(replacement_req->done.signaled());
  EXPECT_STATUS(replacement_req->status.load(std::memory_order_acquire), ZX_ERR_CANCELED);
}

TEST_F(XhciMmioHarness, EnableEndpointFailureRecomputesContextEntriesFromActiveRings) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  constexpr uint8_t kLowEp = 0x02;
  constexpr uint8_t kHighEp = 0x04;
  const uint8_t high_ctx_idx = XhciEndpointIndex(kHighEp);
  usb_endpoint_descriptor_t low_desc = {};
  low_desc.b_length = sizeof(low_desc);
  low_desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  low_desc.b_endpoint_address = kLowEp;
  low_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  low_desc.w_max_packet_size = htole16(512);
  usb_endpoint_descriptor_t high_desc = low_desc;
  high_desc.b_endpoint_address = kHighEp;

  CommandCompletionEvent bandwidth_error;
  bandwidth_error.set_CompletionCode(CommandCompletionEvent::BandwidthError);

  // 1. Downward clobber: low EP starts with CONTEXT_ENTRIES == 1, high EP is
  // enabled while low EP is in flight, then low EP fails. Rollback must keep
  // CONTEXT_ENTRIES at high_ctx_idx + 1 rather than restoring stale 1.
  std::unique_ptr<TRBContext> low_cmd;
  std::shared_ptr<AsyncOutcome> low_outcome;
  {
    auto release_hold = HoldCommands(doorbell);
    low_outcome = ScheduleAsync(xhci->UsbHciEnableEndpoint(dev.device_id, &low_desc, nullptr));
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_FALSE(pending.is_empty());
    low_cmd = pending.pop_front();
    ASSERT_TRUE(pending.is_empty());
    ASSERT_TRUE(low_cmd->completer.has_value());
    EXPECT_FALSE(low_outcome->done);
  }
  ASSERT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &high_desc, nullptr, true));
  low_cmd->completer->complete_ok(&bandwidth_error);
  xhci->RunUntilIdle();
  EXPECT_TRUE(low_outcome->done);
  EXPECT_STATUS(low_outcome->status, ZX_ERR_NO_RESOURCES);
  {
    fbl::AutoLock _(&state->transaction_lock());
    const SlotContext slot_ctx =
        ReadSlotContext(*state->GetInputContext(), xhci->slot_size_bytes());
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), static_cast<uint32_t>(high_ctx_idx + 1));
  }

  // 2. Upward resurrection (non-FIFO completion/continuation): high EP is
  // active (CONTEXT_ENTRIES == high + 1), low EP starts enabling, and high EP's
  // disable completes (calling Deinit()) before low EP's rollback runs.
  // Rollback must lower CONTEXT_ENTRIES to 1 rather than restoring stale
  // high_ctx_idx + 1. (In FIFO order, while high EP's disable is still in
  // flight, its ring remains active() so rollback still counts it.)
  {
    auto release_hold = HoldCommands(doorbell);
    low_outcome = ScheduleAsync(xhci->UsbHciEnableEndpoint(dev.device_id, &low_desc, nullptr));
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_FALSE(pending.is_empty());
    low_cmd = pending.pop_front();
    ASSERT_TRUE(pending.is_empty());
    ASSERT_TRUE(low_cmd->completer.has_value());
    EXPECT_FALSE(low_outcome->done);
  }
  ASSERT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &high_desc, nullptr, false));
  low_cmd->completer->complete_ok(&bandwidth_error);
  xhci->RunUntilIdle();
  EXPECT_TRUE(low_outcome->done);
  EXPECT_STATUS(low_outcome->status, ZX_ERR_NO_RESOURCES);
  {
    fbl::AutoLock _(&state->transaction_lock());
    const SlotContext slot_ctx =
        ReadSlotContext(*state->GetInputContext(), xhci->slot_size_bytes());
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), 1u);
  }
}

TEST_F(XhciMmioHarness, EnableAlreadyActiveEndpointReturnsAlreadyBoundWithoutShutdown) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_FULL);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());

  // Wire EventRing::hci_ so a leaked ZX_ERR_BAD_STATE triggers fatal Shutdown()
  // in EventRing::ScheduleTask() just as in production.
  UsbXhci* prev_hci = EventRingTestPeer::SetHci(xhci->interrupter(0).ring(), xhci);
  auto restore_event_ring_hci = fit::defer(
      [xhci, prev_hci] { EventRingTestPeer::SetHci(xhci->interrupter(0).ring(), prev_hci); });

  usb_endpoint_descriptor_t int_ep = {};
  int_ep.b_length = sizeof(usb_endpoint_descriptor_t);
  int_ep.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  int_ep.b_endpoint_address = 0x81;
  int_ep.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt);
  int_ep.w_max_packet_size = htole16(64);
  int_ep.b_interval = 5;

  ASSERT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &int_ep, nullptr, true));
  ASSERT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 1u);

  // Re-enabling an already-active endpoint must return ZX_ERR_ALREADY_BOUND
  // before allocating a command context, without issuing ConfigureEndpoint,
  // mutating InputContext, or shutting down.
  xhci->GetCommandRing()->SetFailAllocateContextForTesting(true);
  auto clear_alloc_fail =
      fit::defer([xhci] { xhci->GetCommandRing()->SetFailAllocateContextForTesting(false); });
  usb_endpoint_descriptor_t dup_ep = int_ep;
  dup_ep.w_max_packet_size = htole16(8);
  EXPECT_STATUS(xhci->UsbHciEnableEndpoint(dev.device_id, &dup_ep, nullptr, true),
                ZX_ERR_ALREADY_BOUND);
  clear_alloc_fail.call();
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 1u);
  EXPECT_TRUE(xhci->Running());
  driver_test().runtime().RunUntilIdle();
  EXPECT_TRUE(HasXhciChildNode());

  auto state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);
  const size_t slot_size = xhci->slot_size_bytes();
  const uint8_t ep_index = XhciEndpointIndex(int_ep.b_endpoint_address);
  {
    fbl::AutoLock l(&state->transaction_lock());
    Endpoint* ep = state->TryGetEndpoint(ep_index - 1);
    ASSERT_NE(ep, nullptr);
    EXPECT_TRUE(ep->transfer_ring().active());
    const EndpointContext ep_ctx =
        ReadEndpointContext(*state->GetInputContext(), slot_size, ep_index);
    EXPECT_EQ(ep_ctx.MAX_PACKET_SIZE(), 64u);
  }

  // Disabling and re-enabling still works after the rejected duplicate enable.
  EXPECT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &int_ep, nullptr, false));
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 2u);
  ASSERT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &int_ep, nullptr, true));
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 3u);
  EXPECT_TRUE(xhci->Running());

  // Verify the locked availability guard beats ZX_ERR_ALREADY_BOUND on an
  // active endpoint via the 3-argument overload (no outer running_ check).
  auto assert_active_untouched = [&] {
    EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 3u);
    fbl::AutoLock _(&state->transaction_lock());
    Endpoint* ep = state->TryGetEndpoint(ep_index - 1);
    ASSERT_NE(ep, nullptr);
    EXPECT_TRUE(ep->transfer_ring().active());
    const EndpointContext ep_ctx =
        ReadEndpointContext(*state->GetInputContext(), slot_size, ep_index);
    EXPECT_EQ(ep_ctx.MAX_PACKET_SIZE(), 64u);
  };
  {
    SCOPED_TRACE("stopping (!running_) + active");
    xhci->SetRunningForTesting(false);
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    auto outcome = ScheduleAsync(xhci->UsbHciEnableEndpoint(dev.device_id, &dup_ep, nullptr));
    EXPECT_TRUE(outcome->done);
    EXPECT_STATUS(outcome->status, ZX_ERR_IO_NOT_PRESENT);
    assert_active_untouched();
  }
  {
    SCOPED_TRACE("halted (!USBCMD.ENABLE) + active");
    SetControllerEnabled(false);
    auto restore_enable = fit::defer([this] { SetControllerEnabled(true); });
    auto outcome = ScheduleAsync(xhci->UsbHciEnableEndpoint(dev.device_id, &dup_ep, nullptr));
    EXPECT_TRUE(outcome->done);
    EXPECT_STATUS(outcome->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_TRUE(xhci->Running());
    assert_active_untouched();
  }
  {
    SCOPED_TRACE("disconnecting + active");
    {
      fbl::AutoLock _(&state->transaction_lock());
      state->Disconnect();
    }
    auto outcome = ScheduleAsync(xhci->UsbHciEnableEndpoint(dev.device_id, &dup_ep, nullptr));
    EXPECT_TRUE(outcome->done);
    EXPECT_STATUS(outcome->status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_TRUE(xhci->Running());
    assert_active_untouched();
  }
}

TEST_F(XhciMmioHarness, EnableEndpointWhileConfigureInFlightReturnsAlreadyBound) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_FULL);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());

  UsbXhci* prev_hci = EventRingTestPeer::SetHci(xhci->interrupter(0).ring(), xhci);
  auto restore_event_ring_hci = fit::defer(
      [xhci, prev_hci] { EventRingTestPeer::SetHci(xhci->interrupter(0).ring(), prev_hci); });

  usb_endpoint_descriptor_t int_ep = {};
  int_ep.b_length = sizeof(usb_endpoint_descriptor_t);
  int_ep.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  int_ep.b_endpoint_address = 0x81;
  int_ep.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt);
  int_ep.w_max_packet_size = htole16(64);
  int_ep.b_interval = 5;

  std::unique_ptr<TRBContext> first_cmd;
  std::shared_ptr<AsyncOutcome> first_outcome;
  {
    auto release_hold = HoldCommands(doorbell);
    first_outcome = ScheduleAsync(xhci->UsbHciEnableEndpoint(dev.device_id, &int_ep, nullptr));
    EXPECT_FALSE(first_outcome->done);
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_FALSE(pending.is_empty());
    first_cmd = pending.pop_front();
    ASSERT_TRUE(pending.is_empty());
    ASSERT_TRUE(first_cmd->completer.has_value());
  }

  // While the first ConfigureEndpoint is in flight, a concurrent enable on the
  // same endpoint must return ZX_ERR_ALREADY_BOUND without submitting another
  // command or shutting down.
  EXPECT_STATUS(xhci->UsbHciEnableEndpoint(dev.device_id, &int_ep, nullptr, true),
                ZX_ERR_ALREADY_BOUND);
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 0u);
  EXPECT_TRUE(xhci->Running());

  // If the first enable subsequently fails and rolls back, retrying succeeds.
  CommandCompletionEvent bandwidth_error;
  bandwidth_error.set_CompletionCode(CommandCompletionEvent::BandwidthError);
  first_cmd->completer->complete_ok(&bandwidth_error);
  xhci->RunUntilIdle();
  EXPECT_TRUE(first_outcome->done);
  EXPECT_STATUS(first_outcome->status, ZX_ERR_NO_RESOURCES);

  EXPECT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &int_ep, nullptr, true));
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 1u);
  EXPECT_TRUE(xhci->Running());
}

TEST_F(XhciMmioHarness, EnableEndpointWhileDisableInFlightReturnsAlreadyBound) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_FULL);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  auto state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  UsbXhci* prev_hci = EventRingTestPeer::SetHci(xhci->interrupter(0).ring(), xhci);
  auto restore_event_ring_hci = fit::defer(
      [xhci, prev_hci] { EventRingTestPeer::SetHci(xhci->interrupter(0).ring(), prev_hci); });

  usb_endpoint_descriptor_t int_ep = {};
  int_ep.b_length = sizeof(usb_endpoint_descriptor_t);
  int_ep.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  int_ep.b_endpoint_address = 0x81;
  int_ep.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt);
  int_ep.w_max_packet_size = htole16(64);
  int_ep.b_interval = 5;

  ASSERT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &int_ep, nullptr, true));
  ASSERT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 1u);

  // While a disable is in flight, the ring stays active until completion calls
  // Deinit(), so a concurrent enable returns ZX_ERR_ALREADY_BOUND without
  // modifying InputContext and succeeds once the disable completes.
  std::unique_ptr<TRBContext> disable_cmd;
  std::shared_ptr<AsyncOutcome> disable_outcome;
  {
    auto release_hold = HoldCommands(doorbell);
    disable_outcome =
        ScheduleAsync(xhci->UsbHciDisableEndpoint(dev.device_id, int_ep.b_endpoint_address));
    EXPECT_FALSE(disable_outcome->done);
    ASSERT_TRUE(doorbell->command_queued.signaled());
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    ASSERT_FALSE(pending.is_empty());
    disable_cmd = pending.pop_front();
    ASSERT_TRUE(pending.is_empty());
    ASSERT_TRUE(disable_cmd->completer.has_value());
  }
  const size_t slot_size = xhci->slot_size_bytes();
  const uint8_t ep_index = XhciEndpointIndex(int_ep.b_endpoint_address);
  const uint32_t expected_drop_flags = 1u << (ep_index + 1);
  auto assert_disable_input_context = [&] {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    const SlotContext slot_ctx = ReadSlotContext(input_context, slot_size);
    const EndpointContext ep_ctx = ReadEndpointContext(input_context, slot_size, ep_index);
    EXPECT_EQ(control.drop_flags, expected_drop_flags);
    EXPECT_EQ(control.add_flags, 1u);
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), 1u);
    EXPECT_EQ(ep_ctx.MAX_PACKET_SIZE(), 64u);
  };
  assert_disable_input_context();

  usb_endpoint_descriptor_t dup_ep = int_ep;
  dup_ep.w_max_packet_size = htole16(8);
  EXPECT_STATUS(xhci->UsbHciEnableEndpoint(dev.device_id, &dup_ep, nullptr, true),
                ZX_ERR_ALREADY_BOUND);
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 1u);
  EXPECT_TRUE(xhci->Running());
  assert_disable_input_context();

  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  disable_cmd->completer->complete_ok(&success_event);
  xhci->RunUntilIdle();
  EXPECT_TRUE(disable_outcome->done);
  EXPECT_OK(disable_outcome->status);

  EXPECT_OK(xhci->UsbHciEnableEndpoint(dev.device_id, &int_ep, nullptr, true));
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 2u);
  EXPECT_TRUE(xhci->Running());
}

TEST_F(XhciMmioHarness,
       EnableEndpointConcurrentShutdownAfterHaltedCheckMapsBadStateToIoNotPresent) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_FULL);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  auto state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  // Seed InputContext sentinels to verify InitEndpoint() failure leaves
  // InputContext untouched.
  {
    fbl::AutoLock _(&state->transaction_lock());
    WriteInputControlContext(*state->GetInputContext(), {.drop_flags = 0x55u, .add_flags = 0xaau});
  }

  struct RaceState {
    std::atomic<bool> armed{true};
    std::atomic<bool> run_shutdown{false};
    libsync::Completion start_shutdown;
    libsync::Completion shutdown_entered_halt_wait;
  };
  auto race = std::make_shared<RaceState>();

  constexpr auto kUsbSts = 8 * sizeof(uint32_t);
  constexpr uint8_t kCapLength = 0x1c;
  auto restore_usbsts = fit::defer([this] {
    driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
      env.fake_device().region()[kUsbSts].SetReadCallback([] {
        auto sts = USBSTS::Get(kCapLength).FromValue(0);
        sts.set_HCHalted(1);
        return sts.reg_value();
      });
    });
  });

  std::thread shutdown_thread([race, xhci] {
    race->start_shutdown.Wait();
    if (race->run_shutdown.load(std::memory_order_acquire)) {
      xhci->Shutdown(ZX_ERR_IO_NOT_PRESENT);
    }
  });
  auto join_shutdown = fit::defer([&] {
    race->start_shutdown.Signal();
    race->shutdown_entered_halt_wait.Signal();
    if (shutdown_thread.joinable()) {
      shutdown_thread.join();
    }
  });

  driver_test().RunInEnvironmentTypeContext([race, xhci](XhciTestEnvironment& env) {
    env.fake_device().region()[kUsbSts].SetReadCallback([race, xhci] {
      auto sts = USBSTS::Get(kCapLength).FromValue(0);
      if (race->armed.exchange(false, std::memory_order_acq_rel)) {
        // Trigger Shutdown() during IsHaltedOrStopping()'s USBSTS read, wait
        // for running_ to clear and WaitForControllerHalt() to start, then
        // return HCHalted=0 so execution proceeds to InitEndpoint().
        race->run_shutdown.store(true, std::memory_order_release);
        race->start_shutdown.Signal();
        race->shutdown_entered_halt_wait.Wait();
        sts.set_HCHalted(0);
        return sts.reg_value();
      }
      if (!xhci->Running()) {
        race->shutdown_entered_halt_wait.Signal();
      }
      sts.set_HCHalted(!xhci->Running() ? 1 : 0);
      return sts.reg_value();
    });
  });

  usb_endpoint_descriptor_t int_ep = {};
  int_ep.b_length = sizeof(usb_endpoint_descriptor_t);
  int_ep.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  int_ep.b_endpoint_address = 0x81;
  int_ep.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt);
  int_ep.w_max_packet_size = htole16(64);
  int_ep.b_interval = 5;

  EXPECT_STATUS(xhci->UsbHciEnableEndpoint(dev.device_id, &int_ep, nullptr, true),
                ZX_ERR_IO_NOT_PRESENT);
  join_shutdown.call();
  restore_usbsts.call();

  EXPECT_FALSE(race->armed.load(std::memory_order_acquire));
  EXPECT_FALSE(xhci->Running());
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 0u);
  {
    fbl::AutoLock l(&state->transaction_lock());
    const InputControlContext control = ReadInputControlContext(*state->GetInputContext());
    const SlotContext slot_ctx =
        ReadSlotContext(*state->GetInputContext(), xhci->slot_size_bytes());
    EXPECT_EQ(control.drop_flags, 0x55u);
    EXPECT_EQ(control.add_flags, 0xaau);
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), 1u);
    // InitEndpoint() emplaces rings_[idx] before Endpoint::Init() sees
    // !Running(), proving execution reached InitEndpoint().
    Endpoint* ep = state->TryGetEndpoint(XhciEndpointIndex(int_ep.b_endpoint_address) - 1);
    ASSERT_NE(ep, nullptr);
    EXPECT_FALSE(ep->transfer_ring().active());
  }
}

TEST_F(XhciMmioHarness, EnableEndpointPropagatesInitEndpointErrorsWhileRunning) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_FULL);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  auto state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  UsbXhci* prev_hci = EventRingTestPeer::SetHci(xhci->interrupter(0).ring(), xhci);
  auto restore_event_ring_hci = fit::defer(
      [xhci, prev_hci] { EventRingTestPeer::SetHci(xhci->interrupter(0).ring(), prev_hci); });
  auto clear_init_fail =
      fit::defer([] { g_fail_transfer_ring_init_status.store(ZX_OK, std::memory_order_release); });

  {
    fbl::AutoLock _(&state->transaction_lock());
    WriteInputControlContext(*state->GetInputContext(), {.drop_flags = 0x55u, .add_flags = 0xaau});
  }

  usb_endpoint_descriptor_t int_ep = {};
  int_ep.b_length = sizeof(usb_endpoint_descriptor_t);
  int_ep.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  int_ep.b_endpoint_address = 0x81;
  int_ep.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt);
  int_ep.w_max_packet_size = htole16(64);
  int_ep.b_interval = 5;

  // 1. Non-BAD_STATE InitEndpoint() errors while Running() must propagate
  // unmodified without triggering Shutdown() or modifying InputContext.
  g_fail_transfer_ring_init_status.store(ZX_ERR_NO_MEMORY, std::memory_order_release);
  EXPECT_STATUS(xhci->UsbHciEnableEndpoint(dev.device_id, &int_ep, nullptr, true),
                ZX_ERR_NO_MEMORY);
  EXPECT_TRUE(xhci->Running());
  driver_test().runtime().RunUntilIdle();
  EXPECT_TRUE(HasXhciChildNode());
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 0u);
  {
    fbl::AutoLock _(&state->transaction_lock());
    const InputControlContext control = ReadInputControlContext(*state->GetInputContext());
    EXPECT_EQ(control.drop_flags, 0x55u);
    EXPECT_EQ(control.add_flags, 0xaau);
  }

  // 2. Unexpected ZX_ERR_BAD_STATE from InitEndpoint() while Running() must
  // still propagate to EventRing::ScheduleTask() as a fatal Shutdown() fault.
  g_fail_transfer_ring_init_status.store(ZX_ERR_BAD_STATE, std::memory_order_release);
  EXPECT_STATUS(xhci->UsbHciEnableEndpoint(dev.device_id, &int_ep, nullptr, true),
                ZX_ERR_BAD_STATE);
  clear_init_fail.call();
  EXPECT_FALSE(xhci->Running());
  EXPECT_TRUE(WaitUntil([this] { return !HasXhciChildNode(); }));
  EXPECT_EQ(doorbell->configure_endpoint_commands.load(std::memory_order_acquire), 0u);
}

TEST_F(XhciMmioHarness, InitializesInputControlContextForAddressDeviceAndSetMaxPacketSize) {
  UsbXhci* xhci = driver_test().driver();
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(0, 1)), ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(33, 1)), ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(255, 1)), ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(1, 1)), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(32, 1)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(0, 1, std::nullopt, false)),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(33, 1, std::nullopt, false)),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(255, 1, std::nullopt, false)),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(1, 1, std::nullopt, false)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(32, 1, std::nullopt, false)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(0, 64)),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(33, 64)),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(255, 64)),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(1, 64)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(32, 64)),
                ZX_ERR_IO_NOT_PRESENT);

  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  uint32_t cmd_count = 0;
  uint32_t last_cmd_type = 0;
  zx_paddr_t last_cmd_ptr = 0;
  uint32_t last_cmd_slot = 0;
  uint32_t last_cmd_bsr = 1;
  uint32_t last_cmd_control = 0;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      auto pending = xhci->GetCommandRing()->TakePendingTRBs();
      for (auto& cmd : pending) {
        ++cmd_count;
        if (cmd.trb) {
          last_cmd_type = Control::FromTRB(cmd.trb).Type();
          last_cmd_ptr = cmd.trb->ptr;
          last_cmd_control = cmd.trb->control;
          AddressDeviceStruct addr_cmd;
          static_cast<TRB&>(addr_cmd) = *cmd.trb;
          last_cmd_slot = addr_cmd.SlotID();
          if (last_cmd_type == Control::AddressDeviceCommand) {
            last_cmd_bsr = addr_cmd.BSR();
          }
        }
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(&success_event);
        }
      }
    }
  });

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_FULL);
  const uint8_t slot = static_cast<uint8_t>(dev.device_id + 1);
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  // Verify the !state->GetInputContext() guard on a registered slot that has not run 4-arg
  // AddressDeviceCommand yet.
  const uint8_t unaddressed_slot = static_cast<uint8_t>((slot % 32) + 1);
  const uint32_t unaddressed_device_id = static_cast<uint32_t>(unaddressed_slot - 1);
  xhci->SetDeviceInformation(unaddressed_slot, 2, std::nullopt);
  cmd_count = 0;
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(unaddressed_slot, 2)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(unaddressed_slot, 64)),
                ZX_ERR_IO_NOT_PRESENT);
  const usb_hub_descriptor_t unaddressed_hub_desc = {.b_nbr_ports = 4};
  EXPECT_STATUS(
      xhci->UsbHciConfigureHub(unaddressed_device_id, USB_SPEED_HIGH, &unaddressed_hub_desc, false),
      ZX_ERR_IO_NOT_PRESENT);
  const usb_endpoint_descriptor_t unaddressed_ep_desc = {
      .b_length = sizeof(usb_endpoint_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = 0x81,
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
  };
  EXPECT_STATUS(
      xhci->RunSynchronously(
          0, xhci->UsbHciEnableEndpoint(unaddressed_device_id, &unaddressed_ep_desc, nullptr)),
      ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(
      xhci->RunSynchronously(0, xhci->UsbHciDisableEndpoint(
                                    unaddressed_device_id, unaddressed_ep_desc.b_endpoint_address)),
      ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(cmd_count, 0u);

  zx_paddr_t expected_input_phys = 0;
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    expected_input_phys = input_context.phys()[0];
    // Verify InitializeSlotBuffer() set add_flags = 0x3 (Slot + EP0) with drop_flags = 0.
    const InputControlContext initial_control = ReadInputControlContext(input_context);
    EXPECT_EQ(initial_control.drop_flags, 0u);
    EXPECT_EQ(initial_control.add_flags, 0x3u);
    WriteInputControlContext(input_context, {.drop_flags = 0xdeadbeefu, .add_flags = 0xffffffffu});
    EndpointContext ep0_ctx = {};
    ep0_ctx.set_MAX_PACKET_SIZE(16);
    WriteEndpointContext(input_context, xhci->slot_size_bytes(), 0, ep0_ctx);
  }

  cmd_count = 0;
  last_cmd_type = 0;
  last_cmd_ptr = 0;
  last_cmd_slot = 0;
  last_cmd_bsr = 1;
  last_cmd_control = 0;
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1)));
  EXPECT_EQ(cmd_count, 1u);
  EXPECT_EQ(last_cmd_type, static_cast<uint32_t>(Control::AddressDeviceCommand));
  EXPECT_EQ(last_cmd_ptr, expected_input_phys);
  EXPECT_EQ(last_cmd_slot, slot);
  EXPECT_EQ(last_cmd_bsr, 0u);
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    EXPECT_EQ(control.drop_flags, 0u);
    EXPECT_EQ(control.add_flags, 0x3u);
    const EndpointContext ep0_ctx = ReadEndpointContext(input_context, xhci->slot_size_bytes(), 0);
    EXPECT_EQ(ep0_ctx.EP_TYPE(), EndpointContext::Control);
    EXPECT_EQ(ep0_ctx.MAX_PACKET_SIZE(), 16u);
    EXPECT_EQ(ep0_ctx.CErr(), 3u);
    EXPECT_EQ(ep0_ctx.AVG_TRB_LENGTH(), 8u);
    EXPECT_EQ(ep0_ctx.DCS(), 1u);
    EXPECT_EQ(ep0_ctx.dequeue_pointer_a, static_cast<uint32_t>(kPeekPtr) | 1u);
    EXPECT_EQ(ep0_ctx.dequeue_pointer_b,
              static_cast<uint32_t>(static_cast<uint64_t>(kPeekPtr) >> 32u));
    WriteInputControlContext(input_context, {.drop_flags = 0xfeedfaceu, .add_flags = 0xffffffffu});
  }

  cmd_count = 0;
  last_cmd_type = 0;
  last_cmd_ptr = 0;
  last_cmd_slot = 0;
  last_cmd_control = 0;
  ASSERT_OK(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(slot, 64)));
  EXPECT_EQ(cmd_count, 1u);
  EXPECT_EQ(last_cmd_type, static_cast<uint32_t>(Control::EvaluateContextCommand));
  EXPECT_EQ(last_cmd_ptr, expected_input_phys);
  EXPECT_EQ(last_cmd_slot, slot);
  EXPECT_EQ((last_cmd_control >> 9u) & 1u, 0u);
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    EXPECT_EQ(control.drop_flags, 0u);
    EXPECT_EQ(control.add_flags, 0x2u);
    const EndpointContext ep0_ctx = ReadEndpointContext(input_context, xhci->slot_size_bytes(), 0);
    EXPECT_EQ(ep0_ctx.MAX_PACKET_SIZE(), 64u);
    EXPECT_EQ(ep0_ctx.EP_TYPE(), EndpointContext::Control);
    EXPECT_EQ(ep0_ctx.DCS(), 1u);
    EXPECT_EQ(ep0_ctx.CErr(), 3u);
    EXPECT_EQ(ep0_ctx.AVG_TRB_LENGTH(), 8u);
    EXPECT_EQ(ep0_ctx.dequeue_pointer_a, static_cast<uint32_t>(kPeekPtr) | 1u);
    EXPECT_EQ(ep0_ctx.dequeue_pointer_b,
              static_cast<uint32_t>(static_cast<uint64_t>(kPeekPtr) >> 32u));
    // Verify the state->IsDisconnecting() guard when InputContext is still present.
    state->Disconnect();
  }

  cmd_count = 0;
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(slot, 64)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(cmd_count, 0u);
}

TEST_F(XhciMmioHarness, SetMaxPacketSizeCommandValidatesFullSpeedMps) {
  UsbXhci* xhci = driver_test().driver();
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  uint32_t cmd_count = 0;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      auto pending = xhci->GetCommandRing()->TakePendingTRBs();
      for (auto& cmd : pending) {
        ++cmd_count;
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(&success_event);
        }
      }
    }
  });

  auto clear_listener = fit::defer([this] { SetDoorbellListener([](uint8_t, uint8_t) {}); });
  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_FULL);
  const uint8_t slot = UsbXhci::DeviceIdToSlotId(static_cast<uint8_t>(dev.device_id));
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1)));
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    EndpointContext ep0_ctx = ReadEndpointContext(input_context, xhci->slot_size_bytes(), 0);
    ep0_ctx.set_MAX_PACKET_SIZE(16);
    WriteEndpointContext(input_context, xhci->slot_size_bytes(), 0, ep0_ctx);
    WriteInputControlContext(input_context, {.drop_flags = 0xfeedfaceu, .add_flags = 0xffffffffu});
  }

  cmd_count = 0;
  for (uint16_t mps = 0; mps <= 255; ++mps) {
    const uint8_t bad_mps = static_cast<uint8_t>(mps);
    if (bad_mps == 8 || bad_mps == 16 || bad_mps == 32 || bad_mps == 64) {
      continue;
    }
    SCOPED_TRACE(static_cast<int>(bad_mps));
    EXPECT_STATUS(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(slot, bad_mps)),
                  ZX_ERR_INVALID_ARGS);
  }
  EXPECT_EQ(cmd_count, 0u);
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    EXPECT_EQ(control.drop_flags, 0xfeedfaceu);
    EXPECT_EQ(control.add_flags, 0xffffffffu);
    const EndpointContext ep0_ctx = ReadEndpointContext(input_context, xhci->slot_size_bytes(), 0);
    EXPECT_EQ(ep0_ctx.MAX_PACKET_SIZE(), 16u);
  }

  constexpr uint8_t kValidMps[] = {8, 16, 32, 64};
  for (uint8_t valid_mps : kValidMps) {
    SCOPED_TRACE(static_cast<int>(valid_mps));
    cmd_count = 0;
    ASSERT_OK(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(slot, valid_mps)));
    EXPECT_EQ(cmd_count, 1u);
    fbl::AutoLock _(&state->transaction_lock());
    const EndpointContext ep0_ctx =
        ReadEndpointContext(*state->GetInputContext(), xhci->slot_size_bytes(), 0);
    EXPECT_EQ(ep0_ctx.MAX_PACKET_SIZE(), valid_mps);
  }
}

namespace {

class FailingPagedBufferFactory final : public dma_buffer::BufferFactory {
 public:
  explicit FailingPagedBufferFactory(std::unique_ptr<dma_buffer::BufferFactory> inner,
                                     size_t fail_on_paged_call = 0)
      : inner_(std::move(inner)), fail_on_paged_call_(fail_on_paged_call) {}

  zx_status_t CreateContiguous(const zx::bti& bti, size_t size, uint32_t alignment_log2,
                               dma_buffer::CacheOptions cache_options,
                               std::unique_ptr<dma_buffer::ContiguousBuffer>* out) const override {
    return inner_->CreateContiguous(bti, size, alignment_log2, cache_options, out);
  }

  zx_status_t CreatePaged(const zx::bti& bti, size_t size, dma_buffer::CacheOptions cache_options,
                          std::unique_ptr<dma_buffer::PagedBuffer>* out) const override {
    const size_t call = paged_calls_.fetch_add(1, std::memory_order_acq_rel) + 1;
    if (call == fail_on_paged_call_.load(std::memory_order_acquire)) {
      return ZX_ERR_NO_MEMORY;
    }
    zx_status_t status = inner_->CreatePaged(bti, size, cache_options, out);
    if (status == ZX_OK) {
      fit::closure cb;
      {
        fbl::AutoLock _(&lock_);
        if (call == on_paged_callback_call_ && on_paged_callback_) {
          cb = std::move(on_paged_callback_);
          on_paged_callback_call_ = 0;
        }
      }
      if (cb) {
        cb();
      }
    }
    return status;
  }

  void SetFailOnPagedCall(size_t fail_on_paged_call) {
    paged_calls_.store(0, std::memory_order_release);
    fail_on_paged_call_.store(fail_on_paged_call, std::memory_order_release);
  }

  void SetOnPagedCall(size_t call_index, fit::closure callback) {
    fbl::AutoLock _(&lock_);
    on_paged_callback_call_ = call_index;
    on_paged_callback_ = std::move(callback);
  }

  size_t paged_calls() const { return paged_calls_.load(std::memory_order_acquire); }

  void SetInner(std::unique_ptr<dma_buffer::BufferFactory> inner) { inner_ = std::move(inner); }
  std::unique_ptr<dma_buffer::BufferFactory> TakeInner() { return std::move(inner_); }

 private:
  std::unique_ptr<dma_buffer::BufferFactory> inner_;
  std::atomic<size_t> fail_on_paged_call_;
  mutable std::atomic<size_t> paged_calls_{0};
  mutable fbl::Mutex lock_;
  mutable size_t on_paged_callback_call_ __TA_GUARDED(lock_) = 0;
  mutable fit::closure on_paged_callback_ __TA_GUARDED(lock_);
};

class ScopedFailingBufferFactory {
 public:
  explicit ScopedFailingBufferFactory(UsbXhci* xhci, size_t fail_on_paged_call = 0) : xhci_(xhci) {
    auto factory =
        std::make_unique<FailingPagedBufferFactory>(/*inner=*/nullptr, fail_on_paged_call);
    factory_ = factory.get();
    factory_->SetInner(xhci_->SetBufferFactoryForTesting(std::move(factory)));
  }

  ~ScopedFailingBufferFactory() { xhci_->SetBufferFactoryForTesting(factory_->TakeInner()); }

  ScopedFailingBufferFactory(const ScopedFailingBufferFactory&) = delete;
  ScopedFailingBufferFactory& operator=(const ScopedFailingBufferFactory&) = delete;

  FailingPagedBufferFactory* operator->() const { return factory_; }

 private:
  UsbXhci* const xhci_;
  FailingPagedBufferFactory* factory_ = nullptr;
};

struct InputContextSentinel {
  uint32_t drop_flags = 0xfeedfaceu;
  uint32_t add_flags = 0xffffffffu;
  EndpointContext ep0 = [] {
    EndpointContext ctx{};
    ctx.a = 0x13572468u;
    ctx.set_MAX_PACKET_SIZE(16);
    ctx.set_MaxBurstSize(0x5au);
    ctx.set_EP_TYPE(EndpointContext::BulkIn);
    ctx.set_CErr(1);
    ctx.dequeue_pointer_a = 0xabcdef10u;
    ctx.dequeue_pointer_b = 0x89abcdefu;
    ctx.c = 0x2468ace0u;
    return ctx;
  }();
};

void SeedInputContextSentinel(UsbXhci* xhci, const fbl::RefPtr<DeviceState>& state) {
  const InputContextSentinel sentinel;
  fbl::AutoLock _(&state->transaction_lock());
  const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
  WriteInputControlContext(input_context,
                           {.drop_flags = sentinel.drop_flags, .add_flags = sentinel.add_flags});
  WriteEndpointContext(input_context, xhci->slot_size_bytes(), 0, sentinel.ep0);
}

// 64-byte-aligned Device Context address that no live context uses.
constexpr uint64_t kStaleDcbaaEntry = 0xabcd1000;

void AssertUnaddressedSlotUnchanged(UsbXhci* xhci, const uint64_t* dcbaa, uint8_t unaddressed_slot,
                                    uint8_t unaddressed_port,
                                    const fbl::RefPtr<DeviceState>& unaddressed_state) {
  EXPECT_EQ(dcbaa[unaddressed_slot], 0u);
  {
    fbl::AutoLock _(&unaddressed_state->transaction_lock());
    EXPECT_EQ(unaddressed_state->GetInterrupterTarget(), 0u);
    EXPECT_FALSE(unaddressed_state->GetEndpoint().transfer_ring().active());
    EXPECT_EQ(unaddressed_state->GetInputContext(), nullptr);
    EXPECT_EQ(unaddressed_state->GetDeviceContext(), nullptr);
  }
  {
    fbl::AutoLock _(&xhci->port_state_mutex());
    EXPECT_EQ(xhci->GetPortState(unaddressed_port).slot_id, 0u);
  }
}

void AssertRootSlotAddressed(UsbXhci* xhci, const uint64_t* dcbaa, uint8_t slot, uint8_t port,
                             const fbl::RefPtr<DeviceState>& state,
                             const std::atomic<uint32_t>& cmd_count, uint32_t expected_cmds = 1u) {
  EXPECT_EQ(cmd_count.load(std::memory_order_acquire), expected_cmds);
  EXPECT_NE(dcbaa[slot], 0u);
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_TRUE(state->GetEndpoint().transfer_ring().active());
    EXPECT_NE(state->GetInputContext(), nullptr);
    EXPECT_NE(state->GetDeviceContext(), nullptr);
  }
  {
    fbl::AutoLock _(&xhci->port_state_mutex());
    EXPECT_EQ(xhci->GetPortState(port).slot_id, slot);
  }
}

void AssertRejectedCommandsPreserveState(UsbXhci* xhci, const uint64_t* dcbaa,
                                         uint8_t addressed_slot,
                                         const fbl::RefPtr<DeviceState>& addressed_state,
                                         uint8_t unaddressed_slot, uint8_t unaddressed_port,
                                         const fbl::RefPtr<DeviceState>& unaddressed_state,
                                         zx_status_t expected_status,
                                         const std::atomic<uint32_t>& cmd_count) {
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(addressed_slot, 1)),
                expected_status);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(addressed_slot, 64)),
                expected_status);
  EXPECT_STATUS(
      xhci->RunSynchronously(
          0, xhci->AddressDeviceCommand(unaddressed_slot, unaddressed_port, std::nullopt, false)),
      expected_status);
  EXPECT_EQ(cmd_count.load(std::memory_order_acquire), 0u);
  EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  {
    const InputContextSentinel expected;
    fbl::AutoLock _(&addressed_state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *addressed_state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    const EndpointContext ep0 = ReadEndpointContext(input_context, xhci->slot_size_bytes(), 0);
    EXPECT_EQ(control.drop_flags, expected.drop_flags);
    EXPECT_EQ(control.add_flags, expected.add_flags);
    EXPECT_EQ(ep0.a, expected.ep0.a);
    EXPECT_EQ(ep0.b, expected.ep0.b);
    EXPECT_EQ(ep0.dequeue_pointer_a, expected.ep0.dequeue_pointer_a);
    EXPECT_EQ(ep0.dequeue_pointer_b, expected.ep0.dequeue_pointer_b);
    EXPECT_EQ(ep0.c, expected.ep0.c);
  }
  AssertUnaddressedSlotUnchanged(xhci, dcbaa, unaddressed_slot, unaddressed_port,
                                 unaddressed_state);
}

}  // namespace

TEST_F(XhciMmioHarness, AddressDeviceAndSetMaxPacketSizeHoldTransactionLockAcrossSubmit) {
  UsbXhci* xhci = driver_test().driver();
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_FULL);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  const uint8_t slot = UsbXhci::DeviceIdToSlotId(static_cast<uint8_t>(dev.device_id));
  fbl::RefPtr<DeviceState> addressed_state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(addressed_state);
  // Drain the AddressDeviceCommand queued by ConnectDevice before probing.
  for (auto& cmd : xhci->GetCommandRing()->TakePendingTRBs()) {
    if (cmd.completer.has_value()) {
      cmd.completer->complete_ok(&success_event);
    }
  }

  fbl::RefPtr<DeviceState> observed_state = addressed_state;
  uint32_t cmd_count = 0;
  uint32_t last_cmd_type = 0;
  int trylock_result = thrd_error;

  auto clear_listener = fit::defer([this] { SetDoorbellListener([](uint8_t, uint8_t) {}); });
  SetDoorbellListener([&](uint8_t doorbell, uint8_t /*target*/) {
    if (doorbell != 0) {
      return;
    }
    // Probe transaction_lock() from another thread while TrySubmitCommand()
    // rings doorbell 0; C11 mtx_trylock lacks a __TA_TRY_ACQUIRE annotation.
    std::thread probe([state = observed_state, &trylock_result] __TA_NO_THREAD_SAFETY_ANALYSIS {
      trylock_result = mtx_trylock(state->transaction_lock().GetInternal());
      if (trylock_result == thrd_success) {
        mtx_unlock(state->transaction_lock().GetInternal());
      }
    });
    probe.join();
    for (auto& cmd : xhci->GetCommandRing()->TakePendingTRBs()) {
      ++cmd_count;
      if (cmd.trb) {
        last_cmd_type = Control::FromTRB(cmd.trb).Type();
      }
      if (cmd.completer.has_value()) {
        cmd.completer->complete_ok(&success_event);
      }
    }
  });

  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1)));
  EXPECT_EQ(cmd_count, 1u);
  EXPECT_EQ(last_cmd_type, static_cast<uint32_t>(Control::AddressDeviceCommand));
  EXPECT_EQ(trylock_result, thrd_busy);

  cmd_count = 0;
  last_cmd_type = 0;
  trylock_result = thrd_error;
  ASSERT_OK(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(slot, 64)));
  EXPECT_EQ(cmd_count, 1u);
  EXPECT_EQ(last_cmd_type, static_cast<uint32_t>(Control::EvaluateContextCommand));
  EXPECT_EQ(trylock_result, thrd_busy);

  const uint8_t unaddressed_slot = AllocateSlot();
  xhci->SetDeviceInformation(unaddressed_slot, 2, std::nullopt);
  fbl::RefPtr<DeviceState> unaddressed_state =
      xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(unaddressed_slot));
  ASSERT_TRUE(unaddressed_state);
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);

  observed_state = unaddressed_state;
  cmd_count = 0;
  last_cmd_type = 0;
  trylock_result = thrd_error;
  ASSERT_OK(xhci->RunSynchronously(
      0, xhci->AddressDeviceCommand(unaddressed_slot, 2, std::nullopt, false)));
  EXPECT_EQ(cmd_count, 1u);
  EXPECT_EQ(last_cmd_type, static_cast<uint32_t>(Control::AddressDeviceCommand));
  EXPECT_EQ(trylock_result, thrd_busy);
  EXPECT_NE(dcbaa[unaddressed_slot], 0u);
  {
    fbl::AutoLock _(&xhci->port_state_mutex());
    EXPECT_EQ(xhci->GetPortState(2).slot_id, unaddressed_slot);
  }
}

TEST_F(XhciMmioHarness, CommandSubmissionRejectsHaltedOrStoppingController) {
  UsbXhci* xhci = driver_test().driver();
  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_FULL);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  const uint8_t slot = UsbXhci::DeviceIdToSlotId(static_cast<uint8_t>(dev.device_id));
  fbl::RefPtr<DeviceState> addressed_state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(addressed_state);
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  for (auto& cmd : xhci->GetCommandRing()->TakePendingTRBs()) {
    if (cmd.completer.has_value()) {
      cmd.completer->complete_ok(&success_event);
    }
  }
  SeedInputContextSentinel(xhci, addressed_state);

  const uint8_t unaddressed_slot = AllocateSlot();
  xhci->SetDeviceInformation(unaddressed_slot, 2, std::nullopt);
  fbl::RefPtr<DeviceState> unaddressed_state =
      xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(unaddressed_slot));
  ASSERT_TRUE(unaddressed_state);
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);

  std::atomic<uint32_t> cmd_count{0};
  auto clear_listener = InstallCommandDoorbellAutoCompleter(cmd_count);

  // Fail AllocateContext() and CreatePaged() to verify halted/stopping and
  // disconnecting rejection returns ZX_ERR_IO_NOT_PRESENT before allocations.
  xhci->GetCommandRing()->SetFailAllocateContextForTesting(true);
  auto restore_alloc =
      fit::defer([xhci] { xhci->GetCommandRing()->SetFailAllocateContextForTesting(false); });
  ScopedFailingBufferFactory failing_factory(xhci, /*fail_on_paged_call=*/1);

  {
    SCOPED_TRACE("stopping (!running_)");
    cmd_count.store(0, std::memory_order_release);
    failing_factory->SetFailOnPagedCall(1);
    xhci->SetRunningForTesting(false);
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    AssertRejectedCommandsPreserveState(xhci, dcbaa, slot, addressed_state, unaddressed_slot, 2,
                                        unaddressed_state, ZX_ERR_IO_NOT_PRESENT, cmd_count);
    EXPECT_EQ(failing_factory->paged_calls(), 0u);
  }

  // Hold HCHalted == 0 across the !USBCMD.ENABLE check so TearDown() still sees
  // HCHalted == 1 once halt_ctrl goes out of scope.
  auto halt_ctrl = InstallHaltStatusControl();
  {
    SCOPED_TRACE("halted/stopping (running_ && !USBCMD.ENABLE && !HCHalted)");
    cmd_count.store(0, std::memory_order_release);
    failing_factory->SetFailOnPagedCall(1);
    const uint8_t cap_length = xhci->CapLength();
    driver_test().RunInEnvironmentTypeContext([cap_length](XhciTestEnvironment& env) {
      fdf::MmioBuffer mmio = env.fake_device().mmio();
      USBCMD::Get(cap_length).ReadFrom(&mmio).set_ENABLE(0).WriteTo(&mmio);
    });
    auto restore_enable = fit::defer([this, cap_length] {
      driver_test().RunInEnvironmentTypeContext([cap_length](XhciTestEnvironment& env) {
        fdf::MmioBuffer mmio = env.fake_device().mmio();
        USBCMD::Get(cap_length).ReadFrom(&mmio).set_ENABLE(1).WriteTo(&mmio);
      });
    });
    ASSERT_TRUE(xhci->Running());
    ASSERT_FALSE(xhci->IsControllerHalted());
    ASSERT_TRUE(xhci->IsHaltedOrStopping());
    AssertRejectedCommandsPreserveState(xhci, dcbaa, slot, addressed_state, unaddressed_slot, 2,
                                        unaddressed_state, ZX_ERR_IO_NOT_PRESENT, cmd_count);
    EXPECT_EQ(failing_factory->paged_calls(), 0u);
  }

  {
    fbl::AutoLock _(&unaddressed_state->transaction_lock());
    unaddressed_state->Disconnect();
  }
  cmd_count.store(0, std::memory_order_release);
  failing_factory->SetFailOnPagedCall(1);
  EXPECT_STATUS(xhci->RunSynchronously(
                    0, xhci->AddressDeviceCommand(unaddressed_slot, 2, std::nullopt, false)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(cmd_count.load(std::memory_order_acquire), 0u);
  EXPECT_EQ(failing_factory->paged_calls(), 0u);
  EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  AssertUnaddressedSlotUnchanged(xhci, dcbaa, unaddressed_slot, 2, unaddressed_state);
}

TEST_F(XhciMmioHarness, CommandAllocationAndBufferFailureRollBackCleanly) {
  UsbXhci* xhci = driver_test().driver();
  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_FULL);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  const uint8_t slot = UsbXhci::DeviceIdToSlotId(static_cast<uint8_t>(dev.device_id));
  fbl::RefPtr<DeviceState> addressed_state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(addressed_state);
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  for (auto& cmd : xhci->GetCommandRing()->TakePendingTRBs()) {
    if (cmd.completer.has_value()) {
      cmd.completer->complete_ok(&success_event);
    }
  }
  SeedInputContextSentinel(xhci, addressed_state);

  const uint8_t unaddressed_slot = AllocateSlot();
  xhci->SetDeviceInformation(unaddressed_slot, 2, std::nullopt);
  fbl::RefPtr<DeviceState> unaddressed_state =
      xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(unaddressed_slot));
  ASSERT_TRUE(unaddressed_state);
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);

  std::atomic<uint32_t> cmd_count{0};
  auto clear_listener = InstallCommandDoorbellAutoCompleter(cmd_count);
  ScopedFailingBufferFactory failing_factory(xhci, /*fail_on_paged_call=*/0);

  {
    SCOPED_TRACE("AllocateContext OOM");
    cmd_count.store(0, std::memory_order_release);
    xhci->GetCommandRing()->SetFailAllocateContextForTesting(true);
    auto restore_alloc =
        fit::defer([xhci] { xhci->GetCommandRing()->SetFailAllocateContextForTesting(false); });
    // Exercises SubmitCommand()'s null trb_context guard via
    // EnableSlotCommand().
    EXPECT_STATUS(xhci->RunSynchronously(0, xhci->EnableSlotCommand()), ZX_ERR_NO_MEMORY);
    AssertRejectedCommandsPreserveState(xhci, dcbaa, slot, addressed_state, unaddressed_slot, 2,
                                        unaddressed_state, ZX_ERR_NO_MEMORY, cmd_count);
    // Verify AllocateContext() fails before InitializeSlotBuffer() or
    // InitializeOutputContextBuffer().
    EXPECT_EQ(failing_factory->paged_calls(), 0u);
  }

  for (const size_t fail_call : {size_t{1}, size_t{2}}) {
    SCOPED_TRACE(fail_call == 1 ? "InitializeSlotBuffer OOM"
                                : "InitializeOutputContextBuffer OOM after tr_.Init() unwinds tr_");
    cmd_count.store(0, std::memory_order_release);
    failing_factory->SetFailOnPagedCall(fail_call);
    EXPECT_STATUS(xhci->RunSynchronously(
                      0, xhci->AddressDeviceCommand(unaddressed_slot, 2, std::nullopt, false)),
                  ZX_ERR_NO_MEMORY);
    EXPECT_EQ(cmd_count.load(std::memory_order_acquire), 0u);
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
    AssertUnaddressedSlotUnchanged(xhci, dcbaa, unaddressed_slot, 2, unaddressed_state);
  }

  // Restoring allocation succeeds because deinit_tr tore down tr_ on error.
  failing_factory->SetFailOnPagedCall(0);
  ASSERT_OK(xhci->RunSynchronously(
      0, xhci->AddressDeviceCommand(unaddressed_slot, 2, std::nullopt, false)));
  AssertRootSlotAddressed(xhci, dcbaa, unaddressed_slot, 2, unaddressed_state, cmd_count);
}

TEST_F(XhciMultiInterrupterMmioHarness,
       AddressDeviceCommandDefersInterrupterTargetAndSetsHubTarget) {
  UsbXhci* xhci = driver_test().driver();
  ASSERT_EQ(xhci->irq_count(), 2u);

  FakeUsbDevice hub = ConnectDevice(1, USB_SPEED_HIGH);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  fbl::RefPtr<DeviceState> hub_state = xhci->GetDeviceState(hub.device_id);
  ASSERT_TRUE(hub_state);
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  for (auto& cmd : xhci->GetCommandRing()->TakePendingTRBs()) {
    if (cmd.completer.has_value()) {
      cmd.completer->complete_ok(&success_event);
    }
  }

  const uint8_t child_slot = AllocateSlot();
  HubInfo hub_info;
  hub_info.hub_state = hub_state;
  hub_info.speed = USB_SPEED_HIGH;
  hub_info.hub_speed = USB_SPEED_HIGH;
  hub_info.route_string = 0x1;
  hub_info.rh_port = 1;
  xhci->SetDeviceInformation(child_slot, 1, hub_info);
  fbl::RefPtr<DeviceState> child_state =
      xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(child_slot));
  ASSERT_TRUE(child_state);
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);

  std::optional<fdf::MmioBuffer> mmio;
  driver_test().RunInEnvironmentTypeContext(
      [&mmio](XhciTestEnvironment& env) { mmio.emplace(env.fake_device().mmio()); });
  auto reset_child = fit::defer([&child_state] { child_state->ResetHci(); });

  std::atomic<uint32_t> cmd_count{0};
  auto clear_listener = InstallCommandDoorbellAutoCompleter(cmd_count);

  ScopedFailingBufferFactory failing_factory(xhci, /*fail_on_paged_call=*/2);

  constexpr uint16_t kInterrupterTarget = 1;
  {
    SCOPED_TRACE("InitializeOutputContextBuffer OOM");
    EXPECT_STATUS(
        xhci->RunSynchronously(0, child_state->AddressDeviceCommand(
                                      xhci, child_slot, 1, hub_info, kInterrupterTarget,
                                      xhci->GetCommandRing(), &mmio.value(), /*bsr=*/false)),
        ZX_ERR_NO_MEMORY);
    EXPECT_EQ(cmd_count.load(std::memory_order_acquire), 0u);
    EXPECT_EQ(dcbaa[child_slot], 0u);
    {
      fbl::AutoLock _(&child_state->transaction_lock());
      EXPECT_EQ(child_state->GetInterrupterTarget(), 0u);
      EXPECT_FALSE(child_state->GetEndpoint().transfer_ring().active());
      EXPECT_EQ(child_state->GetInputContext(), nullptr);
      EXPECT_EQ(child_state->GetDeviceContext(), nullptr);
    }
    {
      fbl::AutoLock _(&xhci->port_state_mutex());
      EXPECT_EQ(xhci->GetPortState(1).slot_id, hub_state->GetSlot());
    }
  }

  failing_factory->SetFailOnPagedCall(0);
  {
    SCOPED_TRACE("TrySubmitCommand AddTRB failure keeps interrupter_target_ deferred");
    auto clear_add_trb_failure = fit::defer([] {
      g_fail_add_trb_ring.store(nullptr, std::memory_order_release);
      g_fail_add_trb_status.store(ZX_ERR_NO_MEMORY, std::memory_order_release);
    });
    g_fail_add_trb_status.store(ZX_ERR_NO_MEMORY, std::memory_order_release);
    g_fail_add_trb_ring.store(xhci->GetCommandRing(), std::memory_order_release);
    // Rollback must clear the published entry, not restore this stale value.
    dcbaa[child_slot] = kStaleDcbaaEntry;
    EXPECT_STATUS(
        xhci->RunSynchronously(0, child_state->AddressDeviceCommand(
                                      xhci, child_slot, 1, hub_info, kInterrupterTarget,
                                      xhci->GetCommandRing(), &mmio.value(), /*bsr=*/false)),
        ZX_ERR_NO_MEMORY);
    EXPECT_EQ(cmd_count.load(std::memory_order_acquire), 0u);
    EXPECT_EQ(dcbaa[child_slot], 0u);
    {
      fbl::AutoLock _(&child_state->transaction_lock());
      EXPECT_EQ(child_state->GetInterrupterTarget(), 0u);
      EXPECT_FALSE(child_state->GetEndpoint().transfer_ring().active());
      EXPECT_EQ(child_state->GetInputContext(), nullptr);
      EXPECT_EQ(child_state->GetDeviceContext(), nullptr);
    }
    {
      fbl::AutoLock _(&xhci->port_state_mutex());
      EXPECT_EQ(xhci->GetPortState(1).slot_id, hub_state->GetSlot());
    }
  }

  cmd_count.store(0, std::memory_order_release);
  ASSERT_OK(xhci->RunSynchronously(
      0, child_state->AddressDeviceCommand(xhci, child_slot, 1, hub_info, kInterrupterTarget,
                                           xhci->GetCommandRing(), &mmio.value(), /*bsr=*/false)));
  EXPECT_EQ(cmd_count.load(std::memory_order_acquire), 1u);
  EXPECT_NE(dcbaa[child_slot], 0u);
  {
    fbl::AutoLock _(&child_state->transaction_lock());
    EXPECT_EQ(child_state->GetInterrupterTarget(), kInterrupterTarget);
    EXPECT_TRUE(child_state->GetEndpoint().transfer_ring().active());
    ASSERT_NE(child_state->GetInputContext(), nullptr);
    const SlotContext slot_ctx =
        ReadSlotContext(*child_state->GetInputContext(), xhci->slot_size_bytes());
    EXPECT_EQ(slot_ctx.INTERRUPTER_TARGET(), kInterrupterTarget);
  }
  {
    fbl::AutoLock _(&xhci->port_state_mutex());
    EXPECT_EQ(xhci->GetPortState(1).slot_id, hub_state->GetSlot());
  }
}

TEST_F(XhciMmioHarness, DeviceStateAddressDeviceRollsBackOnHaltBeforeSubmitCommand) {
  UsbXhci* xhci = driver_test().driver();
  const uint8_t unaddressed_slot = AllocateSlot();
  xhci->SetDeviceInformation(unaddressed_slot, 2, std::nullopt);
  fbl::RefPtr<DeviceState> unaddressed_state =
      xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(unaddressed_slot));
  ASSERT_TRUE(unaddressed_state);
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);

  std::optional<fdf::MmioBuffer> mmio;
  driver_test().RunInEnvironmentTypeContext(
      [&mmio](XhciTestEnvironment& env) { mmio.emplace(env.fake_device().mmio()); });
  const uint8_t cap_length = xhci->CapLength();
  auto restore_controller = fit::defer([&mmio, cap_length] {
    USBCMD::Get(cap_length).ReadFrom(&mmio.value()).set_ENABLE(1).WriteTo(&mmio.value());
  });

  std::atomic<uint32_t> cmd_count{0};
  auto clear_listener = InstallCommandDoorbellAutoCompleter(cmd_count);
  ScopedFailingBufferFactory failing_factory(xhci);
  // Flip USBCMD.ENABLE=0 (HCHalted=1) right after
  // InitializeOutputContextBuffer() writes dcbaa[slot], so TrySubmitCommand()
  // sees IsHaltedOrStopping() after AddressDeviceCommand()'s entry guard.
  failing_factory->SetOnPagedCall(/*call_index=*/2, [&mmio, cap_length] {
    USBCMD::Get(cap_length).ReadFrom(&mmio.value()).set_ENABLE(0).WriteTo(&mmio.value());
  });

  // Seed a stale entry (e.g., left by a prior un-cleared slot): rollback must
  // clear the published entry rather than restore the previous raw value.
  dcbaa[unaddressed_slot] = kStaleDcbaaEntry;
  EXPECT_STATUS(xhci->RunSynchronously(
                    0, xhci->AddressDeviceCommand(unaddressed_slot, 2, std::nullopt, false)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(failing_factory->paged_calls(), 2u);
  EXPECT_EQ(cmd_count.load(std::memory_order_acquire), 0u);
  EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
  AssertUnaddressedSlotUnchanged(xhci, dcbaa, unaddressed_slot, 2, unaddressed_state);

  // Re-enable controller and verify retry succeeds cleanly after rollback.
  USBCMD::Get(cap_length).ReadFrom(&mmio.value()).set_ENABLE(1).WriteTo(&mmio.value());
  ASSERT_FALSE(xhci->IsHaltedOrStopping());
  ASSERT_OK(xhci->RunSynchronously(
      0, xhci->AddressDeviceCommand(unaddressed_slot, 2, std::nullopt, false)));
  AssertRootSlotAddressed(xhci, dcbaa, unaddressed_slot, 2, unaddressed_state, cmd_count);
}

TEST_F(XhciMmioHarness, DeviceStateHubChildRollsBackTtInfoOnHaltBeforeSubmitCommand) {
  UsbXhci* xhci = driver_test().driver();
  std::atomic<uint32_t> cmd_count{0};
  auto clear_listener = InstallCommandDoorbellAutoCompleter(cmd_count);

  FakeUsbDevice hub = ConnectDevice(1, USB_SPEED_HIGH);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  fbl::RefPtr<DeviceState> hub_state = xhci->GetDeviceState(hub.device_id);
  ASSERT_TRUE(hub_state);
  const uint8_t child_slot = AllocateSlot();
  HubInfo hub_info(hub_state, /*hub_depth=*/1, USB_SPEED_HIGH, false);
  hub_info.speed = USB_SPEED_FULL;
  hub_info.rh_port = 1;
  hub_info.parent_port_number = 1;
  xhci->SetDeviceInformation(child_slot, 1, hub_info);
  fbl::RefPtr<DeviceState> child_state =
      xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(child_slot));
  ASSERT_TRUE(child_state);
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);

  std::optional<fdf::MmioBuffer> mmio;
  driver_test().RunInEnvironmentTypeContext(
      [&mmio](XhciTestEnvironment& env) { mmio.emplace(env.fake_device().mmio()); });
  const uint8_t cap_length = xhci->CapLength();
  auto restore_controller = fit::defer([&mmio, cap_length] {
    USBCMD::Get(cap_length).ReadFrom(&mmio.value()).set_ENABLE(1).WriteTo(&mmio.value());
  });
  auto reset_child = fit::defer([&child_state] { child_state->ResetHci(); });

  cmd_count.store(0, std::memory_order_release);
  ScopedFailingBufferFactory failing_factory(xhci);
  failing_factory->SetOnPagedCall(/*call_index=*/2, [&mmio, cap_length] {
    USBCMD::Get(cap_length).ReadFrom(&mmio.value()).set_ENABLE(0).WriteTo(&mmio.value());
  });
  EXPECT_STATUS(
      xhci->RunSynchronously(0, child_state->AddressDeviceCommand(
                                    xhci, child_slot, 1, hub_info, /*interrupter_target=*/0,
                                    xhci->GetCommandRing(), &mmio.value(), /*bsr=*/false)),
      ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(cmd_count.load(std::memory_order_acquire), 0u);
  EXPECT_EQ(dcbaa[child_slot], 0u);
  {
    fbl::AutoLock _(&child_state->transaction_lock());
    EXPECT_FALSE(child_state->GetEndpoint().transfer_ring().active());
    EXPECT_EQ(child_state->GetInputContext(), nullptr);
    EXPECT_EQ(child_state->GetDeviceContext(), nullptr);
    ASSERT_TRUE(child_state->GetHubLocked().has_value());
    EXPECT_FALSE(child_state->GetHubLocked()->tt_info.has_value());
  }
  {
    fbl::AutoLock _(&xhci->port_state_mutex());
    EXPECT_EQ(xhci->GetPortState(1).slot_id, hub_state->GetSlot());
  }

  USBCMD::Get(cap_length).ReadFrom(&mmio.value()).set_ENABLE(1).WriteTo(&mmio.value());
  ASSERT_OK(xhci->RunSynchronously(
      0, child_state->AddressDeviceCommand(xhci, child_slot, 1, hub_info,
                                           /*interrupter_target=*/0, xhci->GetCommandRing(),
                                           &mmio.value(), /*bsr=*/false)));
  EXPECT_EQ(cmd_count.load(std::memory_order_acquire), 1u);
  {
    fbl::AutoLock _(&child_state->transaction_lock());
    ASSERT_TRUE(child_state->GetHubLocked().has_value());
    EXPECT_TRUE(child_state->GetHubLocked()->tt_info.has_value());
  }
  {
    fbl::AutoLock _(&xhci->port_state_mutex());
    EXPECT_EQ(xhci->GetPortState(1).slot_id, hub_state->GetSlot());
  }
}

TEST_F(XhciMmioHarness, DeviceStateAddressDeviceRollsBackOnCommandRingAddTrbFailureAndRetries) {
  UsbXhci* xhci = driver_test().driver();
  std::atomic<uint32_t> cmd_count{0};
  auto clear_listener = InstallCommandDoorbellAutoCompleter(cmd_count);

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_FULL);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  const uint8_t slot = UsbXhci::DeviceIdToSlotId(static_cast<uint8_t>(dev.device_id));
  fbl::RefPtr<DeviceState> addressed_state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(addressed_state);
  SeedInputContextSentinel(xhci, addressed_state);

  const uint8_t unaddressed_slot = AllocateSlot();
  xhci->SetDeviceInformation(unaddressed_slot, 2, std::nullopt);
  fbl::RefPtr<DeviceState> unaddressed_state =
      xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(unaddressed_slot));
  ASSERT_TRUE(unaddressed_state);
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);

  auto clear_add_trb_failure = fit::defer([] {
    g_fail_add_trb_ring.store(nullptr, std::memory_order_release);
    g_fail_add_trb_status.store(ZX_ERR_NO_MEMORY, std::memory_order_release);
  });

  for (const zx_status_t injected_error : {ZX_ERR_NO_MEMORY, ZX_ERR_BAD_STATE}) {
    SCOPED_TRACE(zx_status_get_string(injected_error));
    cmd_count.store(0, std::memory_order_release);
    g_fail_add_trb_status.store(injected_error, std::memory_order_release);
    g_fail_add_trb_ring.store(xhci->GetCommandRing(), std::memory_order_release);
    AssertRejectedCommandsPreserveState(xhci, dcbaa, slot, addressed_state, unaddressed_slot, 2,
                                        unaddressed_state, injected_error, cmd_count);
  }

  clear_add_trb_failure.call();
  cmd_count.store(0, std::memory_order_release);
  ASSERT_OK(xhci->RunSynchronously(
      0, xhci->AddressDeviceCommand(unaddressed_slot, 2, std::nullopt, false)));
  AssertRootSlotAddressed(xhci, dcbaa, unaddressed_slot, 2, unaddressed_state, cmd_count);

  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1)));
  ASSERT_OK(xhci->RunSynchronously(0, xhci->SetMaxPacketSizeCommand(slot, 64)));
  EXPECT_EQ(cmd_count.load(std::memory_order_acquire), 3u);
  {
    fbl::AutoLock _(&addressed_state->transaction_lock());
    const EndpointContext ep0 =
        ReadEndpointContext(*addressed_state->GetInputContext(), xhci->slot_size_bytes(), 0);
    EXPECT_EQ(ep0.MAX_PACKET_SIZE(), 64u);
  }
}

TEST_F(XhciMmioHarness, GetDeviceSpeedReturnsNulloptWhenPortSpeedUndefinedOrDisconnecting) {
  UsbXhci* xhci = driver_test().driver();
  EXPECT_FALSE(xhci->GetDeviceSpeed(0).has_value());
  EXPECT_FALSE(xhci->GetDeviceSpeed(1).has_value());

  constexpr uint8_t kRootPort = 1;
  constexpr uint8_t kSlot = 1;
  xhci->SetDeviceInformation(kSlot, kRootPort, std::nullopt);
  EXPECT_FALSE(xhci->GetDeviceSpeed(kSlot).has_value());

  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    env.fake_device().set_port_speed(kRootPort, USB_SPEED_FULL);
  });
  EXPECT_EQ(xhci->GetDeviceSpeed(kSlot), std::optional<usb_speed_t>(USB_SPEED_FULL));

  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    env.fake_device().set_port_surprise_removed(kRootPort, true);
  });
  EXPECT_FALSE(xhci->GetDeviceSpeed(kSlot).has_value());
  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    env.fake_device().set_port_surprise_removed(kRootPort, false);
  });
  EXPECT_EQ(xhci->GetDeviceSpeed(kSlot), std::optional<usb_speed_t>(USB_SPEED_FULL));

  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(kSlot));
  ASSERT_TRUE(state);
  constexpr uint8_t kHubChildSlot = 2;
  HubInfo hub_info(state, /*hub_depth=*/1, USB_SPEED_HIGH, false);
  hub_info.speed = USB_SPEED_LOW;
  xhci->SetDeviceInformation(kHubChildSlot, kRootPort, hub_info);
  EXPECT_EQ(xhci->GetDeviceSpeed(kHubChildSlot), std::optional<usb_speed_t>(USB_SPEED_LOW));

  // Avoid overwriting earlier slots, whose ~DeviceState() schedules DisableSlot.
  constexpr uint8_t kUndefinedHubChildSlot = 3;
  hub_info.speed = USB_SPEED_UNDEFINED;
  xhci->SetDeviceInformation(kUndefinedHubChildSlot, kRootPort, hub_info);
  EXPECT_FALSE(xhci->GetDeviceSpeed(kUndefinedHubChildSlot).has_value());

  constexpr uint8_t kMaxRootPort = 4;
  constexpr uint8_t kMaxRootPortSlot = 4;
  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    env.fake_device().set_port_speed(kMaxRootPort, USB_SPEED_HIGH);
  });
  xhci->SetDeviceInformation(kMaxRootPortSlot, kMaxRootPort, std::nullopt);
  EXPECT_EQ(xhci->GetDeviceSpeed(kMaxRootPortSlot), std::optional<usb_speed_t>(USB_SPEED_HIGH));

  const uint8_t cap = xhci->CapLength();
  auto oob_mmio_reads = std::make_shared<std::atomic<uint32_t>>(0);
  driver_test().RunInEnvironmentTypeContext([cap, oob_mmio_reads](XhciTestEnvironment& env) {
    for (uint8_t oob_port : {uint8_t{0}, uint8_t{kMaxRootPort + 1}, uint8_t{255}}) {
      env.fake_device().region()[PORTSC::Get(cap, oob_port).addr()].SetReadCallback(
          [cap, oob_port, oob_mmio_reads] {
            ++(*oob_mmio_reads);
            return PORTSC::Get(cap, oob_port)
                .FromValue(0)
                .set_PortSpeed(USB_SPEED_FULL)
                .reg_value();
          });
    }
  });

  constexpr uint8_t kZeroPortSlot = 5;
  xhci->SetDeviceInformation(kZeroPortSlot, /*port=*/0, std::nullopt);
  EXPECT_FALSE(xhci->GetDeviceSpeed(kZeroPortSlot).has_value());

  constexpr uint8_t kPastMaxPortSlot = 6;
  xhci->SetDeviceInformation(kPastMaxPortSlot, kMaxRootPort + 1, std::nullopt);
  EXPECT_FALSE(xhci->GetDeviceSpeed(kPastMaxPortSlot).has_value());

  constexpr uint8_t kMaxBytePortSlot = 7;
  xhci->SetDeviceInformation(kMaxBytePortSlot, /*port=*/255, std::nullopt);
  EXPECT_FALSE(xhci->GetDeviceSpeed(kMaxBytePortSlot).has_value());
  EXPECT_EQ(oob_mmio_reads->load(), 0u);

  {
    fbl::AutoLock _(&state->transaction_lock());
    state->Disconnect();
  }
  EXPECT_FALSE(xhci->GetDeviceSpeed(kSlot).has_value());
}

TEST_F(XhciMmioHarness, StopDrainsPendingControlAndTransferRequestsWithIoNotPresent) {
  UsbXhci* xhci = driver_test().driver();
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      auto pending = xhci->GetCommandRing()->TakePendingTRBs();
      for (auto& cmd : pending) {
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(&success_event);
        }
      }
    }
  });

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(dev.device_id, 1, true);
  xhci->RunUntilIdle();

  auto state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);
  usb_hub_descriptor_t hub_desc = {};
  hub_desc.b_nbr_ports = 2;
  ASSERT_OK(xhci->UsbHciConfigureHub(dev.device_id, USB_SPEED_HIGH, &hub_desc, false));

  // Follow-up command TRB queued onto command_ring_ from an EP0 completion continuation must ALSO
  // be drained before StopDriver() returns (exercising a second DrainPendingOnce() pass in the
  // fixed-point DrainUntilQuiescent loop across stopped interrupters).
  struct CallbackState {
    UsbXhci* xhci = nullptr;
    zx_status_t ep0_status = ZX_OK;
    zx_status_t bulk_status = ZX_OK;
    zx_status_t chained_cmd_status = ZX_OK;
    bool chained_cmd_completed = false;
    libsync::Completion ep0_done;
    libsync::Completion bulk_done;
  };
  auto cb_state = std::make_shared<CallbackState>();
  cb_state->xhci = xhci;

  std::optional<TestRequest> ep0_req;
  std::optional<TestRequest> bulk_req;
  ASSERT_OK(AllocateRequest(
      &ep0_req, dev.device_id, zx_system_get_page_size(), 0, [cb_state](TestRequest req) {
        cb_state->ep0_status = req.request()->response.status;
        cb_state->xhci->ScheduleTask(
            0, fpromise::make_promise([cb_state]() -> fpromise::promise<void, zx_status_t> {
                 auto ctx = cb_state->xhci->GetCommandRing()->AllocateContext();
                 if (!ctx) {
                   return fpromise::make_error_promise<zx_status_t>(ZX_ERR_NO_MEMORY);
                 }
                 fpromise::bridge<TRB*, zx_status_t> bridge;
                 ctx->completer = std::move(bridge.completer);
                 TRB followup_trb{};
                 zx_status_t add_status =
                     cb_state->xhci->GetCommandRing()->AddTRB(followup_trb, std::move(ctx));
                 if (add_status != ZX_OK) {
                   return fpromise::make_error_promise<zx_status_t>(add_status);
                 }
                 return bridge.consumer.promise()
                     .then([cb_state](fpromise::result<TRB*, zx_status_t>& res)
                               -> fpromise::result<void, zx_status_t> {
                       cb_state->chained_cmd_completed = true;
                       cb_state->chained_cmd_status = res.is_ok() ? ZX_OK : res.error();
                       return fpromise::ok();
                     })
                     .box();
               }).box());
        cb_state->ep0_done.Signal();
      }));
  ASSERT_TRUE(ep0_req.has_value());
  ep0_req->request()->setup.bm_request_type = 0x80;
  ep0_req->request()->setup.b_request =
      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
  ep0_req->request()->setup.w_length = 8;

  constexpr uint8_t kBulkInEp = 1u | 0x80u;
  ASSERT_OK(AllocateRequest(&bulk_req, dev.device_id, zx_system_get_page_size(), kBulkInEp,
                            [cb_state](TestRequest req) {
                              cb_state->bulk_status = req.request()->response.status;
                              cb_state->bulk_done.Signal();
                            }));
  ASSERT_TRUE(bulk_req.has_value());

  RequestQueue(std::move(*ep0_req));
  RequestQueue(std::move(*bulk_req));

  const uint8_t bulk_ep_index = static_cast<uint8_t>(XhciEndpointIndex(kBulkInEp) - 1);
  {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_TRUE(state->GetEndpoint().transfer_ring().active());
    ASSERT_TRUE(state->GetEndpoint(bulk_ep_index).transfer_ring().active());
  }

  EXPECT_FALSE(cb_state->ep0_done.signaled());
  EXPECT_FALSE(cb_state->bulk_done.signaled());

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());

  EXPECT_TRUE(cb_state->ep0_done.signaled());
  EXPECT_TRUE(cb_state->bulk_done.signaled());
  EXPECT_STATUS(cb_state->ep0_status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(cb_state->bulk_status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(cb_state->chained_cmd_completed);
  EXPECT_STATUS(cb_state->chained_cmd_status, ZX_ERR_IO_NOT_PRESENT);

  // Verify Stop() -> ResetHci() post-conditions once the controller halted cleanly.
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_TRUE(state->IsDisconnecting());
    EXPECT_FALSE(state->GetHubLocked().has_value());
    EXPECT_FALSE(state->GetEndpoint().transfer_ring().active());
    EXPECT_FALSE(state->GetEndpoint(bulk_ep_index).transfer_ring().active());
  }

  // Subsequent Banjo request queue calls after Stop() must complete immediately with
  // ZX_ERR_IO_NOT_PRESENT without enqueuing onto the stopped controller.
  auto late_status = std::make_shared<zx_status_t>(ZX_OK);
  auto late_done = std::make_shared<libsync::Completion>();
  std::optional<TestRequest> late_req;
  ASSERT_OK(AllocateRequest(&late_req, dev.device_id, zx_system_get_page_size(), kBulkInEp,
                            [late_status, late_done](TestRequest req) {
                              *late_status = req.request()->response.status;
                              late_done->Signal();
                            }));
  ASSERT_TRUE(late_req.has_value());
  RequestQueue(std::move(*late_req));
  EXPECT_TRUE(late_done->signaled());
  EXPECT_STATUS(*late_status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciMmioHarness, StopDrainsCommandQueuedByScheduledInterrupterTaskWhenRingsInitiallyEmpty) {
  UsbXhci* xhci = driver_test().driver();
  auto completed = std::make_shared<bool>(false);
  auto status = std::make_shared<zx_status_t>(ZX_OK);

  // Schedule an un-pumped interrupter task when both command and transfer rings are initially
  // empty. DrainUntilQuiescent() must pump interrupters before checking DrainPendingOnce() so the
  // TRB queued by this task is drained before StopDriver() returns.
  xhci->ScheduleTask(
      0, fpromise::make_promise([xhci, completed, status] -> fpromise::promise<void, zx_status_t> {
           auto ctx = xhci->GetCommandRing()->AllocateContext();
           if (!ctx) {
             return fpromise::make_error_promise<zx_status_t>(ZX_ERR_NO_MEMORY);
           }
           fpromise::bridge<TRB*, zx_status_t> bridge;
           ctx->completer = std::move(bridge.completer);
           TRB cmd{};
           zx_status_t add_status = xhci->GetCommandRing()->AddTRB(cmd, std::move(ctx));
           if (add_status != ZX_OK) {
             return fpromise::make_error_promise<zx_status_t>(add_status);
           }
           return bridge.consumer.promise()
               .then([completed, status](fpromise::result<TRB*, zx_status_t>& res)
                         -> fpromise::result<void, zx_status_t> {
                 *completed = true;
                 *status = res.is_ok() ? ZX_OK : res.error();
                 return fpromise::ok();
               })
               .box();
         }).box());

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());

  EXPECT_TRUE(*completed);
  EXPECT_STATUS(*status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciMmioHarness, StopHaltTimeoutLeavesPendingTransfersAndRingsPinned) {
  UsbXhci* xhci = driver_test().driver();
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      auto pending = xhci->GetCommandRing()->TakePendingTRBs();
      for (auto& cmd : pending) {
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(&success_event);
        }
      }
    }
  });

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(dev.device_id, 1, true);
  xhci->RunUntilIdle();

  auto state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  struct TransferState {
    zx_status_t ep0_status = ZX_OK;
    zx_status_t bulk_status = ZX_OK;
    libsync::Completion ep0_done;
    libsync::Completion bulk_done;
  };
  auto transfer_state = std::make_shared<TransferState>();

  std::optional<TestRequest> ep0_req;
  std::optional<TestRequest> bulk_req;
  ASSERT_OK(AllocateRequest(&ep0_req, dev.device_id, zx_system_get_page_size(), 0,
                            [transfer_state](TestRequest req) {
                              transfer_state->ep0_status = req.request()->response.status;
                              transfer_state->ep0_done.Signal();
                            }));
  ASSERT_TRUE(ep0_req.has_value());
  ep0_req->request()->setup.bm_request_type = 0x80;
  ep0_req->request()->setup.b_request =
      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
  ep0_req->request()->setup.w_length = 8;

  constexpr uint8_t kBulkInEp = 1u | 0x80u;
  ASSERT_OK(AllocateRequest(&bulk_req, dev.device_id, zx_system_get_page_size(), kBulkInEp,
                            [transfer_state](TestRequest req) {
                              transfer_state->bulk_status = req.request()->response.status;
                              transfer_state->bulk_done.Signal();
                            }));
  ASSERT_TRUE(bulk_req.has_value());

  RequestQueue(std::move(*ep0_req));
  RequestQueue(std::move(*bulk_req));

  // Queue a pending software command TRB directly onto command_ring_ as well.
  auto cmd_ctx = xhci->GetCommandRing()->AllocateContext();
  ASSERT_TRUE(cmd_ctx);
  fpromise::bridge<TRB*, zx_status_t> cmd_bridge;
  cmd_ctx->completer = std::move(cmd_bridge.completer);
  auto cmd_done = std::make_shared<std::atomic<bool>>(false);
  auto cmd_status = std::make_shared<std::atomic<zx_status_t>>(ZX_OK);
  // Returning ZX_ERR_BAD_STATE from a continuation resumed during DrainUntilQuiescent() (e.g., a
  // fatal continuation error during Stop()) must not invoke Shutdown() and deadlock while
  // HCHalted == 0, and must observe transfer rings, phy_, and ddk_interaction_dispatcher_ still
  // intact before Stop() self-terminates.
  const uint8_t bulk_ep_index = static_cast<uint8_t>(XhciEndpointIndex(kBulkInEp) - 1);
  auto in_unhalted_stop = std::make_shared<std::atomic<bool>>(false);
  xhci->ScheduleTask(
      0,
      cmd_bridge.consumer.promise()
          .then(
              [cmd_done, cmd_status, in_unhalted_stop, xhci, state, transfer_state, bulk_ep_index](
                  fpromise::result<TRB*, zx_status_t>& res) -> fpromise::result<void, zx_status_t> {
                const zx_status_t status = res.is_ok() ? ZX_OK : res.error();
                cmd_status->store(status, std::memory_order_release);
                cmd_done->store(true, std::memory_order_release);
                if (in_unhalted_stop->load(std::memory_order_acquire)) {
                  bool rings_pinned = false;
                  {
                    fbl::AutoLock _(&state->transaction_lock());
                    rings_pinned = state->IsDisconnecting() &&
                                   state->GetEndpoint().transfer_ring().active() &&
                                   state->GetEndpoint(bulk_ep_index).transfer_ring().active();
                  }
                  if (status != ZX_ERR_IO_NOT_PRESENT || transfer_state->ep0_done.signaled() ||
                      transfer_state->bulk_done.signaled() || !rings_pinned ||
                      !xhci->HasPhyClientForTesting() ||
                      xhci->IsDdkInteractionShuttingDownForTesting()) {
                    _exit(0);
                  }
                  std::println(stderr, "STOP_CMD_DRAINED_PINNED");
                  fflush(stderr);
                }
                return fpromise::error(ZX_ERR_BAD_STATE);
              })
          .box());
  TRB cmd_trb{};
  ASSERT_OK(xhci->GetCommandRing()->AddTRB(cmd_trb, std::move(cmd_ctx)));

  // Simulate an unresponsive controller where USBSTS.HCHalted remains 0 during an unhalted Stop(),
  // then transitions 0 -> 1 inside Stop()'s WaitForControllerHalt().
  auto halt_ctrl = InstallHaltStatusControl();
  xhci->SetHaltTimeoutForTesting(zx::msec(10));

  ASSERT_EQ(driver_test().RunInEnvironmentTypeContext<size_t>(
                [](XhciTestEnvironment& env) { return env.fake_phy().binding_count(); }),
            1u);
  std::shared_ptr<libsync::Completion> bindings_empty =
      driver_test().RunInEnvironmentTypeContext<std::shared_ptr<libsync::Completion>>(
          [](XhciTestEnvironment& env) { return env.fake_phy().bindings_empty(); });

  // If HCHalted stays 0 through Stop(), Stop() drains command TRBs without unpinning transfer
  // rings, shutting down ddk_interaction_dispatcher_, or closing phy_, then self-terminates to
  // quarantine pinned DMA pages.
  ASSERT_DEATH(
      {
        in_unhalted_stop->store(true, std::memory_order_release);
        (void)driver_test().StopDriver();
      },
      "STOP_CMD_DRAINED_PINNED.*xHCI controller failed to halt with DMA buffers pinned");

  // In the parent process, keep HCHalted == 0 until Stop() enters WaitForControllerHalt("Stop")
  // (and re-assert IMAN(0).IE=1 after the first pre-interrupter-stop mask), then flip 0 -> 1 on
  // the first while-loop read and verify Stop() re-masks IMAN(0).IE, drains all rings, resets
  // devices, and closes phy_.
  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    const uint32_t iman_ie =
        IMAN::Get(RuntimeRegisterOffset::Get().FromValue(0), 0).FromValue(0).set_IE(1).reg_value();
    env.fake_device().reset_iman0_tracking();
    env.fake_device().set_iman0(iman_ie);
    env.fake_device().set_iman0_reassert_once(iman_ie);
  });
  halt_ctrl->AllowHaltAfterPollEntry(xhci, xhci->HaltPollEntriesForTesting());
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  driver_test().ShutdownAndDestroyDriver();
  // Unbounded so slow ASan/QEMU builders rely on the test framework timeout.
  bindings_empty->Wait();
  EXPECT_EQ(driver_test().RunInEnvironmentTypeContext<size_t>(
                [](XhciTestEnvironment& env) { return env.fake_phy().binding_count(); }),
            0u);
  EXPECT_EQ(driver_test().RunInEnvironmentTypeContext<size_t>(
                [](XhciTestEnvironment& env) { return env.fake_phy().events().size(); }),
            1u);

  EXPECT_TRUE(cmd_done->load(std::memory_order_acquire));
  EXPECT_STATUS(cmd_status->load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(halt_ctrl->wait_entry_observed());
  EXPECT_EQ(halt_ctrl->unhalted_reads_remaining(), 0u);
  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    EXPECT_GE(env.fake_device().iman0_writes(), 2u);
    EXPECT_EQ(IMAN::Get(RuntimeRegisterOffset::Get().FromValue(0), 0)
                  .FromValue(env.fake_device().iman0())
                  .IE(),
              0u);
  });
  EXPECT_TRUE(transfer_state->ep0_done.signaled());
  EXPECT_TRUE(transfer_state->bulk_done.signaled());
  EXPECT_STATUS(transfer_state->ep0_status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(transfer_state->bulk_status, ZX_ERR_IO_NOT_PRESENT);
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_FALSE(state->GetEndpoint().transfer_ring().active());
    EXPECT_FALSE(state->GetEndpoint(bulk_ep_index).transfer_ring().active());
  }
}

TEST_F(XhciMmioHarness, StopDoesNotUseDestroyedDdkInteractionDispatcherDuringDrain) {
  UsbXhci* xhci = driver_test().driver();
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      auto pending = xhci->GetCommandRing()->TakePendingTRBs();
      for (auto& cmd : pending) {
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(&success_event);
        }
      }
    }
  });

  ConnectDevice(1, USB_SPEED_HIGH);
  xhci->RunUntilIdle();

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());

  // After StopDriver() shuts down and destroys ddk_interaction_dispatcher_, PostCallback() must
  // reject new callbacks without touching the destroyed dispatcher.
  xhci->SetDeviceInformation(2, 2, std::nullopt);
  EXPECT_STATUS(xhci->DeviceOnline(2, 2, USB_SPEED_HIGH), ZX_ERR_IO_NOT_PRESENT);

  bool offline_completed = false;
  zx_status_t offline_status = ZX_ERR_INTERNAL;
  xhci->ScheduleTask(0, xhci->DeviceOffline(2)
                            .then([&](fpromise::result<void, zx_status_t>& res)
                                      -> fpromise::result<void, zx_status_t> {
                              offline_completed = true;
                              offline_status = res.is_ok() ? ZX_OK : res.error();
                              return fpromise::ok();
                            })
                            .box());
  xhci->RunUntilIdle(0);
  EXPECT_TRUE(offline_completed);
  EXPECT_STATUS(offline_status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciMmioHarness, HubDeviceAddedAndRemovedHandleDisconnectingHubAndHaltedController) {
  UsbXhci* xhci = driver_test().driver();
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  bool hold_commands = false;
  auto sts_halted = std::make_shared<std::atomic<bool>>(false);
  bool halt_on_doorbell = false;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      if (halt_on_doorbell) {
        sts_halted->store(true, std::memory_order_relaxed);
      }
      if (!hold_commands) {
        auto pending = xhci->GetCommandRing()->TakePendingTRBs();
        for (auto& cmd : pending) {
          if (cmd.completer.has_value()) {
            cmd.completer->complete_ok(&success_event);
          }
        }
      }
    }
  });
  auto clear_doorbell = fit::defer([this] { SetDoorbellListener(nullptr); });

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  FakeUsbDevice child = ConnectDevice(2, USB_SPEED_FULL);
  FakeUsbDevice disconnecting_hub = ConnectDevice(3, USB_SPEED_HIGH);
  xhci->RunUntilIdle();
  ASSERT_TRUE(xhci->Running());

  auto state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);
  auto disconnecting_state = xhci->GetDeviceState(disconnecting_hub.device_id);
  ASSERT_TRUE(disconnecting_state);
  usb_hub_descriptor_t hub_desc = {};
  hub_desc.b_nbr_ports = 3;
  ASSERT_OK(xhci->UsbHciConfigureHub(dev.device_id, USB_SPEED_HIGH, &hub_desc, false));
  ASSERT_OK(
      xhci->UsbHciConfigureHub(disconnecting_hub.device_id, USB_SPEED_HIGH, &hub_desc, false));

  // While running_ == true, self-referencing port_to_device == hub_id is rejected before
  // CollectDisconnectSubtree() can disable the parent hub's own slot.
  {
    fbl::AutoLock _(&state->transaction_lock());
    auto& hub = state->GetHubLocked();
    ASSERT_TRUE(hub.has_value());
    hub->port_to_device[0] = static_cast<uint8_t>(dev.device_id);
    hub->port_to_device[1] = static_cast<uint8_t>(child.device_id);
  }
  EXPECT_STATUS(xhci->UsbHciHubDeviceRemoved(dev.device_id, 1), ZX_ERR_IO_NOT_PRESENT);

  // While running_ == true and hub_ is still populated, marking hub_state disconnecting causes
  // UsbHciHubDeviceRemoved to return ZX_OK immediately via hub_state->IsDisconnecting().
  {
    fbl::AutoLock _(&disconnecting_state->transaction_lock());
    ASSERT_TRUE(disconnecting_state->GetHubLocked().has_value());
    disconnecting_state->Disconnect();
  }
  ASSERT_TRUE(xhci->Running());
  EXPECT_OK(xhci->UsbHciHubDeviceRemoved(disconnecting_hub.device_id, 1));

  // While running_ == true, EnableSlotCommand() passes SubmitCommand() and rings doorbell 0 (which
  // sets USBSTS.HCH = 1), exercising the RunSynchronously() abort loop in UsbHciHubDeviceAdded().
  constexpr auto kUsbSts = 8 * sizeof(uint32_t);
  constexpr uint8_t kCapLength = 0x1c;
  driver_test().RunInEnvironmentTypeContext([&](XhciTestEnvironment& env) {
    env.fake_device().region()[kUsbSts].SetReadCallback([sts_halted] {
      auto sts = USBSTS::Get(kCapLength).FromValue(0);
      sts.set_HCHalted(sts_halted->load(std::memory_order_relaxed) ? 1 : 0);
      return sts.reg_value();
    });
  });
  auto restore_halt =
      fit::defer([sts_halted] { sts_halted->store(true, std::memory_order_relaxed); });
  hold_commands = true;
  halt_on_doorbell = true;
  ASSERT_TRUE(xhci->Running());
  EXPECT_STATUS(xhci->UsbHciHubDeviceAdded(dev.device_id, 3, USB_SPEED_LOW), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(sts_halted->load(std::memory_order_relaxed));
  EXPECT_TRUE(xhci->Running());

  // Reset HCHalted to 0 so DisableSlotCommand() rings doorbell 0 (which sets USBSTS.HCH = 1);
  // UsbHciHubDeviceRemoved()'s RunSynchronously() aborts cleanly without hanging or touching a
  // popped stack-allocated removal state, and DrainDisabledSubtree() transitions the still-running
  // driver through Shutdown(ZX_ERR_IO_NOT_PRESENT).
  sts_halted->store(false, std::memory_order_relaxed);
  ASSERT_TRUE(xhci->Running());
  EXPECT_OK(xhci->UsbHciHubDeviceRemoved(dev.device_id, 2));
  EXPECT_TRUE(sts_halted->load(std::memory_order_relaxed));
  EXPECT_FALSE(xhci->Running());
}

TEST_F(XhciMmioHarness, RunSynchronouslyAbortsTransfersOnlyWhenControllerHalted) {
  UsbXhci* xhci = driver_test().driver();
  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  auto cmd_enabled = std::make_shared<std::atomic<bool>>(true);
  auto sts_halted = std::make_shared<std::atomic<bool>>(false);
  bool hold_commands = false;
  bool clear_enable_on_doorbell = false;
  bool set_halted_on_doorbell = false;

  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      if (clear_enable_on_doorbell) {
        cmd_enabled->store(false, std::memory_order_relaxed);
      }
      if (set_halted_on_doorbell) {
        sts_halted->store(true, std::memory_order_relaxed);
      }
      if (!hold_commands) {
        auto pending = xhci->GetCommandRing()->TakePendingTRBs();
        for (auto& cmd : pending) {
          if (cmd.completer.has_value()) {
            cmd.completer->complete_ok(&success_event);
          }
        }
      }
    }
  });

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  EnableEndpoint(dev.device_id, 1, true);
  xhci->RunUntilIdle();
  ASSERT_TRUE(xhci->Running());

  struct TransferState {
    zx_status_t ep0_status = ZX_OK;
    zx_status_t bulk_status = ZX_OK;
    libsync::Completion ep0_done;
    libsync::Completion bulk_done;
  };
  auto transfer_state = std::make_shared<TransferState>();

  std::optional<TestRequest> ep0_req;
  std::optional<TestRequest> bulk_req;
  ASSERT_OK(AllocateRequest(&ep0_req, dev.device_id, zx_system_get_page_size(), 0,
                            [transfer_state](TestRequest req) {
                              transfer_state->ep0_status = req.request()->response.status;
                              transfer_state->ep0_done.Signal();
                            }));
  ASSERT_TRUE(ep0_req.has_value());
  ep0_req->request()->setup.bm_request_type = 0x80;
  ep0_req->request()->setup.b_request =
      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
  ep0_req->request()->setup.w_length = 8;

  constexpr uint8_t kBulkInEp = 1u | 0x80u;
  ASSERT_OK(AllocateRequest(&bulk_req, dev.device_id, zx_system_get_page_size(), kBulkInEp,
                            [transfer_state](TestRequest req) {
                              transfer_state->bulk_status = req.request()->response.status;
                              transfer_state->bulk_done.Signal();
                            }));
  ASSERT_TRUE(bulk_req.has_value());

  RequestQueue(std::move(*ep0_req));
  RequestQueue(std::move(*bulk_req));

  constexpr auto kUsbCmd = 7 * sizeof(uint32_t);
  constexpr auto kUsbSts = 8 * sizeof(uint32_t);
  constexpr uint8_t kCapLength = 0x1c;
  driver_test().RunInEnvironmentTypeContext([&](XhciTestEnvironment& env) {
    env.fake_device().region()[kUsbCmd].SetReadCallback([cmd_enabled] {
      auto cmd = USBCMD::Get(kCapLength).FromValue(0);
      cmd.set_ENABLE(cmd_enabled->load(std::memory_order_relaxed) ? 1 : 0);
      return cmd.reg_value();
    });
    env.fake_device().region()[kUsbCmd].SetWriteCallback([cmd_enabled](uint64_t value) {
      auto cmd = USBCMD::Get(kCapLength).FromValue(static_cast<uint32_t>(value));
      cmd_enabled->store(cmd.ENABLE() != 0, std::memory_order_relaxed);
    });
    env.fake_device().region()[kUsbSts].SetReadCallback([sts_halted] {
      auto sts = USBSTS::Get(kCapLength).FromValue(0);
      sts.set_HCHalted(sts_halted->load(std::memory_order_relaxed) ? 1 : 0);
      return sts.reg_value();
    });
  });

  // Case 1: USBCMD.ENABLE transitions to 0 after SubmitCommand() queues a command TRB while
  // USBSTS.HCH remains 0. AbortPendingCommands() must drain the command TRB with
  // ZX_ERR_IO_NOT_PRESENT, but must NOT complete/unpin EP0 or bulk transfer requests while
  // HCHalted == 0.
  hold_commands = true;
  clear_enable_on_doorbell = true;
  set_halted_on_doorbell = false;
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->EnableSlotCommand()), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(xhci->Running());
  EXPECT_FALSE(cmd_enabled->load(std::memory_order_relaxed));
  EXPECT_FALSE(sts_halted->load(std::memory_order_relaxed));
  EXPECT_FALSE(transfer_state->ep0_done.signaled());
  EXPECT_FALSE(transfer_state->bulk_done.signaled());

  // Case 2: While running_ == true, USBSTS.HCH transitions to 1 after SubmitCommand() queues a
  // command TRB. AbortPendingCommands() -> DrainPendingOnce() must drain both the command TRB and
  // the pending EP0 and bulk transfer requests with ZX_ERR_IO_NOT_PRESENT.
  cmd_enabled->store(true, std::memory_order_relaxed);
  clear_enable_on_doorbell = false;
  set_halted_on_doorbell = true;
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->EnableSlotCommand()), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(xhci->Running());
  EXPECT_TRUE(sts_halted->load(std::memory_order_relaxed));
  EXPECT_TRUE(transfer_state->ep0_done.signaled());
  EXPECT_TRUE(transfer_state->bulk_done.signaled());
  EXPECT_STATUS(transfer_state->ep0_status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(transfer_state->bulk_status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciMmioHarness, ConcurrentDisableSlotAndDeviceOfflineAwaitInFlightHardwareCommand) {
  UsbXhci* xhci = driver_test().driver();
  const zx_paddr_t dcbaa_phys = driver_test().RunInEnvironmentTypeContext<zx_paddr_t>(
      [](XhciTestEnvironment& env) { return env.fake_device().dcbaa_phys(); });
  ASSERT_NE(dcbaa_phys, 0u);
  auto* dcbaa = ddk_fake::PhysToVirt<uint64_t*>(dcbaa_phys);

  CommandCompletionEvent success_event;
  success_event.set_CompletionCode(CommandCompletionEvent::Success);
  CommandCompletionEvent error_event;
  error_event.set_CompletionCode(CommandCompletionEvent::ContextStateError);

  uint8_t held_slot = 0;
  uint32_t held_slot_disable_count = 0;
  std::optional<fpromise::completer<TRB*, zx_status_t>> held_disable_completer;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell != 0) {
      return;
    }
    auto pending = xhci->GetCommandRing()->TakePendingTRBs();
    for (auto& cmd : pending) {
      if (cmd.trb && Control::FromTRB(cmd.trb).Type() == Control::DisableSlot) {
        DisableSlot disable_cmd;
        static_cast<TRB&>(disable_cmd) = *cmd.trb;
        if (held_slot != 0 && disable_cmd.slot() == held_slot) {
          ++held_slot_disable_count;
          held_disable_completer = std::move(cmd.completer);
          continue;
        }
      }
      if (cmd.completer.has_value()) {
        cmd.completer->complete_ok(&success_event);
      }
    }
  });
  auto cleanup_listener = fit::defer([&] {
    SetDoorbellListener([](uint8_t, uint8_t) {});
    if (held_disable_completer.has_value()) {
      held_disable_completer->complete_error(ZX_ERR_IO_NOT_PRESENT);
      held_disable_completer.reset();
      xhci->RunUntilIdle();
    }
  });

  // Connect a root-attached hub and a downstream child with an active endpoint transfer.
  FakeUsbDevice hub_dev = ConnectDevice(1, USB_SPEED_HIGH);
  const uint32_t hub_id = hub_dev.device_id;
  const uint8_t hub_slot = static_cast<uint8_t>(hub_id + 1);
  fbl::RefPtr<DeviceState> hub_state = xhci->GetDeviceState(hub_id);
  ASSERT_TRUE(hub_state);
  usb_hub_descriptor_t hub_desc = {};
  hub_desc.b_nbr_ports = 4;
  ASSERT_OK(xhci->UsbHciConfigureHub(hub_id, USB_SPEED_HIGH, &hub_desc, true));

  const uint8_t child_slot = AllocateSlot();
  const uint32_t child_id = child_slot - 1u;
  HubInfo info = {};
  info.hub_state = hub_state;
  info.speed = USB_SPEED_FULL;
  info.hub_speed = USB_SPEED_HIGH;
  info.rh_port = 1;
  info.parent_port_number = 3;
  xhci->SetDeviceInformation(child_slot, 3, info);
  xhci->ScheduleTask(0, xhci->AddressDeviceCommand(child_slot, 3, info, true));
  xhci->RunUntilIdle();
  fbl::RefPtr<DeviceState> child_state = xhci->GetDeviceState(child_id);
  ASSERT_TRUE(child_state);
  ASSERT_NE(dcbaa[child_slot], 0u);
  EnableEndpoint(child_id, 2, false);

  struct PromiseOutcome {
    bool done = false;
    zx_status_t status = ZX_ERR_INTERNAL;
  };
  auto record_outcome = [](std::shared_ptr<PromiseOutcome> outcome) {
    return [outcome = std::move(outcome)](fpromise::result<void, zx_status_t>& result) {
      outcome->done = true;
      outcome->status = result.is_ok() ? ZX_OK : result.error();
      return result;
    };
  };

  struct BanjoCbState {
    size_t parent_req_size = 0;
    zx_status_t status = ZX_OK;
    libsync::Completion completed;
  };
  auto banjo_state = std::make_shared<BanjoCbState>();
  banjo_state->parent_req_size = xhci->UsbHciGetRequestSize();
  std::optional<usb::Request<void>> banjo_req;
  ASSERT_OK(usb::Request<void>::Alloc(&banjo_req, zx_system_get_page_size(), 0x02,
                                      banjo_state->parent_req_size));
  ASSERT_TRUE(banjo_req.has_value());
  banjo_req->request()->header.device_id = child_id;
  banjo_req->request()->header.ep_address = 0x02;
  banjo_req->request()->header.length = zx_system_get_page_size();
  auto* cb_state_copy = std::make_unique<std::shared_ptr<BanjoCbState>>(banjo_state).release();
  usb_request_complete_callback_t banjo_cb = {
      .callback = [](void* ctx, usb_request_t* req) {
        std::unique_ptr<std::shared_ptr<BanjoCbState>> state_holder(
            static_cast<std::shared_ptr<BanjoCbState>*>(ctx));
        (*state_holder)->status = req->response.status;
        usb::Request<void> owned_req(req, (*state_holder)->parent_req_size);
        (*state_holder)->completed.Signal();
      },
      .ctx = cb_state_copy,
  };
  xhci->UsbHciRequestQueue(banjo_req->take(), &banjo_cb);

  // Hold the child's hardware Disable Slot command in flight.
  held_slot = child_slot;
  auto first_outcome = std::make_shared<PromiseOutcome>();
  xhci->ScheduleTask(0, xhci->DisableSlotCommand(*child_state, child_state)
                            .then(record_outcome(first_outcome))
                            .box());
  xhci->RunUntilIdle();
  ASSERT_EQ(held_slot_disable_count, 1u);
  ASSERT_TRUE(held_disable_completer.has_value());
  EXPECT_FALSE(first_outcome->done);
  EXPECT_NE(dcbaa[child_slot], 0u);

  // Issue both a direct concurrent DisableSlotCommand(*child_state) and DeviceOffline(hub_slot)
  // while the child's Disable Slot command is still in flight. Hub Disable Slot completes
  // immediately, but neither the direct waiter nor DeviceOffline may resolve or drain/reset the
  // child until the child's hardware Disable Slot command completes.
  auto second_outcome = std::make_shared<PromiseOutcome>();
  xhci->ScheduleTask(0, xhci->DisableSlotCommand(*child_state, child_state)
                            .then(record_outcome(second_outcome))
                            .box());

  bus_.reset_remove();
  struct OfflineState {
    zx_status_t status = ZX_ERR_INTERNAL;
    libsync::Completion completed;
  };
  auto offline_state = std::make_shared<OfflineState>();
  xhci->ScheduleTask(0, xhci->DeviceOffline(hub_slot)
                            .then([offline_state](fpromise::result<void, zx_status_t>& result) {
                              offline_state->status = result.is_ok() ? ZX_OK : result.error();
                              offline_state->completed.Signal();
                              return result;
                            })
                            .box());
  xhci->RunUntilIdle();

  EXPECT_EQ(held_slot_disable_count, 1u);
  EXPECT_FALSE(first_outcome->done);
  EXPECT_FALSE(second_outcome->done);
  EXPECT_FALSE(offline_state->completed.signaled());
  EXPECT_FALSE(child_state->slot_disabled_.signaled());
  EXPECT_NE(dcbaa[child_slot], 0u);
  EXPECT_EQ(xhci->GetDeviceState(child_id).get(), child_state.get());
  EXPECT_FALSE(banjo_state->completed.signaled());

  // Complete the in-flight Disable Slot command: all waiters resolve and DeviceOffline now safely
  // drains the pending transfer request and resets DeviceState.
  held_disable_completer->complete_ok(&success_event);
  held_disable_completer.reset();
  xhci->RunUntilIdle();
  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([this] { bus_.wait_for_remove(); }));
  const zx::time deadline = zx::deadline_after(zx::sec(30));
  while (!offline_state->completed.signaled()) {
    ASSERT_LT(zx::clock::get_monotonic(), deadline)
        << "Timed out waiting for DeviceOffline(" << static_cast<uint32_t>(hub_slot) << ")";
    xhci->RunUntilIdle();
    if (!offline_state->completed.signaled()) {
      zx::nanosleep(zx::deadline_after(zx::usec(50)));
    }
  }

  EXPECT_TRUE(first_outcome->done);
  EXPECT_OK(first_outcome->status);
  EXPECT_TRUE(second_outcome->done);
  EXPECT_OK(second_outcome->status);
  EXPECT_OK(offline_state->status);
  EXPECT_EQ(dcbaa[child_slot], 0u);
  EXPECT_TRUE(child_state->slot_disabled_.signaled());
  EXPECT_FALSE(xhci->GetDeviceState(child_id));
  EXPECT_FALSE(xhci->GetDeviceState(hub_id));
  EXPECT_OK(banjo_state->completed.Wait(zx::sec(5)));
  EXPECT_STATUS(banjo_state->status, ZX_ERR_IO_NOT_PRESENT);

  // Subsequent DisableSlotCommand after completion resolves immediately without submitting another
  // hardware command.
  EXPECT_OK(xhci->RunSynchronously(0, xhci->DisableSlotCommand(*child_state, child_state)));
  EXPECT_EQ(held_slot_disable_count, 1u);

  // Hardware Disable Slot errors propagate to concurrent waiters and subsequent callers.
  const uint8_t err_slot = AllocateSlot();
  held_slot = err_slot;
  held_slot_disable_count = 0;
  xhci->SetDeviceInformation(err_slot, 2, std::nullopt);
  xhci->ScheduleTask(0, xhci->AddressDeviceCommand(err_slot, 2, std::nullopt, true));
  xhci->RunUntilIdle();
  fbl::RefPtr<DeviceState> err_state = xhci->GetDeviceState(err_slot - 1u);
  ASSERT_TRUE(err_state);

  auto err_first = std::make_shared<PromiseOutcome>();
  auto err_second = std::make_shared<PromiseOutcome>();
  xhci->ScheduleTask(
      0, xhci->DisableSlotCommand(*err_state, err_state).then(record_outcome(err_first)).box());
  xhci->ScheduleTask(
      0, xhci->DisableSlotCommand(*err_state, err_state).then(record_outcome(err_second)).box());
  xhci->RunUntilIdle();
  ASSERT_EQ(held_slot_disable_count, 1u);
  ASSERT_TRUE(held_disable_completer.has_value());
  EXPECT_FALSE(err_first->done);
  EXPECT_FALSE(err_second->done);

  held_disable_completer->complete_ok(&error_event);
  held_disable_completer.reset();
  xhci->RunUntilIdle();
  EXPECT_TRUE(err_first->done);
  EXPECT_STATUS(err_first->status, ZX_ERR_IO);
  EXPECT_TRUE(err_second->done);
  EXPECT_STATUS(err_second->status, ZX_ERR_IO);
  EXPECT_TRUE(err_state->slot_disabled_.signaled());
  EXPECT_NE(dcbaa[err_slot], 0u);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->DisableSlotCommand(*err_state, err_state)),
                ZX_ERR_IO);
  EXPECT_EQ(held_slot_disable_count, 1u);

  // SlotNotEnabledError clears dcbaa_[slot] and resolves both initiator and waiter with ZX_OK.
  CommandCompletionEvent slot_not_enabled_event;
  slot_not_enabled_event.set_CompletionCode(CommandCompletionEvent::SlotNotEnabledError);
  const uint8_t not_enabled_slot = AllocateSlot();
  held_slot = not_enabled_slot;
  held_slot_disable_count = 0;
  xhci->SetDeviceInformation(not_enabled_slot, 2, std::nullopt);
  xhci->ScheduleTask(0, xhci->AddressDeviceCommand(not_enabled_slot, 2, std::nullopt, true));
  xhci->RunUntilIdle();
  fbl::RefPtr<DeviceState> not_enabled_state = xhci->GetDeviceState(not_enabled_slot - 1u);
  ASSERT_TRUE(not_enabled_state);
  ASSERT_NE(dcbaa[not_enabled_slot], 0u);

  auto not_enabled_first = std::make_shared<PromiseOutcome>();
  auto not_enabled_second = std::make_shared<PromiseOutcome>();
  xhci->ScheduleTask(0, xhci->DisableSlotCommand(*not_enabled_state, not_enabled_state)
                            .then(record_outcome(not_enabled_first))
                            .box());
  xhci->ScheduleTask(0, xhci->DisableSlotCommand(*not_enabled_state, not_enabled_state)
                            .then(record_outcome(not_enabled_second))
                            .box());
  xhci->RunUntilIdle();
  ASSERT_EQ(held_slot_disable_count, 1u);
  ASSERT_TRUE(held_disable_completer.has_value());
  EXPECT_FALSE(not_enabled_first->done);
  EXPECT_FALSE(not_enabled_second->done);

  held_disable_completer->complete_ok(&slot_not_enabled_event);
  held_disable_completer.reset();
  xhci->RunUntilIdle();
  EXPECT_TRUE(not_enabled_first->done);
  EXPECT_OK(not_enabled_first->status);
  EXPECT_TRUE(not_enabled_second->done);
  EXPECT_OK(not_enabled_second->status);
  EXPECT_TRUE(not_enabled_state->slot_disabled_.signaled());
  EXPECT_EQ(dcbaa[not_enabled_slot], 0u);

  // Dropping an initiator promise while a concurrent waiter is queued triggers the fit::defer
  // cleanup: the waiter resolves with ZX_ERR_IO_NOT_PRESENT, slot_disabled_ signals, and
  // dcbaa_[slot] is left untouched.
  const uint8_t drop_slot = AllocateSlot();
  held_slot = drop_slot;
  held_slot_disable_count = 0;
  xhci->SetDeviceInformation(drop_slot, 2, std::nullopt);
  xhci->ScheduleTask(0, xhci->AddressDeviceCommand(drop_slot, 2, std::nullopt, true));
  xhci->RunUntilIdle();
  fbl::RefPtr<DeviceState> drop_state = xhci->GetDeviceState(drop_slot - 1u);
  ASSERT_TRUE(drop_state);
  const uint64_t drop_initial_dcbaa = dcbaa[drop_slot];
  ASSERT_NE(drop_initial_dcbaa, 0u);

  auto drop_waiter = std::make_shared<PromiseOutcome>();
  {
    auto dropped_initiator = xhci->DisableSlotCommand(*drop_state, drop_state);
    ASSERT_EQ(held_slot_disable_count, 1u);
    ASSERT_TRUE(held_disable_completer.has_value());
    xhci->ScheduleTask(
        0,
        xhci->DisableSlotCommand(*drop_state, drop_state).then(record_outcome(drop_waiter)).box());
    xhci->RunUntilIdle();
    EXPECT_FALSE(drop_waiter->done);
    EXPECT_FALSE(drop_state->slot_disabled_.signaled());
  }
  xhci->RunUntilIdle();
  EXPECT_TRUE(drop_waiter->done);
  EXPECT_STATUS(drop_waiter->status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(drop_state->slot_disabled_.signaled());
  EXPECT_EQ(dcbaa[drop_slot], drop_initial_dcbaa);
  held_disable_completer->complete_error(ZX_ERR_IO_NOT_PRESENT);
  held_disable_completer.reset();
  xhci->RunUntilIdle();

  // ResetHci() wakes any queued DisableSlotCommand waiter with ZX_ERR_IO_NOT_PRESENT.
  const uint8_t reset_slot = AllocateSlot();
  held_slot = reset_slot;
  held_slot_disable_count = 0;
  xhci->SetDeviceInformation(reset_slot, 2, std::nullopt);
  xhci->ScheduleTask(0, xhci->AddressDeviceCommand(reset_slot, 2, std::nullopt, true));
  xhci->RunUntilIdle();
  fbl::RefPtr<DeviceState> reset_state = xhci->GetDeviceState(reset_slot - 1u);
  ASSERT_TRUE(reset_state);

  auto reset_waiter = std::make_shared<PromiseOutcome>();
  xhci->ScheduleTask(0, xhci->DisableSlotCommand(*reset_state, reset_state));
  xhci->ScheduleTask(
      0,
      xhci->DisableSlotCommand(*reset_state, reset_state).then(record_outcome(reset_waiter)).box());
  xhci->RunUntilIdle();
  ASSERT_TRUE(held_disable_completer.has_value());
  EXPECT_FALSE(reset_waiter->done);

  reset_state->ResetHci();
  xhci->RunUntilIdle();
  EXPECT_TRUE(reset_waiter->done);
  EXPECT_STATUS(reset_waiter->status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(reset_state->slot_disabled_.signaled());
  held_disable_completer->complete_error(ZX_ERR_IO_NOT_PRESENT);
  held_disable_completer.reset();
  xhci->RunUntilIdle();

  // Once Shutdown(ZX_OK) sets !running_, halts the controller, and drains pending commands (before
  // StopDriver() calls ResetAllDevices()), an already in-flight DisableSlotCommand and its queued
  // waiter complete with ZX_ERR_IO_NOT_PRESENT (clearing dcbaa_[slot] once halted), while
  // DisableSlotCommand on an un-started slot takes the IsHaltedOrStopping() early-exit path
  // (clearing dcbaa_[slot], signaling slot_disabled_, and returning ZX_ERR_IO_NOT_PRESENT). Calling
  // DisableSlotCommand on an already completed DeviceState returns its cached status without
  // clobbering a reused dcbaa_[slot] entry.
  const uint8_t stop_slot = AllocateSlot();
  const uint8_t unstarted_slot = AllocateSlot();
  held_slot = 0;
  xhci->SetDeviceInformation(stop_slot, 2, std::nullopt);
  xhci->ScheduleTask(0, xhci->AddressDeviceCommand(stop_slot, 2, std::nullopt, true));
  xhci->SetDeviceInformation(unstarted_slot, 2, std::nullopt);
  xhci->ScheduleTask(0, xhci->AddressDeviceCommand(unstarted_slot, 2, std::nullopt, true));
  xhci->RunUntilIdle();
  fbl::RefPtr<DeviceState> stop_state = xhci->GetDeviceState(stop_slot - 1u);
  fbl::RefPtr<DeviceState> unstarted_state = xhci->GetDeviceState(unstarted_slot - 1u);
  ASSERT_TRUE(stop_state);
  ASSERT_TRUE(unstarted_state);
  ASSERT_NE(dcbaa[stop_slot], 0u);
  ASSERT_NE(dcbaa[unstarted_slot], 0u);

  // Stop intercepting command ring TRBs so stop_slot's Disable Slot stays pending in command_ring_
  // for Shutdown() to abort after halting the controller.
  SetDoorbellListener([](uint8_t, uint8_t) {});
  auto stop_waiter = std::make_shared<PromiseOutcome>();
  xhci->ScheduleTask(0, xhci->DisableSlotCommand(*stop_state, stop_state));
  xhci->ScheduleTask(
      0, xhci->DisableSlotCommand(*stop_state, stop_state).then(record_outcome(stop_waiter)).box());
  xhci->RunUntilIdle();
  EXPECT_FALSE(stop_waiter->done);

  xhci->Shutdown(ZX_OK);
  EXPECT_TRUE(stop_waiter->done);
  EXPECT_STATUS(stop_waiter->status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(stop_state->slot_disabled_.signaled());
  EXPECT_EQ(dcbaa[stop_slot], 0u);
  EXPECT_STATUS(
      xhci->RunSynchronously(0, xhci->DisableSlotCommand(*unstarted_state, unstarted_state)),
      ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(unstarted_state->slot_disabled_.signaled());
  EXPECT_EQ(dcbaa[unstarted_slot], 0u);

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());

  constexpr uint64_t kReusedSlotDcbaaSentinel = 0x12340000u;
  dcbaa[child_slot] = kReusedSlotDcbaaSentinel;
  EXPECT_OK(xhci->RunSynchronously(0, xhci->DisableSlotCommand(*child_state, child_state)));
  EXPECT_EQ(dcbaa[child_slot], kReusedSlotDcbaaSentinel);
  dcbaa[child_slot] = 0;

  // Reinitializing a completed DeviceState resets all slot-disable state, including slot_disabled_.
  {
    fbl::AutoLock _(&child_state->transaction_lock());
    EXPECT_TRUE(child_state->slot_disabled_.signaled());
    child_state->SetDeviceInformation(child_slot, 2, std::nullopt);
    EXPECT_FALSE(child_state->IsDisconnecting());
    EXPECT_FALSE(child_state->SlotDisableStatusLocked().has_value());
    EXPECT_FALSE(child_state->slot_disabled_.signaled());
    EXPECT_FALSE(child_state->ExchangeSlotDisableStarted());
  }
}

TEST_F(XhciMmioHarness, DeviceStateDestructorCompletesPendingRequests) {
  constexpr uint8_t kBulkInEp = 1u | 0x80u;
  UsbXhci* xhci = driver_test().driver();
  auto halt_ctrl = InstallHaltStatusControl();
  auto doorbell = InstallCommandDoorbellListener();

  auto run_subcase = [&](auto prepare_before_reset, int expected_disable_delta,
                         bool expect_port_slot_preserved) {
    const int before_disable_count = doorbell->disable_slot_count.load(std::memory_order_relaxed);
    const uint8_t slot = AllocateSlot();
    xhci->SetDeviceInformation(slot, 1, std::nullopt);
    ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1, std::nullopt, true)));
    const uint32_t dev_id = UsbXhci::SlotIdToDeviceId(slot);
    EnableEndpoint(dev_id, 1, /*is_in_endpoint=*/true);

    fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev_id);
    ASSERT_TRUE(state);
    auto halt_before_state = fit::defer([&halt_ctrl] { halt_ctrl->AllowHaltAfterReads(0); });
    DeviceState* raw_state = state.get();
    auto lock_free_in_cb = std::make_shared<std::atomic<bool>>(false);
    std::shared_ptr<RequestOutcome> ep0_outcome;
    std::shared_ptr<RequestOutcome> bulk_outcome;
    ASSERT_NO_FATAL_FAILURE(
        QueueTrackedEp0Request(slot, &ep0_outcome, nullptr, [raw_state, lock_free_in_cb] {
          lock_free_in_cb->store(IsMutexUnlocked(raw_state->transaction_lock()),
                                 std::memory_order_release);
        }));
    ASSERT_NO_FATAL_FAILURE(QueueTrackedSlotRequest(slot, kBulkInEp, &bulk_outcome));

    state = xhci->TakeDeviceState(dev_id);
    ASSERT_TRUE(state);
    prepare_before_reset(state);
    ASSERT_FALSE(HasFatalFailure());
    ASSERT_FALSE(ep0_outcome->completed.load(std::memory_order_acquire));
    ASSERT_FALSE(bulk_outcome->completed.load(std::memory_order_acquire));
    halt_before_state.cancel();
    state.reset();
    EXPECT_TRUE(ep0_outcome->completed.load(std::memory_order_acquire));
    EXPECT_STATUS(ep0_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(ep0_outcome->actual.load(std::memory_order_acquire), 0u);
    EXPECT_TRUE(lock_free_in_cb->load(std::memory_order_acquire));
    EXPECT_TRUE(bulk_outcome->completed.load(std::memory_order_acquire));
    EXPECT_STATUS(bulk_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(bulk_outcome->actual.load(std::memory_order_acquire), 0u);
    EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 0u);
    EXPECT_EQ(doorbell->disable_slot_count.load(std::memory_order_relaxed) - before_disable_count,
              expected_disable_delta);
    {
      fbl::AutoLock _(&xhci->port_state_mutex());
      EXPECT_EQ(xhci->GetPortState(1).slot_id, expect_port_slot_preserved ? slot : 0u);
    }
  };

  // 1. Halted controller with !Running() skips DisableSlot and drains rings.
  ASSERT_NO_FATAL_FAILURE(run_subcase(
      [&](const fbl::RefPtr<DeviceState>&) {
        halt_ctrl->AllowHaltAfterReads(0);
        xhci->SetRunningForTesting(false);
      },
      /*expected_disable_delta=*/0, /*expect_port_slot_preserved=*/true));
  xhci->SetRunningForTesting(true);
  halt_ctrl->AllowHaltAfterReads(HaltStatusControl::kHoldUnhalted);

  // 2. Synchronous DisableSlotCommand ZX_OK issues one DisableSlot and drains.
  ASSERT_NO_FATAL_FAILURE(run_subcase([](const fbl::RefPtr<DeviceState>&) {},
                                      /*expected_disable_delta=*/1,
                                      /*expect_port_slot_preserved=*/false));

  // 3. Asynchronous DisableSlotCommand ZX_OK avoids duplicate DisableSlot.
  ASSERT_NO_FATAL_FAILURE(run_subcase(
      [xhci](const fbl::RefPtr<DeviceState>& state) {
        ASSERT_OK(xhci->RunSynchronously(0, xhci->DisableSlotCommand(*state, state)));
      },
      /*expected_disable_delta=*/1, /*expect_port_slot_preserved=*/false));
}

TEST(XhciDeviceStateTest, ConstructorAssertsNonNullHci) {
  ASSERT_DEATH({ (void)fbl::MakeRefCounted<DeviceState>(0u, nullptr); }, "hci != nullptr");
}

TEST_F(XhciMmioHarness, SetDeviceInformationAssertsNoExistingHub) {
#if ZX_DEBUG_ASSERT_IMPLEMENTED
  UsbXhci* xhci = driver_test().driver();
  ASSERT_DEATH(
      {
        auto state = fbl::MakeRefCounted<DeviceState>(0u, xhci);
        fbl::AutoLock _(&state->transaction_lock());
        state->SetDeviceInformation(0, 1, HubInfo{});
        state->SetDeviceInformation(0, 1, std::nullopt);
      },
      "!hub_\\.has_value\\(\\)");
#else
  GTEST_SKIP() << "ZX_DEBUG_ASSERT is disabled.";
#endif
}

TEST_F(XhciMmioHarness, DeviceStateSlotZeroDestructorSkipsUsbStsReadAndDisableSlot) {
  UsbXhci* xhci = driver_test().driver();
  auto halt_ctrl = InstallHaltStatusControl(/*initial_unhalted_reads=*/10);
  auto doorbell = InstallCommandDoorbellListener();

  auto state = fbl::MakeRefCounted<DeviceState>(0u, xhci);
  const size_t reads_before = halt_ctrl->unhalted_reads_remaining();
  const int disables_before = doorbell->disable_slot_count.load(std::memory_order_relaxed);
  state.reset();
  EXPECT_EQ(halt_ctrl->unhalted_reads_remaining(), reads_before);
  EXPECT_EQ(doorbell->disable_slot_count.load(std::memory_order_relaxed), disables_before);
}

TEST_F(XhciMmioHarness, DeviceStateDestructorReleasesParentHubOutsideTransactionLock) {
  auto doorbell = InstallCommandDoorbellListener();
  ParentHubAndChild pair;
  ASSERT_NO_FATAL_FAILURE(
      SetupParentHubAndChild(/*address_child=*/true, /*take_child=*/true, &pair));
  pair.child_state.reset();
  EXPECT_TRUE(pair.hub_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(pair.hub_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(pair.hub_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_TRUE(pair.child_lock_unlocked->load(std::memory_order_acquire));
}

TEST_F(XhciMmioHarness, DeviceStateDestructorCompletesChildRequestsBeforeParentHubTeardown) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();
  auto next_seq = std::make_shared<std::atomic<int>>(0);
  auto child_seq = std::make_shared<std::atomic<int>>(0);
  auto hub_seq = std::make_shared<std::atomic<int>>(0);

  ParentHubAndChild pair;
  ASSERT_NO_FATAL_FAILURE(SetupParentHubAndChild(
      /*address_child=*/true, /*take_child=*/false, &pair, [next_seq, hub_seq] {
        hub_seq->store(next_seq->fetch_add(1, std::memory_order_acq_rel) + 1,
                       std::memory_order_release);
      }));
  const uint8_t child_slot = pair.child_state->GetSlot();
  std::shared_ptr<RequestOutcome> child_outcome;
  ASSERT_NO_FATAL_FAILURE(
      QueueTrackedEp0Request(child_slot, &child_outcome, nullptr, [next_seq, child_seq] {
        child_seq->store(next_seq->fetch_add(1, std::memory_order_acq_rel) + 1,
                         std::memory_order_release);
      }));
  pair.child_state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(child_slot));
  ASSERT_TRUE(pair.child_state);

  pair.child_state.reset();
  EXPECT_TRUE(child_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(child_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(child_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_TRUE(pair.hub_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(pair.hub_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(pair.hub_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_TRUE(pair.child_lock_unlocked->load(std::memory_order_acquire));
  EXPECT_EQ(child_seq->load(std::memory_order_acquire), 1);
  EXPECT_EQ(hub_seq->load(std::memory_order_acquire), 2);
}

TEST_F(XhciMmioHarness, DeviceStateResetHciReleasesParentHubOutsideTransactionLock) {
  auto doorbell = InstallCommandDoorbellListener();
  auto waiter_executor = std::make_shared<synchronous_executor::synchronous_executor>();
  auto waiter_status = std::make_shared<std::atomic<zx_status_t>>(ZX_OK);
  auto waiter_resolved_before_hub = std::make_shared<std::atomic<bool>>(false);
  fpromise::bridge<void, zx_status_t> waiter_bridge;
  waiter_executor->schedule_task(waiter_bridge.consumer.promise().then(
      [waiter_status](fpromise::result<void, zx_status_t>& result) {
        if (result.is_error()) {
          waiter_status->store(result.error(), std::memory_order_release);
        }
      }));
  waiter_executor->run_until_idle();

  ParentHubAndChild pair;
  ASSERT_NO_FATAL_FAILURE(SetupParentHubAndChild(
      /*address_child=*/true, /*take_child=*/true, &pair,
      [waiter_executor, waiter_status, waiter_resolved_before_hub] {
        waiter_executor->run_until_idle();
        waiter_resolved_before_hub->store(
            waiter_status->load(std::memory_order_acquire) == ZX_ERR_IO_NOT_PRESENT,
            std::memory_order_release);
      }));
  {
    fbl::AutoLock _(&pair.child_state->transaction_lock());
    pair.child_state->AddSlotDisableWaiterLocked(std::move(waiter_bridge.completer));
  }
  pair.child_state->ResetHci();
  EXPECT_TRUE(pair.hub_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(pair.hub_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(pair.hub_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_TRUE(pair.child_lock_unlocked->load(std::memory_order_acquire));
  EXPECT_TRUE(waiter_resolved_before_hub->load(std::memory_order_acquire));
  pair.child_state.reset();
}

TEST_F(XhciMmioHarness, AddressDeviceCommandReleasesReplacedParentHubOutsideTransactionLock) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();
  ParentHubAndChild pair;
  ASSERT_NO_FATAL_FAILURE(
      SetupParentHubAndChild(/*address_child=*/false, /*take_child=*/false, &pair));
  const uint8_t child_slot = pair.child_state->GetSlot();
  ASSERT_OK(
      xhci->RunSynchronously(0, xhci->AddressDeviceCommand(child_slot, 1, std::nullopt, true)));
  EXPECT_TRUE(pair.hub_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(pair.hub_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(pair.hub_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_TRUE(pair.child_lock_unlocked->load(std::memory_order_acquire));
  (void)xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(child_slot));
  pair.child_state.reset();
}

TEST_F(XhciMmioHarness, DeviceStateDestructorDropsPendingFidlRequestAndReleasesSharedContext) {
  UsbXhci* xhci = driver_test().driver();
  auto halt_ctrl = InstallHaltStatusControl();
  auto doorbell = InstallCommandDoorbellListener();

  auto sentinel = std::make_shared<int>(42);
  std::weak_ptr<int> weak_sentinel = sentinel;
  auto sentinel_expired_before_hub = std::make_shared<std::atomic<bool>>(false);
  ParentHubAndChild pair;
  ASSERT_NO_FATAL_FAILURE(SetupParentHubAndChild(
      /*address_child=*/true, /*take_child=*/false, &pair,
      [weak_sentinel, sentinel_expired_before_hub] {
        sentinel_expired_before_hub->store(weak_sentinel.expired(), std::memory_order_release);
      }));
  const uint32_t dev_id = UsbXhci::SlotIdToDeviceId(pair.child_state->GetSlot());

  usb::FidlRequest fidl_req(usb::EndpointType::CONTROL);
  fidl_req->defer_completion() = false;
  fidl_req->information()->control()->setup(
      fdescriptor::UsbSetup()
          .bm_request_type(kStandardDeviceIn)
          .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
          .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
          .w_length(0));
  fidl_req.add_shared_context(std::move(sentinel));

  Endpoint* ep0 = nullptr;
  {
    fbl::AutoLock _(&pair.child_state->transaction_lock());
    ep0 = &pair.child_state->GetEndpoint();
  }
  ASSERT_TRUE(ep0->QueueRequestOnState(*pair.child_state, std::move(fidl_req)));
  pair.child_state = xhci->TakeDeviceState(dev_id);
  ASSERT_TRUE(pair.child_state);
  EXPECT_FALSE(weak_sentinel.expired());

  halt_ctrl->AllowHaltAfterReads(0);
  {
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    xhci->SetRunningForTesting(false);
    pair.child_state.reset();
  }
  EXPECT_TRUE(weak_sentinel.expired());
  EXPECT_TRUE(pair.hub_outcome->completed.load(std::memory_order_acquire));
  EXPECT_TRUE(sentinel_expired_before_hub->load(std::memory_order_acquire));
}

TEST_F(XhciMmioHarness, DeviceStateDestructorQuarantinesDmaWhenUnhaltedAndReleasesOnHalt) {
  UsbXhci* xhci = driver_test().driver();
  auto halt_ctrl = InstallHaltStatusControl();
  auto doorbell = InstallCommandDoorbellListener();

  auto allocate_addressed_state =
      [&](uint8_t port) -> std::pair<uint8_t, fbl::RefPtr<DeviceState>> {
    doorbell->fail_disable_slot_id.store(0, std::memory_order_release);
    doorbell->not_present_slot.store(0, std::memory_order_release);
    const uint8_t slot = AllocateSlot();
    xhci->SetDeviceInformation(slot, port, std::nullopt);
    EXPECT_OK(
        xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, port, std::nullopt, true)));
    return {slot, xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(slot))};
  };

  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 0u);

  // 1. Running(), unhalted, DisableSlot fails with completion error.
  {
    auto [slot, state] = allocate_addressed_state(1);
    ASSERT_TRUE(state);
    doorbell->fail_disable_slot_id.store(slot, std::memory_order_release);
    state.reset();
  }
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 2u);

  // 2. Running(), unhalted, DisableSlot aborts with ZX_ERR_IO_NOT_PRESENT.
  {
    auto [slot, state] = allocate_addressed_state(2);
    ASSERT_TRUE(state);
    doorbell->not_present_slot.store(slot, std::memory_order_release);
    state.reset();
  }
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 4u);

  // 3. need_disable == true, !Running(), unhalted (halt check independent of
  //    need_disable).
  {
    fbl::RefPtr<DeviceState> state = allocate_addressed_state(3).second;
    ASSERT_TRUE(state);
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    xhci->SetRunningForTesting(false);
    state.reset();
  }
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 6u);

  // 4. Async DisableSlot started (!need_disable) without completion while
  //    unhalted; a subsequent Success completion leaves its DMA quarantined.
  auto late_disable_status = std::make_shared<std::optional<zx_status_t>>();
  {
    fbl::RefPtr<DeviceState> state = allocate_addressed_state(4).second;
    ASSERT_TRUE(state);
    bool complete_with_success = false;
    auto release_hold = fit::defer([&] {
      auto pending = xhci->GetCommandRing()->TakePendingTRBs();
      size_t pending_count = 0;
      size_t disable_slot_count = 0;
      for (auto& cmd : pending) {
        ++pending_count;
        if (cmd.trb && Control::FromTRB(cmd.trb).Type() == Control::DisableSlot) {
          ++disable_slot_count;
        }
        if (cmd.completer.has_value()) {
          if (complete_with_success) {
            cmd.completer->complete_ok(&doorbell->success_event);
          } else {
            cmd.completer->complete_error(ZX_ERR_IO_NOT_PRESENT);
          }
        }
      }
      if (doorbell->command_queued.signaled()) {
        EXPECT_EQ(pending_count, 1u);
        EXPECT_EQ(disable_slot_count, 1u);
      }
      xhci->RunUntilIdle();
    });
    auto hold = HoldCommands(doorbell);
    // Omit keep_alive so state.reset() runs ~DeviceState() while DisableSlot is
    // still in flight.
    xhci->ScheduleTask(
        0, xhci->DisableSlotCommand(*state)
               .then([late_disable_status](fpromise::result<void, zx_status_t>& result) {
                 *late_disable_status = result.is_ok() ? ZX_OK : result.error();
                 return result;
               })
               .box());
    xhci->RunUntilIdle();
    ASSERT_TRUE(doorbell->command_queued.signaled());
    state.reset();
    EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 8u);
    complete_with_success = true;
  }
  ASSERT_TRUE(late_disable_status->has_value());
  EXPECT_OK(late_disable_status->value());
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 8u);

  // 5. Async DisableSlot failing with non-OK while unhalted quarantines.
  {
    auto [slot, state] = allocate_addressed_state(1);
    ASSERT_TRUE(state);
    doorbell->fail_disable_slot_id.store(slot, std::memory_order_release);
    EXPECT_STATUS(xhci->RunSynchronously(0, xhci->DisableSlotCommand(*state, state)), ZX_ERR_IO);
    state.reset();
  }
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 10u);

  // 6. Draining while HCHalted == 0 leaves quarantined DMA pinned.
  xhci->AbortPendingCommands();
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 10u);

  // 7. Sync DisableSlot ZX_OK while unhalted skips quarantine.
  {
    fbl::RefPtr<DeviceState> state = allocate_addressed_state(2).second;
    ASSERT_TRUE(state);
    state.reset();
  }
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 10u);

  // 8. Async DisableSlot ZX_OK while unhalted skips quarantine.
  {
    fbl::RefPtr<DeviceState> state = allocate_addressed_state(3).second;
    ASSERT_TRUE(state);
    EXPECT_OK(xhci->RunSynchronously(0, xhci->DisableSlotCommand(*state, state)));
    state.reset();
  }
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 10u);

  // Pre-allocate before halting because AddressDeviceCommand rejects halted.
  fbl::RefPtr<DeviceState> halted_state = allocate_addressed_state(4).second;
  ASSERT_TRUE(halted_state);

  // 9. Destruction while halted (even with !Running()) skips quarantine
  //    without calling QuarantineDeviceStateDma(), so existing 10 entries stay
  //    pinned until DrainPendingOnce() runs below.
  halt_ctrl->AllowHaltAfterReads(0);
  {
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    xhci->SetRunningForTesting(false);
    halted_state.reset();
  }
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 10u);

  // 10. Once hardware reports HCHalted == 1, draining releases quarantined DMA.
  xhci->AbortPendingCommands();
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 0u);
}

TEST_F(XhciMmioHarness, DeviceStateDestructorQuarantinesPendingRequestsAndVmosWhenUnhalted) {
  UsbXhci* xhci = driver_test().driver();
  auto halt_ctrl = InstallHaltStatusControl();
  auto doorbell = InstallCommandDoorbellListener();

  const uint64_t pmo_baseline = GetBtiPmoCount();

  const uint8_t slot = AllocateSlot();
  xhci->SetDeviceInformation(slot, 1, std::nullopt);
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1, std::nullopt, true)));

  std::shared_ptr<RequestOutcome> req_outcome;
  ASSERT_NO_FATAL_FAILURE(QueueTrackedEp0Request(slot, &req_outcome));

  // Take DeviceState before binding an Endpoint FIDL client to EP0 so
  // GetDeviceState() returns nullptr during Connect() and binding_refs_
  // does not retain another RefPtr to state.
  fbl::RefPtr<DeviceState> state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(slot));
  ASSERT_TRUE(state);

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> ep_client;
  ASSERT_NO_FATAL_FAILURE(ConnectAndRegisterEp0Vmo(state, &ep_client));
  const uint64_t pmo_with_vmo = GetBtiPmoCount();
  EXPECT_EQ(pmo_with_vmo, pmo_baseline + 1u);

  // Omitting binding_state keeps the Endpoint binding live across
  // ~DeviceState(), so the registered-VMO path exercised here is defense in
  // depth (in production EndpointServer::OnUnbound() runs first, leaving
  // unregistered_in_flight_vmos_ for in-flight VMOs).
  // Destroy DeviceState while !Running() and unhalted: contexts (2), Banjo
  // request (1), and registered VMO (1, sole BTI pin holder) stay quarantined.
  {
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    xhci->SetRunningForTesting(false);
    state.reset();
  }
  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] { ep_client = {}; }));
  driver_test().runtime().RunUntilIdle();
  EXPECT_FALSE(req_outcome->completed.load(std::memory_order_acquire));
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 4u);
  EXPECT_EQ(GetBtiPmoCount(), pmo_with_vmo);

  // Halting and draining unpins the registered VMO and completes the Banjo
  // request with ZX_ERR_IO_NOT_PRESENT.
  halt_ctrl->AllowHaltAfterReads(0);
  xhci->AbortPendingCommands();
  EXPECT_TRUE(req_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(req_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(req_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 0u);
  EXPECT_EQ(GetBtiPmoCount(), pmo_baseline);
}

TEST_F(XhciMmioHarness, DeviceStateDestructorSlotZeroAndSingleCategoryQuarantineEdges) {
  UsbXhci* xhci = driver_test().driver();
  auto halt_ctrl = InstallHaltStatusControl();
  auto doorbell = InstallCommandDoorbellListener();

  const uint64_t pmo_baseline = GetBtiPmoCount();

  // 1. Unassigned slot == 0 with a registered VMO skips quarantine and unpins
  //    immediately even while !Running() and unhalted.
  {
    auto slot0_state = fbl::MakeRefCounted<DeviceState>(0, xhci);
    fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> ep_client;
    ASSERT_NO_FATAL_FAILURE(ConnectAndRegisterEp0Vmo(slot0_state, &ep_client));
    EXPECT_EQ(GetBtiPmoCount(), pmo_baseline + 1u);
    {
      auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
      xhci->SetRunningForTesting(false);
      slot0_state.reset();
    }
    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] { ep_client = {}; }));
    driver_test().runtime().RunUntilIdle();
    EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 0u);
    EXPECT_EQ(GetBtiPmoCount(), pmo_baseline);
  }

  // 2. Unaddressed slot != 0 with only a registered VMO (no contexts, rings, or
  //    requests) still quarantines that VMO and keeps its BTI PMO pinned.
  {
    const uint8_t vmo_slot = AllocateSlot();
    xhci->SetDeviceInformation(vmo_slot, 1, std::nullopt);
    fbl::RefPtr<DeviceState> vmo_state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(vmo_slot));
    ASSERT_TRUE(vmo_state);
    fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> ep_client;
    ASSERT_NO_FATAL_FAILURE(ConnectAndRegisterEp0Vmo(vmo_state, &ep_client));
    EXPECT_EQ(GetBtiPmoCount(), pmo_baseline + 1u);
    {
      auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
      xhci->SetRunningForTesting(false);
      vmo_state.reset();
    }
    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] { ep_client = {}; }));
    driver_test().runtime().RunUntilIdle();
    EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 1u);
    EXPECT_EQ(GetBtiPmoCount(), pmo_baseline + 1u);
  }

  // 3. Unaddressed slot != 0 with only a pending Banjo request (no contexts,
  //    stub ring adds 0 buffers, no VMOs) still quarantines the request.
  std::shared_ptr<RequestOutcome> req_only_outcome;
  {
    const uint8_t req_slot = AllocateSlot();
    xhci->SetDeviceInformation(req_slot, 1, std::nullopt);
    {
      fbl::RefPtr<DeviceState> req_state =
          xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(req_slot));
      ASSERT_TRUE(req_state);
      fbl::AutoLock _(&req_state->transaction_lock());
      ASSERT_OK(req_state->GetEndpoint().Init(&xhci->interrupter(0).ring(), nullptr));
    }
    ASSERT_NO_FATAL_FAILURE(QueueTrackedEp0Request(req_slot, &req_only_outcome));
    fbl::RefPtr<DeviceState> req_state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(req_slot));
    ASSERT_TRUE(req_state);
    {
      auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
      xhci->SetRunningForTesting(false);
      req_state.reset();
    }
    EXPECT_FALSE(req_only_outcome->completed.load(std::memory_order_acquire));
    EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 2u);
  }

  // 4. Unaddressed slot != 0 with no resources returns early on dma.empty()
  //    without logging or re-reading USBSTS (Read #2 would see HCHalted == 1
  //    and release subcases 2-3 before the final drain checks them).
  {
    const uint8_t empty_slot = AllocateSlot();
    xhci->SetDeviceInformation(empty_slot, 1, std::nullopt);
    fbl::RefPtr<DeviceState> empty_state =
        xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(empty_slot));
    ASSERT_TRUE(empty_state);
    halt_ctrl->AllowHaltAfterReads(1);
    {
      auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
      xhci->SetRunningForTesting(false);
      empty_state.reset();
    }
    EXPECT_FALSE(req_only_outcome->completed.load(std::memory_order_acquire));
    EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 2u);
    EXPECT_EQ(GetBtiPmoCount(), pmo_baseline + 1u);
  }

  // Halting and draining releases both the VMO and request from subcases 2-3.
  halt_ctrl->AllowHaltAfterReads(0);
  xhci->AbortPendingCommands();
  EXPECT_TRUE(req_only_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(req_only_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(req_only_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 0u);
  EXPECT_EQ(GetBtiPmoCount(), pmo_baseline);
}

TEST_F(XhciMmioHarness, QuarantineDeviceStateDmaReleasesImmediatelyIfHaltedConcurrently) {
  UsbXhci* xhci = driver_test().driver();
  auto halt_ctrl = InstallHaltStatusControl();
  auto doorbell = InstallCommandDoorbellListener();

  const uint8_t slot = AllocateSlot();
  xhci->SetDeviceInformation(slot, 1, std::nullopt);
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1, std::nullopt, true)));

  std::shared_ptr<RequestOutcome> req_outcome;
  ASSERT_NO_FATAL_FAILURE(QueueTrackedEp0Request(slot, &req_outcome));

  fbl::RefPtr<DeviceState> state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(slot));
  ASSERT_TRUE(state);

  {
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    xhci->SetRunningForTesting(false);
    // Read #1 in ~DeviceState() sees HCHalted == 0 and quarantines DMA; Read #2
    // inside QuarantineDeviceStateDma() sees HCHalted == 1 and drains at once.
    halt_ctrl->AllowHaltAfterReads(1);
    state.reset();
  }
  EXPECT_TRUE(req_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(req_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(req_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 0u);
}

TEST_F(XhciMmioHarness,
       DeviceStateDestructorQuarantinesFidlRequestWithUnregisteredVmoAndHaltReleases) {
  UsbXhci* xhci = driver_test().driver();
  auto halt_ctrl = InstallHaltStatusControl();
  auto doorbell = InstallCommandDoorbellListener();

  const uint64_t pmo_baseline = GetBtiPmoCount();

  const uint8_t slot = AllocateSlot();
  xhci->SetDeviceInformation(slot, 1, std::nullopt);
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1, std::nullopt, true)));

  const uint32_t page_size = zx_system_get_page_size();
  ASSERT_LE(page_size, static_cast<uint32_t>(UINT16_MAX));
  fbl::RefPtr<DeviceState> ep_state = xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(slot));
  ASSERT_TRUE(ep_state);
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> ep_client;
  ASSERT_NO_FATAL_FAILURE(ConnectAndRegisterEp0Vmo(ep_state, &ep_client, ep_state));
  ep_state.reset();
  const uint64_t pmo_with_vmo = GetBtiPmoCount();
  EXPECT_EQ(pmo_with_vmo, pmo_baseline + 1u);

  EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] {
    std::vector<fuchsia_hardware_usb_request::Request> requests;
    requests.emplace_back()
        .defer_completion(false)
        .information(fuchsia_hardware_usb_request::RequestInfo::WithControl(
            fuchsia_hardware_usb_request::ControlRequestInfo().setup(
                fdescriptor::UsbSetup()
                    .bm_request_type(kStandardDeviceIn)
                    .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                    .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                    .w_length(static_cast<uint16_t>(page_size)))))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(page_size)
        .vmo_id(1);
    auto queue_res = ep_client->QueueRequests(std::move(requests));
    ASSERT_TRUE(queue_res.is_ok());

    auto unreg_res = ep_client->UnregisterVmos({std::vector<uint64_t>{1}});
    ASSERT_TRUE(unreg_res.is_ok());
    EXPECT_TRUE(unreg_res->failed_vmo_ids().empty());
    EXPECT_TRUE(unreg_res->errors().empty());
  }));
  ASSERT_FALSE(HasFatalFailure());
  EXPECT_EQ(GetBtiPmoCount(), pmo_with_vmo);

  {
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    xhci->SetRunningForTesting(false);
    // Unbind ep_client while !Running() so OnUnbound() clears binding_refs_
    // (registered_vmos_ is already empty) without cancelling the pending
    // FidlRequest (whose shared VMO context keeps VMO 1 pinned).
    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([&] { ep_client = {}; }));
    driver_test().runtime().RunUntilIdle();
    EXPECT_EQ(GetBtiPmoCount(), pmo_with_vmo);

    // Destroy DeviceState while !Running() and unhalted: the two context
    // buffers, pending FidlRequest, and promoted unregistered-in-flight VMO
    // token (4 entries total; the stub TransferRing contributes 0 ring buffers)
    // stay quarantined while VMO 1 stays pinned after ~EndpointServer().
    fbl::RefPtr<DeviceState> state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(slot));
    ASSERT_TRUE(state);
    state.reset();
    EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 4u);
    EXPECT_EQ(GetBtiPmoCount(), pmo_with_vmo);
  }

  // Halting and draining releases the quarantined contexts, FidlRequest, and
  // VMO token (after ~EndpointServer()) and unpins VMO 1.
  halt_ctrl->AllowHaltAfterReads(0);
  xhci->AbortPendingCommands();
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 0u);
  EXPECT_EQ(GetBtiPmoCount(), pmo_baseline);
}

TEST_F(XhciMmioHarness, DrainUntilQuiescentPumpsInterruptersAfterReleasingQuarantinedRequests) {
  UsbXhci* xhci = driver_test().driver();
  auto halt_ctrl = InstallHaltStatusControl();
  auto doorbell = InstallCommandDoorbellListener();

  const uint8_t slot = AllocateSlot();
  xhci->SetDeviceInformation(slot, 1, std::nullopt);
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1, std::nullopt, true)));

  auto quarantined_in_cb = std::make_shared<std::atomic<size_t>>(1);
  auto followup_ran = std::make_shared<std::atomic<bool>>(false);
  std::shared_ptr<RequestOutcome> req_outcome;
  ASSERT_NO_FATAL_FAILURE(
      QueueTrackedEp0Request(slot, &req_outcome, nullptr, [xhci, quarantined_in_cb, followup_ran] {
        // Acquiring quarantine_lock_ here proves release unlocked it before
        // invoking Banjo completion callbacks.
        quarantined_in_cb->store(xhci->QuarantinedEntryCountForTesting(),
                                 std::memory_order_release);
        xhci->ScheduleTask(
            0, fpromise::make_promise([followup_ran] -> fpromise::result<void, zx_status_t> {
              followup_ran->store(true, std::memory_order_release);
              return fpromise::ok();
            }));
      }));

  fbl::RefPtr<DeviceState> state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(slot));
  ASSERT_TRUE(state);
  {
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    xhci->SetRunningForTesting(false);
    state.reset();
  }
  ASSERT_FALSE(req_outcome->completed.load(std::memory_order_acquire));
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 3u);

  // A single DrainUntilQuiescent() pass with empty command and active transfer
  // rings must propagate ReleaseQuarantinedDeviceStateDma()'s return value so
  // the while loop pumps the follow-up task scheduled by the Banjo callback.
  halt_ctrl->AllowHaltAfterReads(0);
  xhci->DrainUntilQuiescentForTesting();
  EXPECT_TRUE(req_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(req_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(req_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_EQ(quarantined_in_cb->load(std::memory_order_acquire), 0u);
  EXPECT_TRUE(followup_ran->load(std::memory_order_acquire));
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 0u);
}

TEST_F(XhciMmioHarness, DeviceStateDestructorQuarantinesChildBeforeParentHubTeardown) {
  UsbXhci* xhci = driver_test().driver();
  auto halt_ctrl = InstallHaltStatusControl();
  auto doorbell = InstallCommandDoorbellListener();

  auto child_completed = std::make_shared<std::atomic<bool>>(false);
  auto quarantined_in_hub_cb = std::make_shared<std::atomic<size_t>>(0);
  auto child_completed_in_hub_cb = std::make_shared<std::atomic<bool>>(true);
  ParentHubAndChild pair;
  ASSERT_NO_FATAL_FAILURE(SetupParentHubAndChild(
      /*address_child=*/true, /*take_child=*/false, &pair,
      [xhci, child_completed, quarantined_in_hub_cb, child_completed_in_hub_cb] {
        quarantined_in_hub_cb->store(xhci->QuarantinedEntryCountForTesting(),
                                     std::memory_order_release);
        child_completed_in_hub_cb->store(child_completed->load(std::memory_order_acquire),
                                         std::memory_order_release);
      }));
  const uint8_t child_slot = pair.child_state->GetSlot();
  std::shared_ptr<RequestOutcome> child_outcome;
  ASSERT_NO_FATAL_FAILURE(QueueTrackedEp0Request(
      child_slot, &child_outcome, nullptr,
      [child_completed] { child_completed->store(true, std::memory_order_release); }));
  pair.child_state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(child_slot));
  ASSERT_TRUE(pair.child_state);

  // Reads #1 (child ~DeviceState) and #2 (QuarantineDeviceStateDma re-check)
  // observe HCHalted == 0; Read #3 (parent_hub ~DeviceState) observes
  // HCHalted == 1 so the hub completes inline after child DMA is quarantined.
  {
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    xhci->SetRunningForTesting(false);
    halt_ctrl->AllowHaltAfterReads(2);
    pair.child_state.reset();
  }
  EXPECT_TRUE(pair.hub_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(pair.hub_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(pair.hub_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_TRUE(pair.child_lock_unlocked->load(std::memory_order_acquire));
  EXPECT_EQ(quarantined_in_hub_cb->load(std::memory_order_acquire), 3u);
  EXPECT_FALSE(child_completed_in_hub_cb->load(std::memory_order_acquire));
  EXPECT_FALSE(child_outcome->completed.load(std::memory_order_acquire));
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 3u);

  xhci->AbortPendingCommands();
  EXPECT_TRUE(child_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(child_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(child_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 0u);
}

TEST_F(XhciMmioHarness, StopHaltsAndReleasesQuarantinedDmaAfterDeviceStatesTaken) {
  UsbXhci* xhci = driver_test().driver();
  auto halt_ctrl = InstallHaltStatusControl();
  auto doorbell = InstallCommandDoorbellListener();

  const uint8_t slot = AllocateSlot();
  xhci->SetDeviceInformation(slot, 1, std::nullopt);
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1, std::nullopt, true)));

  std::shared_ptr<RequestOutcome> req_outcome;
  ASSERT_NO_FATAL_FAILURE(QueueTrackedEp0Request(slot, &req_outcome));
  fbl::RefPtr<DeviceState> state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(slot));
  ASSERT_TRUE(state);
  {
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    xhci->SetRunningForTesting(false);
    state.reset();
  }
  ASSERT_FALSE(req_outcome->completed.load(std::memory_order_acquire));
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 3u);

  // Clearing device_state_ while DMA remains quarantined must still make
  // Stop() wait for halt and release the quarantined request.
  {
    const fbl::Array<fbl::RefPtr<DeviceState>> taken = xhci->TakeAllDeviceStates();
    ASSERT_FALSE(taken.empty());
  }
  ASSERT_FALSE(xhci->HasDeviceState());
  const uint32_t wait_entries_before = xhci->HaltWaitEntriesForTesting();
  halt_ctrl->AllowHaltAfterReads(0);
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  EXPECT_EQ(xhci->HaltWaitEntriesForTesting(), wait_entries_before + 1u);
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 0u);
  EXPECT_TRUE(req_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(req_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(req_outcome->actual.load(std::memory_order_acquire), 0u);
}

TEST_F(XhciMmioHarness, StopReDrainsQuarantinedDmaBeforeDdkShutdownOnLateHalt) {
  UsbXhci* xhci = driver_test().driver();
  auto halt_ctrl = InstallHaltStatusControl();
  auto doorbell = InstallCommandDoorbellListener();

  const uint8_t slot = AllocateSlot();
  xhci->SetDeviceInformation(slot, 1, std::nullopt);
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1, std::nullopt, true)));

  auto ddk_shutting_down_in_cb = std::make_shared<std::atomic<bool>>(true);
  std::shared_ptr<RequestOutcome> req_outcome;
  ASSERT_NO_FATAL_FAILURE(
      QueueTrackedEp0Request(slot, &req_outcome, nullptr, [xhci, ddk_shutting_down_in_cb] {
        ddk_shutting_down_in_cb->store(xhci->IsDdkInteractionShuttingDownForTesting(),
                                       std::memory_order_release);
      }));
  fbl::RefPtr<DeviceState> state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(slot));
  ASSERT_TRUE(state);
  {
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    xhci->SetRunningForTesting(false);
    state.reset();
  }
  ASSERT_FALSE(req_outcome->completed.load(std::memory_order_acquire));
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 3u);

  {
    const fbl::Array<fbl::RefPtr<DeviceState>> taken = xhci->TakeAllDeviceStates();
    ASSERT_FALSE(taken.empty());
  }
  ASSERT_FALSE(xhci->HasDeviceState());

  // Reads #1-#2 exit WaitForControllerHalt() immediately unhalted; read #3
  // makes the first DrainUntilQuiescent() skip release; read #4 passes
  // AssertControllerHaltedOrTerminate(), so the pre-DDK-shutdown re-drain must
  // complete the quarantined request before ShutdownDdkInteractionDispatcher().
  xhci->SetHaltTimeoutForTesting(zx::duration(0));
  halt_ctrl->AllowHaltAfterReads(3);
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  EXPECT_TRUE(req_outcome->completed.load(std::memory_order_acquire));
  EXPECT_FALSE(ddk_shutting_down_in_cb->load(std::memory_order_acquire));
  EXPECT_STATUS(req_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(req_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 0u);
}

TEST_F(XhciMmioHarness, DeviceStateDestructorAfterUsbXhciDestroyedSkipsHciAccess) {
  constexpr uint8_t kBulkInEp = 1u | 0x80u;
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  const uint8_t slot = AllocateSlot();
  xhci->SetDeviceInformation(slot, 1, std::nullopt);
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1, std::nullopt, true)));
  EnableEndpoint(UsbXhci::SlotIdToDeviceId(slot), 1, /*is_in_endpoint=*/true);

  std::shared_ptr<RequestOutcome> ep0_outcome;
  std::shared_ptr<RequestOutcome> bulk_outcome;
  ASSERT_NO_FATAL_FAILURE(QueueTrackedEp0Request(slot, &ep0_outcome));
  ASSERT_NO_FATAL_FAILURE(QueueTrackedSlotRequest(slot, kBulkInEp, &bulk_outcome));

  // Prepare a second DeviceState kept in device_state_ across teardown to
  // verify FinalizeTeardown() clears alive_token_ before TakeAllDeviceStates().
  const uint8_t owned_slot = AllocateSlot();
  xhci->SetDeviceInformation(owned_slot, 2, std::nullopt);
  ASSERT_OK(
      xhci->RunSynchronously(0, xhci->AddressDeviceCommand(owned_slot, 2, std::nullopt, true)));
  std::shared_ptr<const std::atomic<bool>> alive_token = xhci->alive_token();
  ASSERT_TRUE(alive_token);
  EXPECT_TRUE(alive_token->load(std::memory_order_acquire));
  auto alive_seen_during_finalize = std::make_shared<std::atomic<bool>>(true);
  std::shared_ptr<RequestOutcome> owned_outcome;
  ASSERT_NO_FATAL_FAILURE(QueueTrackedEp0Request(
      owned_slot, &owned_outcome, nullptr, [alive_token, alive_seen_during_finalize] {
        alive_seen_during_finalize->store(alive_token->load(std::memory_order_acquire),
                                          std::memory_order_release);
      }));
  fbl::RefPtr<DeviceState> owned_state =
      xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(owned_slot));
  ASSERT_TRUE(owned_state);

  // Also park a third DeviceState inside a suspended interrupter-0 promise
  // (keeping its completer alive outside command_ring_) so FinalizeTeardown()
  // drops it during interrupters_.reset() and verifies alive_token_ is already
  // false before interrupters_.reset().
  const uint8_t interrupter_slot = AllocateSlot();
  xhci->SetDeviceInformation(interrupter_slot, 3, std::nullopt);
  ASSERT_OK(xhci->RunSynchronously(
      0, xhci->AddressDeviceCommand(interrupter_slot, 3, std::nullopt, true)));
  auto alive_seen_during_interrupter_reset = std::make_shared<std::atomic<bool>>(true);
  std::shared_ptr<RequestOutcome> interrupter_outcome;
  ASSERT_NO_FATAL_FAILURE(QueueTrackedEp0Request(
      interrupter_slot, &interrupter_outcome, nullptr,
      [alive_token, alive_seen_during_interrupter_reset] {
        alive_seen_during_interrupter_reset->store(alive_token->load(std::memory_order_acquire),
                                                   std::memory_order_release);
      }));
  fbl::RefPtr<DeviceState> interrupter_state =
      xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(interrupter_slot));
  ASSERT_TRUE(interrupter_state);
  fpromise::bridge<void, zx_status_t> interrupter_bridge;
  xhci->ScheduleTask(
      0, interrupter_bridge.consumer.promise().then(
             [state = std::move(interrupter_state)](const fpromise::result<void, zx_status_t>&)
                 -> fpromise::result<void, zx_status_t> { return fpromise::ok(); }));

  // Keep an external reference with need_disable == true across StopDriver() +
  // ShutdownAndDestroyDriver() so ~DeviceState() runs after ~UsbXhci() returns.
  fbl::RefPtr<DeviceState> external_state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(slot));
  ASSERT_TRUE(external_state);
  EXPECT_EQ(external_state->GetSlot(), slot);

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  ASSERT_FALSE(interrupter_outcome->completed.load(std::memory_order_acquire));
  // Re-attach owned_state after StopDriver() so FinalizeTeardown() drops it
  // during TakeAllDeviceStates().
  xhci->SetDeviceState(UsbXhci::SlotIdToDeviceId(owned_slot), std::move(owned_state));
  driver_test().ShutdownAndDestroyDriver();
  EXPECT_FALSE(alive_token->load(std::memory_order_acquire));
  EXPECT_TRUE(owned_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(owned_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(owned_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_FALSE(alive_seen_during_finalize->load(std::memory_order_acquire));
  EXPECT_TRUE(interrupter_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(interrupter_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(interrupter_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_FALSE(alive_seen_during_interrupter_reset->load(std::memory_order_acquire));
  ASSERT_FALSE(ep0_outcome->completed.load(std::memory_order_acquire));
  ASSERT_FALSE(bulk_outcome->completed.load(std::memory_order_acquire));

  // ASan oracle: any dereference of destroyed hci_ during ~DeviceState()
  // faults here, and draining pending_trbs_ completes both requests before
  // ~TransferRing().
  external_state.reset();
  EXPECT_TRUE(ep0_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(ep0_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(ep0_outcome->actual.load(std::memory_order_acquire), 0u);
  EXPECT_TRUE(bulk_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(bulk_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(bulk_outcome->actual.load(std::memory_order_acquire), 0u);
}

TEST_F(XhciMmioHarness, DeviceStateDestructorAfterUsbXhciDestroyedCompletesPendingControlSafely) {
  UsbXhci* xhci = driver_test().driver();
  const uint8_t slot = AllocateSlot();
  const uint32_t dev_id = UsbXhci::SlotIdToDeviceId(slot);
  {
    auto doorbell = InstallCommandDoorbellListener();
    xhci->SetDeviceInformation(slot, 1, std::nullopt);
    ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, 1, std::nullopt, true)));
  }

  auto ep0_doorbell_rung = std::make_shared<std::atomic<bool>>(false);
  SetDoorbellListener([slot, ep0_doorbell_rung](uint8_t db, uint8_t target) {
    if (db == slot && target == 1) {
      ep0_doorbell_rung->store(true, std::memory_order_release);
    }
  });

  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);
  fidl::Client<fuchsia_hardware_usb_hci::UsbHci> hci_client(
      std::move(*hci_client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  auto control_done = std::make_shared<std::atomic<bool>>(false);
  hci_client
      ->Control({{
          .device_id = dev_id,
          .setup = fdescriptor::UsbSetup()
                       .bm_request_type(kStandardDeviceIn)
                       .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                       .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                       .w_index(0)
                       .w_length(0),
          .write = {},
      }})
      .ThenExactlyOnce([control_done](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::Control>&) {
        control_done->store(true, std::memory_order_release);
      });
  driver_test().runtime().RunUntil(
      [&] { return ep0_doorbell_rung->load(std::memory_order_acquire); });
  ASSERT_FALSE(control_done->load(std::memory_order_acquire));

  fbl::RefPtr<DeviceState> external_state = xhci->TakeDeviceState(dev_id);
  ASSERT_TRUE(external_state);
  stopped_ = true;
  ASSERT_OK(driver_test().StopDriver());
  driver_test().ShutdownAndDestroyDriver();
  hci_client = {};
  ASSERT_FALSE(fdf::Logger::HasGlobalInstance());

  // CompleteAbortedRequests() invokes UsbXhci::Control()'s completion callback
  // after ~DriverBase2() cleared the global logger.
  external_state.reset();
}

// All tests in DcbaaGuardTest drive doorbell 0 synchronously on the foreground
// test thread (no background worker threads or ConnectDevice() calls), so
// fixture callback state needs no cross-thread synchronization.
class DcbaaGuardTest : public XhciMmioHarness {
 public:
  void SetUp() override {
    XhciMmioHarness::SetUp();
    dcbaa_ = GetDcbaa();
    ASSERT_NE(dcbaa_, nullptr);
    success_event_.set_CompletionCode(CommandCompletionEvent::Success);
    not_enabled_event_.set_CompletionCode(CommandCompletionEvent::SlotNotEnabledError);
    error_event_.set_CompletionCode(CommandCompletionEvent::UndefinedError);
    disable_response_ = &success_event_;
    SetDoorbellListener([this](uint8_t doorbell, uint8_t /*target*/) {
      if (doorbell != 0) {
        return;
      }
      for (auto& cmd : driver_test().driver()->GetCommandRing()->TakePendingTRBs()) {
        const bool is_disable_slot =
            cmd.trb && Control::FromTRB(cmd.trb).Type() == Control::DisableSlot;
        if (is_disable_slot) {
          ++disable_slot_commands_;
        }
        if (is_disable_slot && on_disable_slot_ && on_disable_slot_(cmd.completer)) {
          continue;
        }
        if (hold_disable_ && is_disable_slot) {
          EXPECT_FALSE(held_disable_completer_.has_value());
          held_disable_completer_ = std::move(cmd.completer);
          continue;
        }
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(is_disable_slot ? disable_response_ : &success_event_);
        }
      }
    });
  }

  void TearDown() override {
    SetDoorbellListener([](uint8_t, uint8_t) {});
    hold_disable_ = false;
    on_disable_slot_ = nullptr;
    disable_response_ = &success_event_;
    if (held_disable_completer_.has_value()) {
      held_disable_completer_->complete_error(ZX_ERR_IO_NOT_PRESENT);
      held_disable_completer_.reset();
      if (!stopped_) {
        xhci()->RunUntilIdle();
      }
    }
    XhciMmioHarness::TearDown();
  }

 protected:
  struct HeldReplacePair {
    fbl::RefPtr<DeviceState> old_state;
    uint64_t old_dcbaa = 0;
    fbl::RefPtr<DeviceState> new_state;
    uint64_t new_dcbaa = 0;
  };

  struct DcbaaUnpinObservation {
    uint64_t* dcbaa = nullptr;
    uint8_t slot = 0;
    zx_paddr_t target_phys = 0;
    std::optional<uint64_t> observed_dcbaa;
  };

  UsbXhci* xhci() { return driver_test().driver(); }
  uint64_t* dcbaa() { return dcbaa_; }

  fbl::RefPtr<DeviceState> AddressNewStateObservingUnpin(
      uint8_t slot, uint8_t port, std::shared_ptr<DcbaaUnpinObservation>* out_obs) {
    auto obs = std::make_shared<DcbaaUnpinObservation>(
        DcbaaUnpinObservation{.dcbaa = dcbaa_, .slot = slot});
    auto factory = std::make_unique<ObservingPagedBufferFactory>(obs);
    ObservingPagedBufferFactory* factory_ptr = factory.get();
    factory_ptr->SetInner(xhci()->SetBufferFactoryForTesting(std::move(factory)));
    auto restore_factory = fit::defer(
        [this, factory_ptr] { xhci()->SetBufferFactoryForTesting(factory_ptr->TakeInner()); });
    fbl::RefPtr<DeviceState> state = AddressNewState(slot, port);
    if (state != nullptr) {
      fbl::AutoLock _(&state->transaction_lock());
      obs->target_phys = state->GetDeviceContextPhysLocked();
    }
    *out_obs = std::move(obs);
    return state;
  }

  fbl::RefPtr<DeviceState> InstallUnaddressedState(uint8_t slot, uint8_t port) {
    xhci()->SetDeviceInformation(slot, port, std::nullopt);
    return xhci()->GetDeviceState(UsbXhci::SlotIdToDeviceId(slot));
  }

  fbl::RefPtr<DeviceState> AddressNewState(uint8_t slot, uint8_t port) {
    xhci()->SetDeviceInformation(slot, port, std::nullopt);
    EXPECT_OK(
        xhci()->RunSynchronously(0, xhci()->AddressDeviceCommand(slot, port, std::nullopt, true)));
    return xhci()->GetDeviceState(UsbXhci::SlotIdToDeviceId(slot));
  }

  void ResetAndClearState(const fbl::RefPtr<DeviceState>& state) {
    state->ResetHci();
    xhci()->ClearDeviceStateIfMatches(state->device_id(), state.get());
  }

  static void AssertDisableCompletedOk(const fbl::RefPtr<DeviceState>& state) {
    EXPECT_TRUE(state->slot_disabled_.signaled());
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_TRUE(state->SlotDisableStatusLocked().has_value());
    EXPECT_OK(*state->SlotDisableStatusLocked());
  }

  void StartHeldDisableAndReplace(uint8_t slot, bool address_replacement, HeldReplacePair* out) {
    out->old_state = AddressNewState(slot, 1);
    ASSERT_TRUE(out->old_state);
    out->old_dcbaa = dcbaa()[slot];
    ASSERT_NE(out->old_dcbaa, 0u);

    hold_disable_ = true;
    xhci()->ScheduleTask(0, xhci()->DisableSlotCommand(*out->old_state, out->old_state));
    xhci()->RunUntilIdle();
    ASSERT_TRUE(held_disable_completer_.has_value());
    hold_disable_ = false;

    if (address_replacement) {
      out->new_state = AddressNewState(slot, 1);
      ASSERT_TRUE(out->new_state);
      out->new_dcbaa = dcbaa()[slot];
      ASSERT_NE(out->new_dcbaa, 0u);
      ASSERT_NE(out->new_dcbaa, out->old_dcbaa);
    } else {
      out->new_state = InstallUnaddressedState(slot, 1);
      ASSERT_TRUE(out->new_state);
      out->new_dcbaa = dcbaa()[slot];
      ASSERT_EQ(out->new_dcbaa, out->old_dcbaa);
    }
  }

  void CompleteHeldDisable(CommandCompletionEvent* event) {
    ASSERT_TRUE(held_disable_completer_.has_value());
    held_disable_completer_->complete_ok(event);
    held_disable_completer_.reset();
    xhci()->RunUntilIdle();
  }

  void FailHeldDisable(zx_status_t status) {
    ASSERT_TRUE(held_disable_completer_.has_value());
    held_disable_completer_->complete_error(status);
    held_disable_completer_.reset();
    xhci()->RunUntilIdle();
  }

  CommandCompletionEvent* success_event() { return &success_event_; }
  CommandCompletionEvent* not_enabled_event() { return &not_enabled_event_; }
  CommandCompletionEvent* error_event() { return &error_event_; }
  void set_hold_disable(bool hold) {
    if (hold) {
      EXPECT_FALSE(held_disable_completer_.has_value());
    }
    hold_disable_ = hold;
  }
  void set_disable_response(CommandCompletionEvent* response) { disable_response_ = response; }
  void set_on_disable_slot(
      fit::function<bool(std::optional<fpromise::completer<TRB*, zx_status_t>>&)> cb) {
    on_disable_slot_ = std::move(cb);
  }
  size_t disable_slot_commands() const { return disable_slot_commands_; }
  bool has_held_disable() const { return held_disable_completer_.has_value(); }

 private:
  class ObservingPagedBuffer final : public dma_buffer::PagedBuffer {
   public:
    ObservingPagedBuffer(std::unique_ptr<dma_buffer::PagedBuffer> inner,
                         std::shared_ptr<DcbaaUnpinObservation> obs)
        : inner_(std::move(inner)), obs_(std::move(obs)) {}

    ~ObservingPagedBuffer() override {
      if (obs_->target_phys != 0 && inner_->phys()[0] == obs_->target_phys) {
        obs_->observed_dcbaa = obs_->dcbaa[obs_->slot];
      }
    }

    const dma_buffer::Buffer& buffer() const override { return inner_->buffer(); }
    const zx_paddr_t* phys() const override { return inner_->phys(); }

   private:
    std::unique_ptr<dma_buffer::PagedBuffer> inner_;
    std::shared_ptr<DcbaaUnpinObservation> obs_;
  };

  class ObservingPagedBufferFactory final : public dma_buffer::BufferFactory {
   public:
    explicit ObservingPagedBufferFactory(std::shared_ptr<DcbaaUnpinObservation> obs)
        : obs_(std::move(obs)) {}

    zx_status_t CreateContiguous(
        const zx::bti& bti, size_t size, uint32_t alignment_log2,
        dma_buffer::CacheOptions cache_options,
        std::unique_ptr<dma_buffer::ContiguousBuffer>* out) const override {
      return inner_->CreateContiguous(bti, size, alignment_log2, cache_options, out);
    }

    zx_status_t CreatePaged(const zx::bti& bti, size_t size, dma_buffer::CacheOptions cache_options,
                            std::unique_ptr<dma_buffer::PagedBuffer>* out) const override {
      zx_status_t status = inner_->CreatePaged(bti, size, cache_options, out);
      if (status == ZX_OK) {
        *out = std::make_unique<ObservingPagedBuffer>(std::move(*out), obs_);
      }
      return status;
    }

    void SetInner(std::unique_ptr<dma_buffer::BufferFactory> inner) { inner_ = std::move(inner); }
    std::unique_ptr<dma_buffer::BufferFactory> TakeInner() { return std::move(inner_); }

   private:
    std::unique_ptr<dma_buffer::BufferFactory> inner_;
    std::shared_ptr<DcbaaUnpinObservation> obs_;
  };

  uint64_t* dcbaa_ = nullptr;
  CommandCompletionEvent success_event_;
  CommandCompletionEvent not_enabled_event_;
  CommandCompletionEvent error_event_;
  CommandCompletionEvent* disable_response_ = nullptr;
  fit::function<bool(std::optional<fpromise::completer<TRB*, zx_status_t>>&)> on_disable_slot_;
  bool hold_disable_ = false;
  size_t disable_slot_commands_ = 0;
  std::optional<fpromise::completer<TRB*, zx_status_t>> held_disable_completer_;
};

TEST_F(DcbaaGuardTest, DisableSlotGuardsDcbaaOnReplacement) {
  const uint8_t slot = AllocateSlot();

  // Case 1: Stale in-flight DisableSlot completing (Success or
  // SlotNotEnabledError) after slot reuse must not clobber replacement's
  // dcbaa_[slot].
  for (CommandCompletionEvent* event : {success_event(), not_enabled_event()}) {
    SCOPED_TRACE(event->CompletionCode());
    HeldReplacePair pair;
    ASSERT_NO_FATAL_FAILURE(StartHeldDisableAndReplace(slot, /*address_replacement=*/true, &pair));

    ASSERT_NO_FATAL_FAILURE(CompleteHeldDisable(event));
    AssertDisableCompletedOk(pair.old_state);
    EXPECT_EQ(dcbaa()[slot], pair.new_dcbaa);

    ASSERT_OK(
        xhci()->RunSynchronously(0, xhci()->DisableSlotCommand(*pair.new_state, pair.new_state)));
    EXPECT_EQ(dcbaa()[slot], 0u);
  }

  // Case 1b: When dcbaa_[slot] still holds old_dcbaa because the replacement
  // has been installed via SetDeviceInformation() but not yet addressed,
  // kRequireEmptySlot preserves dcbaa_[slot] while a pinned keep_alive
  // DisableSlot clears old_dcbaa before old_state unpins its Device Context.
  {
    SCOPED_TRACE("non-null DisableSlot clears unaddressed replacement's stale old_dcbaa");
    HeldReplacePair pair;
    ASSERT_NO_FATAL_FAILURE(StartHeldDisableAndReplace(slot, /*address_replacement=*/false, &pair));

    xhci()->ClearDcbaaEntryIfMatches(slot, UsbXhci::DcbaaClearPolicy::kRequireEmptySlot,
                                     pair.old_dcbaa);
    EXPECT_EQ(dcbaa()[slot], pair.old_dcbaa);

    ASSERT_NO_FATAL_FAILURE(CompleteHeldDisable(success_event()));
    AssertDisableCompletedOk(pair.old_state);
    EXPECT_EQ(dcbaa()[slot], 0u);

    ResetAndClearState(pair.new_state);
  }

  // Case 2: Even after replacement is cleared from device_state_ (leaving the
  // table entry empty while dcbaa_[slot] still holds new_dcbaa), a stale
  // DisableSlot for old_state must not clear dcbaa_[slot].
  {
    SCOPED_TRACE("stale DisableSlot after replacement cleared");
    HeldReplacePair pair;
    ASSERT_NO_FATAL_FAILURE(StartHeldDisableAndReplace(slot, /*address_replacement=*/true, &pair));
    xhci()->ClearDeviceStateIfMatches(pair.new_state->device_id(), pair.new_state.get());
    ASSERT_EQ(xhci()->GetDeviceState(pair.new_state->device_id()), nullptr);

    ASSERT_NO_FATAL_FAILURE(CompleteHeldDisable(success_event()));
    AssertDisableCompletedOk(pair.old_state);
    EXPECT_EQ(dcbaa()[slot], pair.new_dcbaa);

    ASSERT_OK(
        xhci()->RunSynchronously(0, xhci()->DisableSlotCommand(*pair.new_state, pair.new_state)));
    EXPECT_EQ(dcbaa()[slot], 0u);
  }
}

TEST_F(DcbaaGuardTest, DeviceStateDestructorClearsSyncAndGuardsAsyncDcbaa) {
  const uint8_t slot = AllocateSlot();

  // DisableSlotCommand(*this) (null keep_alive) clears dcbaa_[slot] via
  // kRequireEmptySlot when the slot is already empty; the next subcase
  // exercises ~DeviceState()'s kContextPinned fallback.
  {
    SCOPED_TRACE("~DeviceState() clears unreplaced slot");
    fbl::RefPtr<DeviceState> orphan_state = AddressNewState(slot, 1);
    ASSERT_TRUE(orphan_state);
    ASSERT_NE(dcbaa()[slot], 0u);
    xhci()->ClearDeviceStateIfMatches(orphan_state->device_id(), orphan_state.get());
    orphan_state.reset();
    EXPECT_EQ(dcbaa()[slot], 0u);
  }

  // Sync DisableSlot completion inside ~DeviceState() clears old_dcbaa via
  // kContextPinned before device_context_ unpins, even while an unaddressed
  // replacement owns device_state_[slot - 1].
  {
    SCOPED_TRACE("~DeviceState() sync DisableSlot clears unaddressed replacement's old_dcbaa");
    std::shared_ptr<DcbaaUnpinObservation> unpin_obs;
    fbl::RefPtr<DeviceState> old_state = AddressNewStateObservingUnpin(slot, 1, &unpin_obs);
    ASSERT_TRUE(old_state);
    const uint64_t old_dcbaa = dcbaa()[slot];
    ASSERT_NE(old_dcbaa, 0u);
    fbl::RefPtr<DeviceState> new_state = InstallUnaddressedState(slot, 1);
    ASSERT_TRUE(new_state);
    ASSERT_NE(new_state.get(), old_state.get());
    ASSERT_EQ(dcbaa()[slot], old_dcbaa);

    const size_t disables_before = disable_slot_commands();
    EXPECT_FALSE(unpin_obs->observed_dcbaa.has_value());
    old_state.reset();
    EXPECT_EQ(disable_slot_commands(), disables_before + 1u);
    EXPECT_EQ(dcbaa()[slot], 0u);
    ASSERT_TRUE(unpin_obs->observed_dcbaa.has_value());
    EXPECT_EQ(*unpin_obs->observed_dcbaa, 0u);

    ResetAndClearState(new_state);
  }

  // Sync DisableSlot completion inside ~DeviceState() preserves an addressed
  // replacement's dcbaa_[slot] on the non-quarantine path.
  {
    SCOPED_TRACE("~DeviceState() preserves addressed replacement's dcbaa");
    fbl::RefPtr<DeviceState> old_state = AddressNewState(slot, 1);
    ASSERT_TRUE(old_state);
    const uint64_t old_dcbaa = dcbaa()[slot];
    ASSERT_NE(old_dcbaa, 0u);
    fbl::RefPtr<DeviceState> new_state = AddressNewState(slot, 1);
    ASSERT_TRUE(new_state);
    const uint64_t new_dcbaa = dcbaa()[slot];
    ASSERT_NE(new_dcbaa, 0u);
    ASSERT_NE(new_dcbaa, old_dcbaa);

    const size_t disables_before = disable_slot_commands();
    old_state.reset();
    EXPECT_EQ(disable_slot_commands(), disables_before + 1u);
    EXPECT_EQ(dcbaa()[slot], new_dcbaa);

    ASSERT_OK(xhci()->RunSynchronously(0, xhci()->DisableSlotCommand(*new_state, new_state)));
    EXPECT_EQ(dcbaa()[slot], 0u);
  }

  // Asynchronous DisableSlotCommand(*state) (keep_alive == nullptr) uses
  // kRequireEmptySlot, preserving dcbaa_[slot] when a replacement owns the slot
  // and clearing it once device_state_ is empty.
  {
    SCOPED_TRACE("async keep_alive==nullptr DisableSlot preserves replacement dcbaa");
    fbl::RefPtr<DeviceState> async_old = AddressNewState(slot, 1);
    ASSERT_TRUE(async_old);
    const uint64_t async_old_dcbaa = dcbaa()[slot];
    ASSERT_NE(async_old_dcbaa, 0u);

    set_hold_disable(true);
    xhci()->ScheduleTask(0, xhci()->DisableSlotCommand(*async_old));
    xhci()->RunUntilIdle();
    ASSERT_TRUE(has_held_disable());
    set_hold_disable(false);

    fbl::RefPtr<DeviceState> replacement = InstallUnaddressedState(slot, 1);
    ASSERT_TRUE(replacement);
    ASSERT_NE(replacement.get(), async_old.get());
    ASSERT_EQ(dcbaa()[slot], async_old_dcbaa);

    async_old.reset();
    EXPECT_EQ(dcbaa()[slot], async_old_dcbaa);

    ASSERT_NO_FATAL_FAILURE(CompleteHeldDisable(success_event()));
    EXPECT_EQ(dcbaa()[slot], async_old_dcbaa);

    ResetAndClearState(replacement);
    xhci()->ClearDcbaaEntryIfMatches(slot, UsbXhci::DcbaaClearPolicy::kRequireEmptySlot,
                                     async_old_dcbaa);
    EXPECT_EQ(dcbaa()[slot], 0u);
  }
  {
    SCOPED_TRACE("async keep_alive==nullptr DisableSlot clears empty slot");
    fbl::RefPtr<DeviceState> async_orphan = AddressNewState(slot, 1);
    ASSERT_TRUE(async_orphan);
    const uint64_t async_orphan_dcbaa = dcbaa()[slot];
    ASSERT_NE(async_orphan_dcbaa, 0u);

    set_hold_disable(true);
    xhci()->ScheduleTask(0, xhci()->DisableSlotCommand(*async_orphan));
    xhci()->RunUntilIdle();
    ASSERT_TRUE(has_held_disable());
    set_hold_disable(false);

    xhci()->ClearDeviceStateIfMatches(async_orphan->device_id(), async_orphan.get());
    async_orphan.reset();
    EXPECT_EQ(dcbaa()[slot], async_orphan_dcbaa);

    ASSERT_NO_FATAL_FAILURE(CompleteHeldDisable(success_event()));
    EXPECT_EQ(dcbaa()[slot], 0u);
  }
}

TEST_F(DcbaaGuardTest, SetAndClearDcbaaRejectInvalidSlotsAndStaleOwners) {
  const uint8_t slot = AllocateSlot();

  fbl::RefPtr<DeviceState> cleared = InstallUnaddressedState(slot, 1);
  ASSERT_TRUE(cleared);

  const uint64_t scratchpad_dcbaa = dcbaa()[0];
  ASSERT_NE(scratchpad_dcbaa, 0u);
  EXPECT_FALSE(xhci()->SetDcbaaEntryIfMatches(/*slot=*/0, cleared.get(), 0x1000u));
  xhci()->ClearDcbaaEntryIfMatches(/*slot=*/0, UsbXhci::DcbaaClearPolicy::kContextPinned,
                                   scratchpad_dcbaa);
  xhci()->ClearDcbaaEntryIfMatches(/*slot=*/0, UsbXhci::DcbaaClearPolicy::kRequireEmptySlot,
                                   scratchpad_dcbaa);
  EXPECT_EQ(dcbaa()[0], scratchpad_dcbaa);

  uint8_t out_of_range_slot = 1;
  while (out_of_range_slot < std::numeric_limits<uint8_t>::max() &&
         xhci()->IsValidSlotId(out_of_range_slot)) {
    ++out_of_range_slot;
  }
  ASSERT_FALSE(xhci()->IsValidSlotId(out_of_range_slot));
  constexpr uint64_t kOutOfRangeSentinelDcbaa = 0x1000u;
  dcbaa()[out_of_range_slot] = kOutOfRangeSentinelDcbaa;
  EXPECT_FALSE(xhci()->SetDcbaaEntryIfMatches(out_of_range_slot, cleared.get(),
                                              kOutOfRangeSentinelDcbaa + 0x1000u));
  xhci()->ClearDcbaaEntryIfMatches(out_of_range_slot, UsbXhci::DcbaaClearPolicy::kContextPinned,
                                   kOutOfRangeSentinelDcbaa);
  xhci()->ClearDcbaaEntryIfMatches(out_of_range_slot, UsbXhci::DcbaaClearPolicy::kRequireEmptySlot,
                                   kOutOfRangeSentinelDcbaa);
  EXPECT_EQ(dcbaa()[out_of_range_slot], kOutOfRangeSentinelDcbaa);
  dcbaa()[out_of_range_slot] = 0u;

  constexpr uint64_t kLiveSentinelDcbaa = 0x55550000u;
  ASSERT_TRUE(xhci()->SetDcbaaEntryIfMatches(slot, cleared.get(), kLiveSentinelDcbaa));
  ASSERT_EQ(dcbaa()[slot], kLiveSentinelDcbaa);
  EXPECT_FALSE(xhci()->SetDcbaaEntryIfMatches(slot, cleared.get(), /*phys=*/0));
  EXPECT_EQ(dcbaa()[slot], kLiveSentinelDcbaa);
  xhci()->ClearDeviceStateIfMatches(cleared->device_id(), cleared.get());
  EXPECT_FALSE(xhci()->SetDcbaaEntryIfMatches(slot, cleared.get(), 0x1000u));
  EXPECT_FALSE(xhci()->SetDcbaaEntryIfMatches(slot, nullptr, 0x1000u));
  EXPECT_EQ(dcbaa()[slot], kLiveSentinelDcbaa);
  xhci()->ClearDcbaaEntryIfMatches(slot, UsbXhci::DcbaaClearPolicy::kRequireEmptySlot,
                                   /*expected_phys=*/0u);
  EXPECT_EQ(dcbaa()[slot], kLiveSentinelDcbaa);
  xhci()->ClearDcbaaEntryIfMatches(slot, UsbXhci::DcbaaClearPolicy::kRequireEmptySlot,
                                   kLiveSentinelDcbaa);
  EXPECT_EQ(dcbaa()[slot], 0u);

  // Exercise device_state_.size() bounds guards while max_slots_ > 0.
  dcbaa()[slot] = kLiveSentinelDcbaa;
  auto saved_states = xhci()->TakeAllDeviceStates();
  EXPECT_EQ(xhci()->DeviceStateCount(), 0u);
  EXPECT_FALSE(xhci()->SetDcbaaEntryIfMatches(slot, cleared.get(), 0x1000u));
  EXPECT_EQ(dcbaa()[slot], kLiveSentinelDcbaa);
  xhci()->ClearDcbaaEntryIfMatches(slot, UsbXhci::DcbaaClearPolicy::kRequireEmptySlot,
                                   kLiveSentinelDcbaa);
  EXPECT_EQ(dcbaa()[slot], 0u);
  cleared->ResetHci();
}

TEST_F(DcbaaGuardTest, AddressDeviceCommandRejectsClearedAndDisplacedStates) {
  const uint8_t slot = AllocateSlot();
  fbl::RefPtr<DeviceState> cleared = InstallUnaddressedState(slot, 1);
  ASSERT_TRUE(cleared);
  xhci()->ClearDeviceStateIfMatches(cleared->device_id(), cleared.get());
  ASSERT_EQ(dcbaa()[slot], 0u);

  fdf::MmioBuffer mmio = driver_test().RunInEnvironmentTypeContext<fdf::MmioBuffer>(
      [](XhciTestEnvironment& env) { return env.fake_device().mmio(); });
  EXPECT_STATUS(xhci()->RunSynchronously(
                    0, cleared->AddressDeviceCommand(xhci(), slot, 1, std::nullopt, 0,
                                                     xhci()->GetCommandRing(), &mmio, true)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(dcbaa()[slot], 0u);
  {
    fbl::AutoLock _(&cleared->transaction_lock());
    EXPECT_FALSE(cleared->GetEndpoint().transfer_ring().active());
    EXPECT_EQ(cleared->GetInputContext(), nullptr);
    EXPECT_EQ(cleared->GetDeviceContext(), nullptr);
  }
  cleared->ResetHci();

  fbl::RefPtr<DeviceState> displaced = InstallUnaddressedState(slot, 1);
  ASSERT_TRUE(displaced);
  fbl::RefPtr<DeviceState> replacement = AddressNewState(slot, 1);
  ASSERT_TRUE(replacement);
  const uint64_t replacement_dcbaa = dcbaa()[slot];
  ASSERT_NE(replacement_dcbaa, 0u);
  const uint8_t port_owner_slot = AllocateSlot();
  fbl::RefPtr<DeviceState> port_owner = AddressNewState(port_owner_slot, 1);
  ASSERT_TRUE(port_owner);

  EXPECT_STATUS(xhci()->RunSynchronously(
                    0, displaced->AddressDeviceCommand(xhci(), slot, 1, std::nullopt, 0,
                                                       xhci()->GetCommandRing(), &mmio, true)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(dcbaa()[slot], replacement_dcbaa);
  {
    fbl::AutoLock _(&displaced->transaction_lock());
    EXPECT_FALSE(displaced->GetEndpoint().transfer_ring().active());
    EXPECT_EQ(displaced->GetInputContext(), nullptr);
    EXPECT_EQ(displaced->GetDeviceContext(), nullptr);
  }
  {
    fbl::AutoLock _(&xhci()->port_state_mutex());
    EXPECT_EQ(xhci()->GetPortState(1).slot_id, port_owner_slot);
  }
  displaced->ResetHci();
  ASSERT_OK(xhci()->RunSynchronously(0, xhci()->DisableSlotCommand(*port_owner, port_owner)));
  ASSERT_OK(xhci()->RunSynchronously(0, xhci()->DisableSlotCommand(*replacement, replacement)));
  EXPECT_EQ(dcbaa()[slot], 0u);
}

TEST_F(DcbaaGuardTest, HaltedShutdownAndDrainGuardReplacementDcbaa) {
  const uint8_t slot = AllocateSlot();

  // On the halted IsHaltedOrStopping() early-exit path and the halted
  // DrainAndResetDeviceOnInterrupter(..., clear_dcbaa=true) fallback inside
  // DeviceOffline(), displaced DeviceStates must not clear the replacement's
  // dcbaa_[slot].
  fbl::RefPtr<DeviceState> offline_old = AddressNewState(slot, 1);
  ASSERT_TRUE(offline_old);
  const uint64_t offline_old_dcbaa = dcbaa()[slot];
  ASSERT_NE(offline_old_dcbaa, 0u);
  set_hold_disable(true);
  auto offline = ScheduleDeviceOffline(xhci(), slot);
  xhci()->RunUntilIdle();
  ASSERT_TRUE(has_held_disable());
  set_hold_disable(false);

  fbl::RefPtr<DeviceState> offline_replacement = AddressNewState(slot, 1);
  ASSERT_TRUE(offline_replacement);
  const uint64_t offline_replacement_dcbaa = dcbaa()[slot];
  ASSERT_NE(offline_replacement_dcbaa, 0u);
  ASSERT_NE(offline_replacement_dcbaa, offline_old_dcbaa);

  const uint8_t halted_slot = AllocateSlot();
  fbl::RefPtr<DeviceState> old_state = AddressNewState(halted_slot, 2);
  ASSERT_TRUE(old_state);
  fbl::RefPtr<DeviceState> new_state = AddressNewState(halted_slot, 2);
  ASSERT_TRUE(new_state);
  const uint64_t new_halted_dcbaa = dcbaa()[halted_slot];
  ASSERT_NE(new_halted_dcbaa, 0u);

  xhci()->Shutdown(ZX_OK);
  ASSERT_TRUE(xhci()->IsControllerHalted());

  // Fail offline_old's held DisableSlot while halted so DrainDisabledSubtree
  // runs DrainAndResetDeviceOnInterrupter(offline_old, clear_dcbaa=true).
  ASSERT_NO_FATAL_FAILURE(CompleteHeldDisable(error_event()));
  ASSERT_OK(xhci()->FlushDdkCallbacksForTesting());
  xhci()->RunUntilIdle();
  EXPECT_TRUE(offline->done.load(std::memory_order_acquire));
  EXPECT_FALSE(offline->is_error.load(std::memory_order_acquire));
  EXPECT_OK(offline->status.load(std::memory_order_acquire));
  EXPECT_EQ(dcbaa()[slot], offline_replacement_dcbaa);
  EXPECT_EQ(xhci()->GetDeviceState(UsbXhci::SlotIdToDeviceId(slot)), offline_replacement);
  {
    fbl::AutoLock _(&offline_old->transaction_lock());
    EXPECT_FALSE(offline_old->GetEndpoint().transfer_ring().active());
  }
  {
    fbl::AutoLock _(&offline_replacement->transaction_lock());
    EXPECT_TRUE(offline_replacement->GetEndpoint().transfer_ring().active());
  }

  EXPECT_STATUS(xhci()->RunSynchronously(0, xhci()->DisableSlotCommand(*old_state, old_state)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(dcbaa()[halted_slot], new_halted_dcbaa);
  old_state.reset();
  EXPECT_EQ(dcbaa()[halted_slot], new_halted_dcbaa);
  EXPECT_STATUS(xhci()->RunSynchronously(0, xhci()->DisableSlotCommand(*new_state, new_state)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(dcbaa()[halted_slot], 0u);
}

TEST_F(DcbaaGuardTest, DeviceStateDestructorPreservesDcbaaOnFailedOrUnhaltedDisable) {
  auto halt_ctrl = InstallHaltStatusControl();

  // ~DeviceState() must quarantine DMA and preserve dcbaa_[slot] both when
  // DisableSlot fails while Running() and when !Running() &&
  // !IsControllerHalted(), then clear dcbaa_[slot] before unpinning on halt.
  for (const bool running : {true, false}) {
    SCOPED_TRACE(running ? "DisableSlot returns ZX_ERR_IO while Running()"
                         : "!Running() and !IsControllerHalted()");
    halt_ctrl->AllowHaltAfterReads(HaltStatusControl::kHoldUnhalted);
    const uint8_t slot = AllocateSlot();
    std::shared_ptr<DcbaaUnpinObservation> unpin_obs;
    fbl::RefPtr<DeviceState> state = AddressNewStateObservingUnpin(slot, 1, &unpin_obs);
    ASSERT_TRUE(state);
    const uint64_t expected_dcbaa = dcbaa()[slot];
    ASSERT_NE(expected_dcbaa, 0u);

    auto restore_disable = fit::defer([&] {
      if (running) {
        set_disable_response(success_event());
      }
    });
    auto restore_running = fit::defer([&] {
      if (!running) {
        xhci()->SetRunningForTesting(true);
      }
    });
    if (running) {
      set_disable_response(error_event());
    } else {
      xhci()->SetRunningForTesting(false);
      ASSERT_FALSE(xhci()->IsControllerHalted());
    }

    const size_t disables_before = disable_slot_commands();
    xhci()->ClearDeviceStateIfMatches(state->device_id(), state.get());
    state.reset();
    EXPECT_EQ(disable_slot_commands(), disables_before + (running ? 1u : 0u));
    EXPECT_EQ(dcbaa()[slot], expected_dcbaa);
    EXPECT_EQ(xhci()->QuarantinedEntryCountForTesting(), 2u);
    EXPECT_FALSE(unpin_obs->observed_dcbaa.has_value());

    // Once the controller halts and quarantined DMA is released, matching
    // quarantined dcbaa_[slot] entries are cleared automatically before unpin.
    halt_ctrl->AllowHaltAfterReads(0);
    xhci()->AbortPendingCommands();
    EXPECT_EQ(dcbaa()[slot], 0u);
    EXPECT_EQ(xhci()->QuarantinedEntryCountForTesting(), 0u);
    ASSERT_TRUE(unpin_obs->observed_dcbaa.has_value());
    EXPECT_EQ(*unpin_obs->observed_dcbaa, 0u);
  }
}

TEST_F(DcbaaGuardTest, QuarantinedReleasePreservesReplacementDcbaa) {
  auto halt_ctrl = InstallHaltStatusControl();

  // Releasing a quarantined bundle preserves an addressed replacement's
  // dcbaa_[slot], and clears a stale old_dcbaa via kContextPinned before unpin
  // when an unaddressed replacement occupies the slot.
  for (const bool address_replacement : {true, false}) {
    SCOPED_TRACE(address_replacement ? "addressed replacement" : "unaddressed replacement");
    halt_ctrl->AllowHaltAfterReads(HaltStatusControl::kHoldUnhalted);
    const uint8_t slot = AllocateSlot();
    const uint8_t port = address_replacement ? 1 : 2;
    std::shared_ptr<DcbaaUnpinObservation> unpin_obs;
    fbl::RefPtr<DeviceState> old_state = AddressNewStateObservingUnpin(slot, port, &unpin_obs);
    ASSERT_TRUE(old_state);
    const uint64_t old_dcbaa = dcbaa()[slot];
    ASSERT_NE(old_dcbaa, 0u);

    xhci()->SetRunningForTesting(false);
    auto restore_running = fit::defer([&] { xhci()->SetRunningForTesting(true); });
    ASSERT_FALSE(xhci()->IsControllerHalted());
    xhci()->ClearDeviceStateIfMatches(old_state->device_id(), old_state.get());
    old_state.reset();
    EXPECT_EQ(dcbaa()[slot], old_dcbaa);
    EXPECT_EQ(xhci()->QuarantinedEntryCountForTesting(), 2u);
    EXPECT_FALSE(unpin_obs->observed_dcbaa.has_value());

    restore_running.call();
    fbl::RefPtr<DeviceState> repl =
        address_replacement ? AddressNewState(slot, port) : InstallUnaddressedState(slot, port);
    ASSERT_TRUE(repl);
    const uint64_t expected_after_release = address_replacement ? dcbaa()[slot] : 0u;
    if (address_replacement) {
      ASSERT_NE(expected_after_release, 0u);
      ASSERT_NE(expected_after_release, old_dcbaa);
    } else {
      ASSERT_EQ(dcbaa()[slot], old_dcbaa);
    }

    halt_ctrl->AllowHaltAfterReads(0);
    xhci()->AbortPendingCommands();
    EXPECT_EQ(dcbaa()[slot], expected_after_release);
    EXPECT_EQ(xhci()->QuarantinedEntryCountForTesting(), 0u);
    ASSERT_TRUE(unpin_obs->observed_dcbaa.has_value());
    EXPECT_EQ(*unpin_obs->observed_dcbaa, expected_after_release);
    if (!address_replacement) {
      EXPECT_EQ(xhci()->GetDeviceState(UsbXhci::SlotIdToDeviceId(slot)).get(), repl.get());
    }

    xhci()->ClearDeviceStateIfMatches(repl->device_id(), repl.get());
    repl.reset();
    EXPECT_EQ(dcbaa()[slot], 0u);
  }
}

TEST_F(DcbaaGuardTest, DeviceStateDestructorClearsHaltedSlotWithReplacement) {
  const uint8_t slot = AllocateSlot();
  fbl::RefPtr<DeviceState> old_state = AddressNewState(slot, 1);
  ASSERT_TRUE(old_state);
  const uint64_t old_dcbaa = dcbaa()[slot];
  ASSERT_NE(old_dcbaa, 0u);

  fbl::RefPtr<DeviceState> new_state = InstallUnaddressedState(slot, 1);
  ASSERT_TRUE(new_state);
  ASSERT_NE(new_state.get(), old_state.get());
  ASSERT_EQ(dcbaa()[slot], old_dcbaa);

  xhci()->Shutdown(ZX_OK);
  ASSERT_FALSE(xhci()->Running());
  ASSERT_TRUE(xhci()->IsControllerHalted());

  const size_t disables_before = disable_slot_commands();
  old_state.reset();
  EXPECT_EQ(disable_slot_commands(), disables_before);
  EXPECT_EQ(dcbaa()[slot], 0u);

  ResetAndClearState(new_state);
}

TEST_F(DcbaaGuardTest, DeviceStateDestructorClearsDcbaaOnHaltedAbort) {
  const uint8_t slot = AllocateSlot();
  fbl::RefPtr<DeviceState> old_state = AddressNewState(slot, 1);
  ASSERT_TRUE(old_state);
  const uint64_t old_dcbaa = dcbaa()[slot];
  ASSERT_NE(old_dcbaa, 0u);

  fbl::RefPtr<DeviceState> new_state = InstallUnaddressedState(slot, 1);
  ASSERT_TRUE(new_state);
  ASSERT_NE(new_state.get(), old_state.get());
  ASSERT_EQ(dcbaa()[slot], old_dcbaa);

  set_on_disable_slot([this](std::optional<fpromise::completer<TRB*, zx_status_t>>& completer) {
    xhci()->Shutdown(ZX_OK);
    if (completer.has_value()) {
      completer->complete_error(ZX_ERR_IO_NOT_PRESENT);
    }
    return true;
  });

  const size_t disables_before = disable_slot_commands();
  old_state.reset();
  EXPECT_EQ(disable_slot_commands(), disables_before + 1u);
  EXPECT_TRUE(xhci()->IsControllerHalted());
  EXPECT_EQ(dcbaa()[slot], 0u);

  ResetAndClearState(new_state);
}

TEST_F(DcbaaGuardTest, DisableSlotHaltedOrStoppingEarlyExitRespectsHaltStateAndKeepAlive) {
  auto halt_ctrl = InstallHaltStatusControl();

  const uint8_t slot = AllocateSlot();
  fbl::RefPtr<DeviceState> state = AddressNewState(slot, 1);
  ASSERT_TRUE(state);
  const uint64_t expected_dcbaa = dcbaa()[slot];
  ASSERT_NE(expected_dcbaa, 0u);

  const uint8_t slot_no_keep = AllocateSlot();
  fbl::RefPtr<DeviceState> old_no_keep = AddressNewState(slot_no_keep, 2);
  ASSERT_TRUE(old_no_keep);
  const uint64_t old_no_keep_dcbaa = dcbaa()[slot_no_keep];
  ASSERT_NE(old_no_keep_dcbaa, 0u);
  fbl::RefPtr<DeviceState> repl_no_keep = InstallUnaddressedState(slot_no_keep, 2);
  ASSERT_TRUE(repl_no_keep);

  const uint8_t slot_keep = AllocateSlot();
  fbl::RefPtr<DeviceState> old_keep = AddressNewState(slot_keep, 3);
  ASSERT_TRUE(old_keep);
  const uint64_t old_keep_dcbaa = dcbaa()[slot_keep];
  ASSERT_NE(old_keep_dcbaa, 0u);
  fbl::RefPtr<DeviceState> repl_keep = InstallUnaddressedState(slot_keep, 3);
  ASSERT_TRUE(repl_keep);

  const uint8_t slot_empty_no_keep = AllocateSlot();
  fbl::RefPtr<DeviceState> empty_no_keep = AddressNewState(slot_empty_no_keep, 4);
  ASSERT_TRUE(empty_no_keep);
  ASSERT_NE(dcbaa()[slot_empty_no_keep], 0u);
  xhci()->ClearDeviceStateIfMatches(empty_no_keep->device_id(), empty_no_keep.get());

  // While running_ && !USBCMD.ENABLE && !HCHalted (stopping before halt),
  // DisableSlotCommand() rejects without queuing a command and keeps dcbaa_.
  SetControllerEnabled(false);
  auto restore_enable = fit::defer([this] { SetControllerEnabled(true); });
  ASSERT_TRUE(xhci()->Running());
  ASSERT_FALSE(xhci()->IsControllerHalted());
  ASSERT_TRUE(xhci()->IsHaltedOrStopping());

  // Clear the slot and pass null keep_alive so early-exit synchronicity and
  // the IsControllerHalted() guard are both required (falling through to
  // TrySubmitCommand() would leave slot_disabled_ unsignaled).
  xhci()->ClearDeviceStateIfMatches(state->device_id(), state.get());
  size_t disables_before = disable_slot_commands();
  auto stopping_disable = xhci()->DisableSlotCommand(*state);
  EXPECT_TRUE(state->slot_disabled_.signaled());
  EXPECT_STATUS(xhci()->RunSynchronously(0, std::move(stopping_disable)), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(disable_slot_commands(), disables_before);
  EXPECT_EQ(dcbaa()[slot], expected_dcbaa);

  restore_enable.call();

  // While running_ && IsControllerHalted(), early exit clears dcbaa_[slot] only
  // when permitted by clear_policy (kRequireEmptySlot vs kContextPinned).
  halt_ctrl->AllowHaltAfterReads(0);
  ASSERT_TRUE(xhci()->Running());
  ASSERT_TRUE(xhci()->IsControllerHalted());

  // Only the early exit completes a null-keep_alive state's slot disable, so
  // checking slot_disabled_ distinguishes it from a halted command abort.
  disables_before = disable_slot_commands();
  EXPECT_STATUS(xhci()->RunSynchronously(0, xhci()->DisableSlotCommand(*old_no_keep)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(old_no_keep->slot_disabled_.signaled());
  EXPECT_EQ(dcbaa()[slot_no_keep], old_no_keep_dcbaa);

  EXPECT_STATUS(xhci()->RunSynchronously(0, xhci()->DisableSlotCommand(*old_keep, old_keep)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(dcbaa()[slot_keep], 0u);

  EXPECT_STATUS(xhci()->RunSynchronously(0, xhci()->DisableSlotCommand(*empty_no_keep)),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(empty_no_keep->slot_disabled_.signaled());
  EXPECT_EQ(disable_slot_commands(), disables_before);
  EXPECT_EQ(dcbaa()[slot_empty_no_keep], 0u);

  state.reset();
  empty_no_keep.reset();
  ResetAndClearState(repl_no_keep);
  ResetAndClearState(repl_keep);
}

TEST_F(DcbaaGuardTest, DisableSlotCommandAssertsKeepAliveMatchesState) {
  const uint8_t slot = AllocateSlot();
  fbl::RefPtr<DeviceState> state = InstallUnaddressedState(slot, 1);
  ASSERT_TRUE(state);
  const uint8_t other_slot = AllocateSlot();
  fbl::RefPtr<DeviceState> other = InstallUnaddressedState(other_slot, 2);
  ASSERT_TRUE(other);

  ASSERT_DEATH((void)xhci()->DisableSlotCommand(*state, other), "keep_alive");

  ResetAndClearState(state);
  ResetAndClearState(other);
}

TEST_F(DcbaaGuardTest, DisableSlotAbortedUnhaltedIoNotPresentPreservesDcbaa) {
  const uint8_t slot = AllocateSlot();
  fbl::RefPtr<DeviceState> state = AddressNewState(slot, 1);
  ASSERT_TRUE(state);
  const uint64_t expected_dcbaa = dcbaa()[slot];
  ASSERT_NE(expected_dcbaa, 0u);

  auto halt_ctrl = InstallHaltStatusControl();
  set_hold_disable(true);
  auto disable_result = ScheduleAsync(xhci()->DisableSlotCommand(*state, state));
  ASSERT_TRUE(has_held_disable());
  set_hold_disable(false);
  ASSERT_FALSE(xhci()->IsControllerHalted());

  // Abort the held command with ZX_ERR_IO_NOT_PRESENT while HCHalted == 0.
  ASSERT_NO_FATAL_FAILURE(FailHeldDisable(ZX_ERR_IO_NOT_PRESENT));
  EXPECT_TRUE(disable_result->done);
  EXPECT_STATUS(disable_result->status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(dcbaa()[slot], expected_dcbaa);

  halt_ctrl->AllowHaltAfterReads(0);
  xhci()->ClearDeviceStateIfMatches(state->device_id(), state.get());
  state.reset();
  EXPECT_EQ(dcbaa()[slot], 0u);
}

TEST_F(DcbaaGuardTest, DisableSlotAbortedHaltedIoNotPresentClearsDcbaaSynchronously) {
  // In-flight DisableSlot aborted with ZX_ERR_IO_NOT_PRESENT once halted must
  // clear old_dcbaa synchronously in the continuation (before ~DeviceState()),
  // while respecting kRequireEmptySlot for keep_alive==nullptr, preserving an
  // addressed replacement, and preserving dcbaa_ on non-IO_NOT_PRESENT errors.
  const uint8_t slot_unaddressed_repl = AllocateSlot();
  fbl::RefPtr<DeviceState> state_a = AddressNewState(slot_unaddressed_repl, 1);
  ASSERT_TRUE(state_a);
  ASSERT_NE(dcbaa()[slot_unaddressed_repl], 0u);

  const uint8_t slot_addressed_repl = AllocateSlot();
  fbl::RefPtr<DeviceState> state_b = AddressNewState(slot_addressed_repl, 2);
  ASSERT_TRUE(state_b);

  const uint8_t slot_empty_no_keep = AllocateSlot();
  fbl::RefPtr<DeviceState> state_c = AddressNewState(slot_empty_no_keep, 3);
  ASSERT_TRUE(state_c);
  ASSERT_NE(dcbaa()[slot_empty_no_keep], 0u);

  const uint8_t slot_repl_no_keep = AllocateSlot();
  fbl::RefPtr<DeviceState> state_d = AddressNewState(slot_repl_no_keep, 4);
  ASSERT_TRUE(state_d);
  const uint64_t dcbaa_d = dcbaa()[slot_repl_no_keep];
  ASSERT_NE(dcbaa_d, 0u);

  const uint8_t slot_halted_io_err = AllocateSlot();
  fbl::RefPtr<DeviceState> state_e = AddressNewState(slot_halted_io_err, 1);
  ASSERT_TRUE(state_e);
  const uint64_t dcbaa_e = dcbaa()[slot_halted_io_err];
  ASSERT_NE(dcbaa_e, 0u);

  auto start_disable = [&](const fbl::RefPtr<DeviceState>& state, bool pass_keep_alive) {
    std::optional<fpromise::completer<TRB*, zx_status_t>> captured;
    auto clear_hook = fit::defer([this] { set_on_disable_slot(nullptr); });
    set_on_disable_slot(
        [&captured](std::optional<fpromise::completer<TRB*, zx_status_t>>& completer) {
          captured = std::move(completer);
          return true;
        });
    auto outcome =
        ScheduleAsync(xhci()->DisableSlotCommand(*state, pass_keep_alive ? state : nullptr));
    return std::pair{std::move(captured), std::move(outcome)};
  };

  auto [completer_a, outcome_a] = start_disable(state_a, /*pass_keep_alive=*/true);
  auto [completer_b, outcome_b] = start_disable(state_b, /*pass_keep_alive=*/true);
  auto [completer_c, outcome_c] = start_disable(state_c, /*pass_keep_alive=*/false);
  auto [completer_d, outcome_d] = start_disable(state_d, /*pass_keep_alive=*/false);
  auto [completer_e, outcome_e] = start_disable(state_e, /*pass_keep_alive=*/true);

  ASSERT_TRUE(completer_a.has_value());
  ASSERT_TRUE(completer_b.has_value());
  ASSERT_TRUE(completer_c.has_value());
  ASSERT_TRUE(completer_d.has_value());
  ASSERT_TRUE(completer_e.has_value());

  fbl::RefPtr<DeviceState> unaddressed_repl = InstallUnaddressedState(slot_unaddressed_repl, 1);
  ASSERT_TRUE(unaddressed_repl);

  fbl::RefPtr<DeviceState> addressed_repl = AddressNewState(slot_addressed_repl, 2);
  ASSERT_TRUE(addressed_repl);
  const uint64_t addressed_repl_dcbaa = dcbaa()[slot_addressed_repl];
  ASSERT_NE(addressed_repl_dcbaa, 0u);

  xhci()->ClearDeviceStateIfMatches(state_c->device_id(), state_c.get());

  fbl::RefPtr<DeviceState> repl_no_keep = InstallUnaddressedState(slot_repl_no_keep, 4);
  ASSERT_TRUE(repl_no_keep);

  xhci()->Shutdown(ZX_OK);
  ASSERT_TRUE(xhci()->IsControllerHalted());

  completer_a->complete_error(ZX_ERR_IO_NOT_PRESENT);
  completer_b->complete_error(ZX_ERR_IO_NOT_PRESENT);
  completer_c->complete_error(ZX_ERR_IO_NOT_PRESENT);
  completer_d->complete_error(ZX_ERR_IO_NOT_PRESENT);
  completer_e->complete_error(ZX_ERR_IO);
  xhci()->RunUntilIdle();

  EXPECT_TRUE(outcome_a->done);
  EXPECT_STATUS(outcome_a->status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(outcome_b->done);
  EXPECT_STATUS(outcome_b->status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(outcome_c->done);
  EXPECT_STATUS(outcome_c->status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(outcome_d->done);
  EXPECT_STATUS(outcome_d->status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(outcome_e->done);
  EXPECT_STATUS(outcome_e->status, ZX_ERR_IO);
  EXPECT_TRUE(state_a->slot_disabled_.signaled());
  EXPECT_TRUE(state_b->slot_disabled_.signaled());
  EXPECT_FALSE(state_c->slot_disabled_.signaled());
  EXPECT_FALSE(state_d->slot_disabled_.signaled());
  EXPECT_TRUE(state_e->slot_disabled_.signaled());

  // state_a..state_e still have live refs: clearing happened synchronously in
  // the DisableSlot continuation rather than waiting for ~DeviceState().
  EXPECT_EQ(dcbaa()[slot_unaddressed_repl], 0u);
  EXPECT_EQ(dcbaa()[slot_addressed_repl], addressed_repl_dcbaa);
  EXPECT_EQ(dcbaa()[slot_empty_no_keep], 0u);
  EXPECT_EQ(dcbaa()[slot_repl_no_keep], dcbaa_d);
  EXPECT_EQ(dcbaa()[slot_halted_io_err], dcbaa_e);

  ResetAndClearState(unaddressed_repl);
  ResetAndClearState(repl_no_keep);
}

TEST_F(XhciMmioHarness, SetsMultiTtAndGuardsTtFieldsInSlotContext) {
  UsbXhci* xhci = driver_test().driver();
  CommandCompletionEvent command_event;
  command_event.set_CompletionCode(CommandCompletionEvent::Success);
  std::optional<HubInfo> captured_hub_info;
  SetDoorbellListener([&](uint8_t doorbell, uint8_t target) {
    if (doorbell == 0) {
      auto pending = xhci->GetCommandRing()->TakePendingTRBs();
      for (auto& cmd : pending) {
        if (cmd.completer.has_value()) {
          cmd.completer->complete_ok(&command_event);
        }
      }
    } else if (target == 1) {
      if (auto state = xhci->GetDeviceState(doorbell - 1)) {
        fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> pending;
        {
          fbl::AutoLock _(&state->transaction_lock());
          pending = state->GetEndpoint().transfer_ring().TakePendingTRBs();
        }
        for (auto& trb : pending) {
          if (trb.request.has_value()) {
            std::get<Request>(*trb.request).Complete(ZX_OK, 0);
          }
        }
      }
    }
  });
  SetEnumerateDeviceListener(
      [&captured_hub_info](uint8_t /*port*/, const std::optional<HubInfo>& hub_info) {
        captured_hub_info = hub_info;
      });
  auto clear_listeners = fit::defer([this] {
    SetEnumerateDeviceListener(nullptr);
    SetDoorbellListener([](uint8_t, uint8_t) {});
  });

  auto read_slot_ctx = [xhci](const dma_buffer::PagedBuffer* input_context) -> SlotContext {
    return ReadSlotContext(*input_context, xhci->slot_size_bytes());
  };
  auto hub_device_added_info = [&](uint32_t parent_device_id, uint32_t port,
                                   usb_speed_t speed) -> std::optional<HubInfo> {
    captured_hub_info.reset();
    EXPECT_OK(xhci->UsbHciHubDeviceAdded(parent_device_id, port, speed));
    return std::exchange(captured_hub_info, std::nullopt);
  };

  FakeUsbDevice hub_dev = ConnectDevice(1, USB_SPEED_HIGH);
  auto hub_state = xhci->GetDeviceState(hub_dev.device_id);
  ASSERT_TRUE(hub_state);
  {
    fbl::AutoLock _(&hub_state->transaction_lock());
    SlotContext slot_ctx = read_slot_ctx(hub_state->GetInputContext().get());
    slot_ctx.set_CONTEXT_ENTRIES(0);
    WriteSlotContext(*hub_state->GetInputContext(), xhci->slot_size_bytes(), slot_ctx);
  }

  usb_hub_descriptor_t hub_desc = {};
  hub_desc.b_nbr_ports = 4;

  // Failed ConfigureHub from an unconfigured hub rolls back CONTEXT_ENTRIES, MULTI_TT, HUB, and
  // hub_ state.
  command_event.set_CompletionCode(CommandCompletionEvent::ParameterError);
  EXPECT_EQ(xhci->UsbHciConfigureHub(hub_dev.device_id, USB_SPEED_HIGH, &hub_desc, true),
            ZX_ERR_IO);
  {
    fbl::AutoLock _(&hub_state->transaction_lock());
    EXPECT_FALSE(hub_state->GetHubLocked().has_value());
    SlotContext slot_ctx = read_slot_ctx(hub_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), 0u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 0u);
    EXPECT_EQ(slot_ctx.HUB(), 0u);
  }
  command_event.set_CompletionCode(CommandCompletionEvent::Success);

  ASSERT_OK(xhci->UsbHciConfigureHub(hub_dev.device_id, USB_SPEED_HIGH, &hub_desc, true));
  {
    fbl::AutoLock _(&hub_state->transaction_lock());
    SlotContext slot_ctx = read_slot_ctx(hub_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), 1u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 1u);
    slot_ctx.set_CONTEXT_ENTRIES(4);
    WriteSlotContext(*hub_state->GetInputContext(), xhci->slot_size_bytes(), slot_ctx);
  }

  // Re-configuring when hub interrupt IN endpoint already raised CONTEXT_ENTRIES to 4 preserves 4.
  ASSERT_OK(xhci->UsbHciConfigureHub(hub_dev.device_id, USB_SPEED_HIGH, &hub_desc, true));
  {
    fbl::AutoLock _(&hub_state->transaction_lock());
    SlotContext slot_ctx = read_slot_ctx(hub_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), 4u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 1u);
  }

  // Failed re-configure from an already-configured multi_tt = true hub (requesting multi_tt =
  // false) rolls back MULTI_TT = 1, HUB = 1, CONTEXT_ENTRIES = 4, and hub_->multi_tt = true.
  command_event.set_CompletionCode(CommandCompletionEvent::ParameterError);
  EXPECT_EQ(xhci->UsbHciConfigureHub(hub_dev.device_id, USB_SPEED_HIGH, &hub_desc, false),
            ZX_ERR_IO);
  {
    fbl::AutoLock _(&hub_state->transaction_lock());
    const auto& hub = hub_state->GetHubLocked();
    ASSERT_TRUE(hub.has_value());
    EXPECT_TRUE(hub->multi_tt);
    SlotContext slot_ctx = read_slot_ctx(hub_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), 4u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 1u);
    EXPECT_EQ(slot_ctx.HUB(), 1u);
  }
  command_event.set_CompletionCode(CommandCompletionEvent::Success);

  // ConfigureHub with multi_tt = true on Full-Speed and SuperSpeed root hubs clears MULTI_TT.
  FakeUsbDevice root_fs_hub_dev = ConnectDevice(2, USB_SPEED_FULL);
  ASSERT_OK(xhci->UsbHciConfigureHub(root_fs_hub_dev.device_id, USB_SPEED_FULL, &hub_desc, true));
  {
    auto root_fs_hub_state = xhci->GetDeviceState(root_fs_hub_dev.device_id);
    ASSERT_TRUE(root_fs_hub_state);
    fbl::AutoLock _(&root_fs_hub_state->transaction_lock());
    const auto& hub = root_fs_hub_state->GetHubLocked();
    ASSERT_TRUE(hub.has_value());
    EXPECT_FALSE(hub->multi_tt);
    SlotContext slot_ctx = read_slot_ctx(root_fs_hub_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.HUB(), 1u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 0u);
  }

  FakeUsbDevice root_ss_hub_dev = ConnectDevice(3, USB_SPEED_SUPER);
  ASSERT_OK(xhci->UsbHciConfigureHub(root_ss_hub_dev.device_id, USB_SPEED_SUPER, &hub_desc, true));
  {
    auto root_ss_hub_state = xhci->GetDeviceState(root_ss_hub_dev.device_id);
    ASSERT_TRUE(root_ss_hub_state);
    fbl::AutoLock _(&root_ss_hub_state->transaction_lock());
    const auto& hub = root_ss_hub_state->GetHubLocked();
    ASSERT_TRUE(hub.has_value());
    EXPECT_FALSE(hub->multi_tt);
    SlotContext slot_ctx = read_slot_ctx(root_ss_hub_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.HUB(), 1u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 0u);
  }

  // Single-TT High-Speed root hub keeps multi_tt = false and SlotContext MULTI_TT = 0.
  FakeUsbDevice stt_hub_dev = ConnectDevice(4, USB_SPEED_HIGH);
  ASSERT_OK(xhci->UsbHciConfigureHub(stt_hub_dev.device_id, USB_SPEED_HIGH, &hub_desc, false));
  auto stt_hub_state = xhci->GetDeviceState(stt_hub_dev.device_id);
  ASSERT_TRUE(stt_hub_state);
  {
    fbl::AutoLock _(&stt_hub_state->transaction_lock());
    const auto& hub = stt_hub_state->GetHubLocked();
    ASSERT_TRUE(hub.has_value());
    EXPECT_FALSE(hub->multi_tt);
    SlotContext slot_ctx = read_slot_ctx(stt_hub_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.HUB(), 1u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 0u);
  }

  // Low-Speed child behind Multi-TT High-Speed hub propagates multi_tt = true via
  // UsbHciHubDeviceAddedAsync and gets TT slot/port and MULTI_TT = 1.
  std::optional<HubInfo> ls_info = hub_device_added_info(hub_dev.device_id, 3, USB_SPEED_LOW);
  ASSERT_TRUE(ls_info.has_value());
  EXPECT_TRUE(ls_info->multi_tt);
  const uint8_t ls_slot = AllocateSlot();
  xhci->SetDeviceInformation(ls_slot, 3, ls_info);
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(ls_slot, 3, ls_info, false)));
  {
    auto ls_state = xhci->GetDeviceState(ls_slot - 1);
    ASSERT_TRUE(ls_state);
    fbl::AutoLock _(&ls_state->transaction_lock());
    SlotContext slot_ctx = read_slot_ctx(ls_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.CONTEXT_ENTRIES(), 1u);
    EXPECT_EQ(slot_ctx.PORTNO(), 1u);
    EXPECT_EQ(slot_ctx.SPEED(), USB_SPEED_LOW);
    EXPECT_EQ(slot_ctx.PARENT_HUB_SLOT_ID(), hub_state->GetSlot());
    EXPECT_EQ(slot_ctx.PARENT_PORT_NUMBER(), 3u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 1u);
  }

  // Full-Speed non-hub child behind Multi-TT High-Speed hub gets TT slot/port and MULTI_TT = 1.
  std::optional<HubInfo> fs_info = hub_device_added_info(hub_dev.device_id, 4, USB_SPEED_FULL);
  ASSERT_TRUE(fs_info.has_value());
  EXPECT_TRUE(fs_info->multi_tt);
  const uint8_t fs_slot = AllocateSlot();
  xhci->SetDeviceInformation(fs_slot, 4, fs_info);
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(fs_slot, 4, fs_info, false)));
  {
    auto fs_state = xhci->GetDeviceState(fs_slot - 1);
    ASSERT_TRUE(fs_state);
    fbl::AutoLock _(&fs_state->transaction_lock());
    SlotContext slot_ctx = read_slot_ctx(fs_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.PARENT_HUB_SLOT_ID(), hub_state->GetSlot());
    EXPECT_EQ(slot_ctx.PARENT_PORT_NUMBER(), 4u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 1u);
  }

  // Low-Speed child behind Single-TT High-Speed hub propagates multi_tt = false and gets TT
  // slot/port and MULTI_TT = 0.
  std::optional<HubInfo> stt_ls_info =
      hub_device_added_info(stt_hub_dev.device_id, 2, USB_SPEED_LOW);
  ASSERT_TRUE(stt_ls_info.has_value());
  EXPECT_FALSE(stt_ls_info->multi_tt);
  const uint8_t stt_ls_slot = AllocateSlot();
  xhci->SetDeviceInformation(stt_ls_slot, 2, stt_ls_info);
  ASSERT_OK(
      xhci->RunSynchronously(0, xhci->AddressDeviceCommand(stt_ls_slot, 2, stt_ls_info, false)));
  {
    auto stt_ls_state = xhci->GetDeviceState(stt_ls_slot - 1);
    ASSERT_TRUE(stt_ls_state);
    fbl::AutoLock _(&stt_ls_state->transaction_lock());
    SlotContext slot_ctx = read_slot_ctx(stt_ls_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.PARENT_HUB_SLOT_ID(), stt_hub_state->GetSlot());
    EXPECT_EQ(slot_ctx.PARENT_PORT_NUMBER(), 2u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 0u);
  }

  // Cascaded Full-Speed hub behind Multi-TT High-Speed hub clears SlotContext MULTI_TT to 0
  // when configured with HUB = 1 (even if multi_tt = true is passed), while preserving the
  // ancestor TT's multi_tt flag in tt_info for downstream tier-3 Low-/Full-Speed children.
  std::optional<HubInfo> fs_hub_info = hub_device_added_info(hub_dev.device_id, 1, USB_SPEED_FULL);
  ASSERT_TRUE(fs_hub_info.has_value());
  const uint8_t fs_hub_slot = AllocateSlot();
  xhci->SetDeviceInformation(fs_hub_slot, 1, fs_hub_info);
  ASSERT_OK(
      xhci->RunSynchronously(0, xhci->AddressDeviceCommand(fs_hub_slot, 1, fs_hub_info, false)));
  ASSERT_OK(xhci->UsbHciConfigureHub(fs_hub_slot - 1, USB_SPEED_FULL, &hub_desc, true));
  auto fs_hub_state = xhci->GetDeviceState(fs_hub_slot - 1);
  ASSERT_TRUE(fs_hub_state);
  {
    fbl::AutoLock _(&fs_hub_state->transaction_lock());
    const auto& hub = fs_hub_state->GetHubLocked();
    ASSERT_TRUE(hub.has_value());
    EXPECT_FALSE(hub->multi_tt);
    const auto& tt_info = hub->tt_info;
    ASSERT_TRUE(tt_info.has_value());
    EXPECT_EQ(tt_info->tt_slot_id, hub_state->GetSlot());
    EXPECT_EQ(tt_info->tt_port_number, 1u);
    EXPECT_TRUE(tt_info->multi_tt);
    SlotContext slot_ctx = read_slot_ctx(fs_hub_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.HUB(), 1u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 0u);
  }

  // Tier-3 Low-Speed child behind cascaded Full-Speed hub inherits ancestor HS hub's TT slot,
  // port, and MULTI_TT = 1 via UsbHciHubDeviceAddedAsync propagating tt_info even though
  // fs_hub_state->GetHubLocked()->multi_tt is false.
  std::optional<HubInfo> tier3_ls_info = hub_device_added_info(fs_hub_slot - 1, 2, USB_SPEED_LOW);
  ASSERT_TRUE(tier3_ls_info.has_value());
  EXPECT_FALSE(tier3_ls_info->multi_tt);
  ASSERT_TRUE(tier3_ls_info->tt_info.has_value());
  EXPECT_EQ(tier3_ls_info->tt_info->tt_slot_id, hub_state->GetSlot());
  EXPECT_EQ(tier3_ls_info->tt_info->tt_port_number, 1u);
  EXPECT_TRUE(tier3_ls_info->tt_info->multi_tt);
  const uint8_t tier3_ls_slot = AllocateSlot();
  xhci->SetDeviceInformation(tier3_ls_slot, 2, tier3_ls_info);
  ASSERT_OK(xhci->RunSynchronously(
      0, xhci->AddressDeviceCommand(tier3_ls_slot, 2, tier3_ls_info, false)));
  {
    auto tier3_ls_state = xhci->GetDeviceState(tier3_ls_slot - 1);
    ASSERT_TRUE(tier3_ls_state);
    fbl::AutoLock _(&tier3_ls_state->transaction_lock());
    SlotContext slot_ctx = read_slot_ctx(tier3_ls_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.PARENT_HUB_SLOT_ID(), hub_state->GetSlot());
    EXPECT_EQ(slot_ctx.PARENT_PORT_NUMBER(), 1u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 1u);
  }

  // High-Speed child behind High-Speed hub must NOT inherit TT fields even if tt_info is present.
  std::optional<HubInfo> hs_info = hub_device_added_info(hub_dev.device_id, 2, USB_SPEED_HIGH);
  ASSERT_TRUE(hs_info.has_value());
  EXPECT_FALSE(hs_info->tt_info.has_value());
  hs_info->tt_info =
      tt_info_t{.tt_slot_id = hub_state->GetSlot(), .tt_port_number = 2, .multi_tt = true};
  const uint8_t hs_slot = AllocateSlot();
  xhci->SetDeviceInformation(hs_slot, 2, hs_info);
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(hs_slot, 2, hs_info, false)));
  {
    auto hs_state = xhci->GetDeviceState(hs_slot - 1);
    ASSERT_TRUE(hs_state);
    fbl::AutoLock _(&hs_state->transaction_lock());
    SlotContext slot_ctx = read_slot_ctx(hs_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.PARENT_HUB_SLOT_ID(), 0u);
    EXPECT_EQ(slot_ctx.PARENT_PORT_NUMBER(), 0u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 0u);
  }

  // SuperSpeed child must NOT inherit TT fields even if tt_info is present.
  std::optional<HubInfo> ss_info =
      hub_device_added_info(root_ss_hub_dev.device_id, 1, USB_SPEED_SUPER);
  ASSERT_TRUE(ss_info.has_value());
  EXPECT_FALSE(ss_info->multi_tt);
  EXPECT_FALSE(ss_info->tt_info.has_value());
  ss_info->multi_tt = true;
  ss_info->tt_info =
      tt_info_t{.tt_slot_id = hub_state->GetSlot(), .tt_port_number = 1, .multi_tt = true};
  const uint8_t ss_slot = AllocateSlot();
  xhci->SetDeviceInformation(ss_slot, 1, ss_info);
  ASSERT_OK(xhci->RunSynchronously(0, xhci->AddressDeviceCommand(ss_slot, 1, ss_info, false)));
  {
    auto ss_state = xhci->GetDeviceState(ss_slot - 1);
    ASSERT_TRUE(ss_state);
    fbl::AutoLock _(&ss_state->transaction_lock());
    SlotContext slot_ctx = read_slot_ctx(ss_state->GetInputContext().get());
    EXPECT_EQ(slot_ctx.PARENT_HUB_SLOT_ID(), 0u);
    EXPECT_EQ(slot_ctx.PARENT_PORT_NUMBER(), 0u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 0u);
  }
}

TEST_F(XhciMmioHarness, UsbHciHubDeviceAddedValidationAndRouteStringClamping) {
  // UsbHciHubDeviceAdded() must reject halted/stopping controllers, invalid
  // IDs/ports (0 and > 255), invalid speeds, unconfigured/disconnecting parent
  // hubs, and hub_depth >= 5, while saturating Route String port nibbles > 15
  // to 15.
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  EXPECT_STATUS(xhci->UsbHciHubDeviceAdded(static_cast<uint32_t>(xhci->DeviceStateCount()), 1,
                                           USB_SPEED_FULL),
                ZX_ERR_INVALID_ARGS);

  // Valid-range unallocated slot must reject with ZX_ERR_IO_NOT_PRESENT.
  EXPECT_STATUS(xhci->UsbHciHubDeviceAdded(3, 1, USB_SPEED_FULL), ZX_ERR_IO_NOT_PRESENT);

  FakeUsbDevice non_hub = ConnectDevice(1, USB_SPEED_HIGH);
  EXPECT_STATUS(xhci->UsbHciHubDeviceAdded(non_hub.device_id, 1, USB_SPEED_FULL),
                ZX_ERR_IO_NOT_PRESENT);

  TestHub root_hub = ConnectConfiguredHub(/*root_port=*/2, /*num_ports=*/255);
  ASSERT_TRUE(root_hub.state);

  // Check halted/stopping guards against a live configured hub (so an
  // unallocated slot cannot shadow the guard), both synchronously and lazily
  // after UsbHciHubDeviceAddedAsync() builds its promise. Keep halt_ctrl in the
  // outer test scope because its destructor calls AllowHaltAfterReads(0)
  // without restoring FakeDevice's default USBSTS callback.
  auto halt_ctrl = InstallHaltStatusControl();
  {
    bool enumerated = false;
    SetEnumerateDeviceListener(
        [&enumerated](uint8_t, const std::optional<HubInfo>&) { enumerated = true; });
    auto clear_enum_listener = fit::defer([this] { SetEnumerateDeviceListener(nullptr); });

    xhci->SetRunningForTesting(false);
    EXPECT_STATUS(xhci->UsbHciHubDeviceAdded(root_hub.id, 1, USB_SPEED_FULL),
                  ZX_ERR_IO_NOT_PRESENT);
    xhci->SetRunningForTesting(true);

    // Build promise while running, then stop before running it to verify
    // deferred evaluation and the IsHaltedOrStopping() guard.
    auto deferred_stopped = xhci->UsbHciHubDeviceAddedAsync(root_hub.id, 1, USB_SPEED_FULL);
    xhci->SetRunningForTesting(false);
    EXPECT_STATUS(xhci->RunSynchronously(0, std::move(deferred_stopped)), ZX_ERR_IO_NOT_PRESENT);
    xhci->SetRunningForTesting(true);

    // Hold USBSTS.HCHalted == 0 while clearing USBCMD.ENABLE so this exercises
    // the stopping-before-halt state rather than already-halted.
    auto deferred_stopping = xhci->UsbHciHubDeviceAddedAsync(root_hub.id, 1, USB_SPEED_FULL);
    SetControllerEnabled(false);
    auto restore_enable = fit::defer([this] { SetControllerEnabled(true); });
    ASSERT_TRUE(xhci->Running());
    ASSERT_FALSE(xhci->IsControllerHalted());
    ASSERT_TRUE(xhci->IsHaltedOrStopping());
    EXPECT_STATUS(xhci->RunSynchronously(0, std::move(deferred_stopping)), ZX_ERR_IO_NOT_PRESENT);
    restore_enable.call();
    EXPECT_FALSE(enumerated);
  }
  ASSERT_FALSE(xhci->IsHaltedOrStopping());

  // Tier-2 hub with parent HubInfo populated but hub_configured == false must
  // reject UsbHciHubDeviceAdded().
  const uint8_t unconfigured_tier2_slot = AttachHubChild(root_hub.state, 1, 2);
  EXPECT_STATUS(xhci->UsbHciHubDeviceAdded(UsbXhci::SlotIdToDeviceId(unconfigured_tier2_slot), 1,
                                           USB_SPEED_HIGH),
                ZX_ERR_IO_NOT_PRESENT);

  EXPECT_STATUS(xhci->UsbHciHubDeviceAdded(root_hub.id, 0, USB_SPEED_FULL), ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(xhci->UsbHciHubDeviceAdded(root_hub.id, 256, USB_SPEED_FULL), ZX_ERR_INVALID_ARGS);
  for (usb_speed_t bad_speed : {static_cast<usb_speed_t>(USB_SPEED_UNDEFINED), usb_speed_t{6},
                                usb_speed_t{16}, std::numeric_limits<usb_speed_t>::max()}) {
    EXPECT_STATUS(xhci->UsbHciHubDeviceAdded(root_hub.id, 1, bad_speed), ZX_ERR_INVALID_ARGS);
  }
  {
    std::optional<uint8_t> captured_port;
    std::optional<HubInfo> captured_hub_info;
    SetEnumerateDeviceListener(
        [&captured_port, &captured_hub_info](uint8_t port, const std::optional<HubInfo>& hub_info) {
          captured_port = port;
          captured_hub_info = hub_info;
        });
    auto clear_enum_listener = fit::defer([this] { SetEnumerateDeviceListener(nullptr); });

    for (usb_speed_t valid_speed : {USB_SPEED_LOW, USB_SPEED_SUPER, USB_SPEED_ENHANCED_SUPER}) {
      captured_port.reset();
      captured_hub_info.reset();
      EXPECT_OK(xhci->UsbHciHubDeviceAdded(root_hub.id, 1, valid_speed));
      EXPECT_EQ(captured_port, std::optional<uint8_t>(1u));
      ASSERT_TRUE(captured_hub_info.has_value());
      EXPECT_EQ(captured_hub_info->speed, valid_speed);
    }

    captured_port.reset();
    captured_hub_info.reset();
    EXPECT_OK(xhci->UsbHciHubDeviceAdded(root_hub.id, 255, USB_SPEED_FULL));
    EXPECT_EQ(captured_port, std::optional<uint8_t>(255u));
    ASSERT_TRUE(captured_hub_info.has_value());
    EXPECT_EQ(captured_hub_info->parent_port_number, 255u);
    EXPECT_EQ(captured_hub_info->route_string, 15u);

    captured_port.reset();
    captured_hub_info.reset();
    EXPECT_OK(xhci->UsbHciHubDeviceAdded(root_hub.id, 16, USB_SPEED_FULL));
    EXPECT_EQ(captured_port, std::optional<uint8_t>(16u));
    ASSERT_TRUE(captured_hub_info.has_value());
    EXPECT_EQ(captured_hub_info->parent_port_number, 16u);
    EXPECT_EQ(captured_hub_info->route_string, 15u);
    EXPECT_EQ(captured_hub_info->hub_state.get(), root_hub.state.get());

    captured_port.reset();
    captured_hub_info.reset();
    EXPECT_OK(xhci->UsbHciHubDeviceAdded(root_hub.id, 15, USB_SPEED_FULL));
    EXPECT_EQ(captured_port, std::optional<uint8_t>(15u));
    ASSERT_TRUE(captured_hub_info.has_value());
    EXPECT_EQ(captured_hub_info->parent_port_number, 15u);
    EXPECT_EQ(captured_hub_info->route_string, 15u);

    // hub_depth 1..4 shift the new nibble by hub_depth * 4 bits.
    {
      fbl::AutoLock _(&root_hub.state->transaction_lock());
      std::optional<HubInfo>& hub = root_hub.state->GetHubLocked();
      ASSERT_TRUE(hub.has_value());
      hub->route_string = 0x5u;
      hub->hub_depth = 1;
    }
    captured_port.reset();
    captured_hub_info.reset();
    EXPECT_OK(xhci->UsbHciHubDeviceAdded(root_hub.id, 3, USB_SPEED_HIGH));
    EXPECT_EQ(captured_port, std::optional<uint8_t>(3u));
    ASSERT_TRUE(captured_hub_info.has_value());
    EXPECT_EQ(captured_hub_info->route_string, 0x35u);
    EXPECT_EQ(captured_hub_info->hub_depth, 1u);

    {
      fbl::AutoLock _(&root_hub.state->transaction_lock());
      std::optional<HubInfo>& hub = root_hub.state->GetHubLocked();
      ASSERT_TRUE(hub.has_value());
      hub->route_string = 0x1234u;
      hub->hub_depth = 4;
    }
    captured_port.reset();
    captured_hub_info.reset();
    EXPECT_OK(xhci->UsbHciHubDeviceAdded(root_hub.id, 2, USB_SPEED_HIGH));
    EXPECT_EQ(captured_port, std::optional<uint8_t>(2u));
    ASSERT_TRUE(captured_hub_info.has_value());
    EXPECT_EQ(captured_hub_info->route_string, 0x21234u);
    EXPECT_EQ(captured_hub_info->hub_depth, 4u);

    captured_port.reset();
    captured_hub_info.reset();
    EXPECT_OK(xhci->UsbHciHubDeviceAdded(root_hub.id, 16, USB_SPEED_HIGH));
    EXPECT_EQ(captured_port, std::optional<uint8_t>(16u));
    ASSERT_TRUE(captured_hub_info.has_value());
    EXPECT_EQ(captured_hub_info->parent_port_number, 16u);
    EXPECT_EQ(captured_hub_info->route_string, 0xF1234u);
    EXPECT_EQ(captured_hub_info->hub_depth, 4u);
  }
  for (uint8_t bad_depth : {uint8_t{5}, uint8_t{6}}) {
    {
      fbl::AutoLock _(&root_hub.state->transaction_lock());
      std::optional<HubInfo>& hub = root_hub.state->GetHubLocked();
      ASSERT_TRUE(hub.has_value());
      hub->hub_depth = bad_depth;
    }
    EXPECT_STATUS(xhci->UsbHciHubDeviceAdded(root_hub.id, 1, USB_SPEED_FULL), ZX_ERR_INVALID_ARGS);
  }
  {
    fbl::AutoLock _(&root_hub.state->transaction_lock());
    root_hub.state->GetHubLocked()->hub_depth = 0;
    root_hub.state->Disconnect();
  }
  EXPECT_STATUS(xhci->UsbHciHubDeviceAdded(root_hub.id, 1, USB_SPEED_FULL), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciMmioHarness, AddressDeviceRejectsNullHubStateWithoutTtInfo) {
  // Null hub_state without tt_info for a Low-/Full-Speed device behind a
  // High-Speed hub must return ZX_ERR_INVALID_ARGS instead of dereferencing
  // null or leaving PARENT_HUB_SLOT_ID/PORT unset, while pre-populated tt_info
  // succeeds cleanly.
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();
  const uint8_t null_hub_slot = AllocateSlot();
  xhci->SetDeviceInformation(null_hub_slot, 3, std::nullopt);
  HubInfo null_hub = {};
  null_hub.hub_state = nullptr;
  null_hub.hub_speed = USB_SPEED_HIGH;
  null_hub.rh_port = 3;
  for (usb_speed_t ls_or_fs : {USB_SPEED_LOW, USB_SPEED_FULL}) {
    null_hub.speed = ls_or_fs;
    EXPECT_STATUS(
        xhci->RunSynchronously(0, xhci->AddressDeviceCommand(null_hub_slot, 3, null_hub, true)),
        ZX_ERR_INVALID_ARGS);
    auto state = xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(null_hub_slot));
    ASSERT_TRUE(state);
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_EQ(state->GetInputContext(), nullptr);
    EXPECT_EQ(state->GetDeviceContext(), nullptr);
    EXPECT_FALSE(state->GetEndpoint().transfer_ring().active());
  }

  null_hub.speed = USB_SPEED_LOW;
  null_hub.tt_info = tt_info_t{.tt_slot_id = 7, .tt_port_number = 2, .multi_tt = true};
  ASSERT_OK(
      xhci->RunSynchronously(0, xhci->AddressDeviceCommand(null_hub_slot, 3, null_hub, true)));
  {
    auto state = xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(null_hub_slot));
    ASSERT_TRUE(state);
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_NE(state->GetInputContext(), nullptr);
    const SlotContext slot_ctx =
        ReadSlotContext(*state->GetInputContext(), xhci->slot_size_bytes());
    EXPECT_EQ(slot_ctx.PARENT_HUB_SLOT_ID(), 7u);
    EXPECT_EQ(slot_ctx.PARENT_PORT_NUMBER(), 2u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 1u);
  }

  // Caller-provided tt_info must also be preserved (not overwritten) when a
  // non-null High-Speed hub_state is present.
  TestHub hs_hub = ConnectConfiguredHub(/*root_port=*/2, /*num_ports=*/4, /*multi_tt=*/false);
  ASSERT_TRUE(hs_hub.state);
  const uint8_t preset_tt_slot = AllocateSlot();
  xhci->SetDeviceInformation(preset_tt_slot, 2, std::nullopt);
  HubInfo preset_hub = {};
  preset_hub.hub_state = hs_hub.state;
  preset_hub.speed = USB_SPEED_FULL;
  preset_hub.hub_speed = USB_SPEED_HIGH;
  preset_hub.parent_port_number = 4;
  preset_hub.rh_port = 2;
  preset_hub.multi_tt = false;
  preset_hub.tt_info = tt_info_t{.tt_slot_id = 9, .tt_port_number = 3, .multi_tt = true};
  ASSERT_OK(
      xhci->RunSynchronously(0, xhci->AddressDeviceCommand(preset_tt_slot, 2, preset_hub, true)));
  {
    auto state = xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(preset_tt_slot));
    ASSERT_TRUE(state);
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_NE(state->GetInputContext(), nullptr);
    const SlotContext slot_ctx =
        ReadSlotContext(*state->GetInputContext(), xhci->slot_size_bytes());
    EXPECT_EQ(slot_ctx.PARENT_HUB_SLOT_ID(), 9u);
    EXPECT_EQ(slot_ctx.PARENT_PORT_NUMBER(), 3u);
    EXPECT_EQ(slot_ctx.MULTI_TT(), 1u);
  }
}

TEST(XhciStartFailureTest, StartFailureCleansUpDdkInteractionDispatcher) {
  // Without pdev or pci in the incoming namespace (enforced via SetServiceValidator),
  // UsbXhci::Start() creates ddk_interaction_dispatcher_ and then returns ZX_ERR_IO_INVALID. DFv2
  // destroys UsbXhci via ~UsbXhci() without calling Stop(); ~UsbXhci() must cleanly shut down
  // ddk_interaction_dispatcher_ before ddk_interaction_shutdown_ is destroyed.
  fdf_testing::ForegroundDriverTest<EmptyTestConfig> driver_test;
  driver_test.SetServiceValidator(true);
  zx::result<> start_result =
      driver_test.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
        xhci_config::Config fake_config;
        fake_config.enable_suspend() = false;
        args.config(fake_config.ToVmo());
      });
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_IO_INVALID);
  driver_test.ShutdownAndDestroyDriver();
}

TEST_F(XhciMmioHarness, DeviceOnlineSkipsAddDeviceWhenBusCleared) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  TestHub hub = ConnectConfiguredHub(1);
  ASSERT_TRUE(hub.state);
  const uint8_t hub_child_slot = AttachHubChild(hub.state, 1, 1);
  const uint8_t root_slot = AddressRootSlot(2);

  // Close the bus interface channel as on usb-bus unbind; both hub-attached and root-hub
  // DeviceOnline() callbacks must observe the closed channel and skip AddDevice() without crashing.
  CloseBusInterface();
  ASSERT_OK(xhci->DeviceOnline(hub_child_slot, 1, USB_SPEED_FULL));
  ASSERT_OK(xhci->DeviceOnline(root_slot, 2, USB_SPEED_HIGH));
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());

  EXPECT_EQ(bus_.devices().count(hub_child_slot - 1u), 0u);
  EXPECT_EQ(bus_.devices().count(root_slot - 1u), 0u);
}

TEST_F(XhciMmioHarness, HubDeviceRemovedSerializesAndSkipsUnaddedBusDevices) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  TestHub hub = ConnectConfiguredHub(1);
  ASSERT_TRUE(hub.state);
  bus_.set_strict_remove(true);

  // (a) UsbHciHubDeviceRemoved() runs while DeviceOnline()'s PostCallback is queued behind a
  // blocker: DeviceOnline() sees IsDisconnecting() and skips bus.AddDevice(), and
  // UsbHciHubDeviceRemoved() serializes behind it, skips bus.RemoveDevice(), and returns ZX_OK.
  {
    const uint8_t blocker_slot = AllocateSlot();
    xhci->SetDeviceInformation(blocker_slot, 2, std::nullopt);
    const uint8_t queued_child_slot = AttachHubChild(hub.state, 1, 1);
    AddDeviceBlocker blocker(&bus_, blocker_slot - 1u, ZX_OK);
    ASSERT_OK(xhci->DeviceOnline(blocker_slot, 2, USB_SPEED_HIGH));
    ASSERT_OK(blocker.WaitEntered());
    ASSERT_OK(xhci->DeviceOnline(queued_child_slot, 1, USB_SPEED_FULL));
    bus_.reset_remove_device_calls();

    HubRemoveOp queued_remove(xhci, hub.id, 1, blocker.release_completion());
    ASSERT_OK(queued_remove.WaitEnqueued());
    EXPECT_EQ(xhci->GetDeviceState(queued_child_slot - 1u), nullptr);
    EXPECT_FALSE(queued_remove.IsDone());
    blocker.Release();
    ASSERT_OK(queued_remove.WaitAndJoin());
    EXPECT_OK(queued_remove.status());
    EXPECT_EQ(bus_.remove_device_calls(), 0u);
    EXPECT_EQ(bus_.devices().count(queued_child_slot - 1u), 0u);
  }

  // (b) UsbHciHubDeviceRemoved() runs while bus.AddDevice() for the child is already in-flight on
  // ddk_interaction_dispatcher_: it waits for bus.AddDevice() to finish and then removes the newly
  // registered device without returning ZX_ERR_BAD_STATE or leaving an orphan in usb-bus.
  {
    const uint8_t inflight_child_slot = AttachHubChild(hub.state, 2, 1);
    const uint32_t inflight_child_id = inflight_child_slot - 1u;
    AddDeviceBlocker blocker(&bus_, inflight_child_id, std::nullopt);
    ASSERT_OK(xhci->DeviceOnline(inflight_child_slot, 2, USB_SPEED_FULL));
    ASSERT_OK(blocker.WaitEntered());
    bus_.reset_remove_device_calls();

    HubRemoveOp inflight_remove(xhci, hub.id, 2, blocker.release_completion());
    ASSERT_OK(inflight_remove.WaitEnqueued());
    EXPECT_EQ(xhci->GetDeviceState(inflight_child_id), nullptr);
    EXPECT_FALSE(inflight_remove.IsDone());
    blocker.Release();
    ASSERT_OK(inflight_remove.WaitAndJoin());
    EXPECT_OK(inflight_remove.status());
    EXPECT_EQ(bus_.remove_device_calls(), 1u);
    EXPECT_EQ(bus_.devices().count(inflight_child_id), 0u);
  }

  // (c) Nested hub child (added to bus_) with an unadded downstream grandchild: only the added
  // nested hub is passed to bus.RemoveDevice().
  usb_hub_descriptor_t hub_desc = {};
  hub_desc.b_nbr_ports = 4;
  const uint8_t nested_hub_slot =
      AttachHubChild(hub.state, 3, 1, /*bring_online=*/true, USB_SPEED_HIGH);
  const uint32_t nested_hub_id = nested_hub_slot - 1u;
  fbl::RefPtr<DeviceState> nested_hub_state = xhci->GetDeviceState(nested_hub_id);
  ASSERT_TRUE(nested_hub_state);
  ASSERT_OK(xhci->UsbHciConfigureHub(nested_hub_id, USB_SPEED_HIGH, &hub_desc, true));
  const uint8_t unadded_grandchild_slot = AttachHubChild(nested_hub_state, 1, 1);
  bus_.reset_remove_device_calls();
  EXPECT_OK(xhci->UsbHciHubDeviceRemoved(hub.id, 3));
  EXPECT_EQ(bus_.remove_device_calls(), 1u);
  EXPECT_EQ(bus_.devices().count(nested_hub_id), 0u);
  EXPECT_EQ(xhci->GetDeviceState(nested_hub_id), nullptr);
  EXPECT_EQ(xhci->GetDeviceState(unadded_grandchild_slot - 1u), nullptr);

  // (d) RemoveSubtreeFromBusOnDdkDispatcher() error paths on registered devices: a non-ZX_OK
  // bus.RemoveDevice() on a registered downstream child logs and still removes the parent hub,
  // and a non-ZX_OK bus.RemoveDevice() on the root target propagates that status to the caller.
  const uint8_t err_hub_slot =
      AttachHubChild(hub.state, 4, 1, /*bring_online=*/true, USB_SPEED_HIGH);
  const uint32_t err_hub_id = err_hub_slot - 1u;
  fbl::RefPtr<DeviceState> err_hub_state = xhci->GetDeviceState(err_hub_id);
  ASSERT_TRUE(err_hub_state);
  ASSERT_OK(xhci->UsbHciConfigureHub(err_hub_id, USB_SPEED_HIGH, &hub_desc, true));
  const uint8_t err_grandchild_slot = AttachHubChild(err_hub_state, 1, 1, /*bring_online=*/true);
  const uint32_t err_grandchild_id = err_grandchild_slot - 1u;
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  bus_.reset_remove_device_calls();
  std::vector<uint32_t> removed_order;
  fbl::Mutex removed_order_lock;
  bus_.set_remove_device_hook([&removed_order, &removed_order_lock, err_grandchild_id,
                               err_hub_id](uint32_t device_id) -> std::optional<zx_status_t> {
    {
      fbl::AutoLock _(&removed_order_lock);
      removed_order.push_back(device_id);
    }
    if (device_id == err_grandchild_id) {
      return ZX_ERR_INTERNAL;
    }
    if (device_id == err_hub_id) {
      return ZX_ERR_IO;
    }
    return std::nullopt;
  });
  EXPECT_STATUS(xhci->UsbHciHubDeviceRemoved(hub.id, 4), ZX_ERR_IO);
  bus_.clear_remove_device_hook();
  EXPECT_EQ(bus_.remove_device_calls(), 2u);
  {
    fbl::AutoLock _(&removed_order_lock);
    ASSERT_EQ(removed_order.size(), 2u);
    EXPECT_EQ(removed_order[0], err_grandchild_id);
    EXPECT_EQ(removed_order[1], err_hub_id);
  }
  EXPECT_EQ(xhci->GetDeviceState(err_hub_id), nullptr);
  EXPECT_EQ(xhci->GetDeviceState(err_grandchild_id), nullptr);
}

TEST_F(XhciMmioHarness, HubDeviceRemovedConcurrentWithInFlightAddDevice) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  TestHub hub = ConnectConfiguredHub(2);
  ASSERT_TRUE(hub.state);
  bus_.set_strict_remove(true);
  const uint8_t child_a_slot = AttachHubChild(hub.state, 1, 2, /*bring_online=*/true);
  const uint8_t child_b_slot = AttachHubChild(hub.state, 2, 2);
  const uint32_t child_b_id = child_b_slot - 1u;

  // Concurrent UsbHciHubDeviceRemoved() for a sibling (child_a) while bus.AddDevice() for child_b
  // is in flight serializes cleanly on ddk_interaction_dispatcher_.
  bus_.reset_remove_device_calls();
  {
    AddDeviceBlocker blocker(&bus_, child_b_id, std::nullopt);
    ASSERT_OK(xhci->DeviceOnline(child_b_slot, 2, USB_SPEED_FULL));
    ASSERT_OK(blocker.WaitEntered());

    HubRemoveOp remove_a(xhci, hub.id, 1, blocker.release_completion());
    ASSERT_OK(remove_a.WaitEnqueued());
    blocker.Release();
    ASSERT_OK(remove_a.WaitAndJoin());
    EXPECT_OK(remove_a.status());
  }
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());

  EXPECT_EQ(bus_.remove_device_calls(), 1u);
  EXPECT_EQ(bus_.devices().count(child_a_slot - 1u), 0u);
  EXPECT_EQ(bus_.devices().count(child_b_id), 1u);
  EXPECT_EQ(xhci->GetDeviceState(child_a_slot - 1u), nullptr);

  // Concurrent UsbHciHubDeviceRemoved() for the same child currently inside bus.AddDevice():
  // once AddDevice() returns and marks kAdded, the queued RemoveSubtreeFromBusOnDdkDispatcher()
  // removes the newly registered device instead of leaving an orphan in usb-bus.
  const uint8_t child_c_slot = AttachHubChild(hub.state, 3, 2);
  const uint32_t child_c_id = child_c_slot - 1u;
  bus_.reset_remove_device_calls();
  {
    AddDeviceBlocker blocker(&bus_, child_c_id, std::nullopt);
    ASSERT_OK(xhci->DeviceOnline(child_c_slot, 3, USB_SPEED_FULL));
    ASSERT_OK(blocker.WaitEntered());

    HubRemoveOp remove_c(xhci, hub.id, 3, blocker.release_completion());
    ASSERT_OK(remove_c.WaitEnqueued());
    blocker.Release();
    ASSERT_OK(remove_c.WaitAndJoin());
    EXPECT_OK(remove_c.status());
  }
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());

  EXPECT_EQ(bus_.remove_device_calls(), 1u);
  EXPECT_EQ(bus_.devices().count(child_c_id), 0u);
  EXPECT_EQ(xhci->GetDeviceState(child_c_id), nullptr);
}

TEST_F(XhciMmioHarness, PartialSubtreeDrainRemovesDownstreamAndPropagatesRootError) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();
  bus_.set_strict_remove(true);

  usb_hub_descriptor_t hub_desc = {};
  hub_desc.b_nbr_ports = 4;

  // (a) UsbHciHubDeviceRemoved(): downstream grandchild DisableSlot succeeds while the nested hub
  // root DisableSlot fails on a running controller. The controller stays running, the downstream
  // child is drained and removed from bus_, and the failed root hub remains quarantined in
  // device_state_ and bus_ while root_error is propagated.
  {
    TestHub parent_hub = ConnectConfiguredHub(1);
    ASSERT_TRUE(parent_hub.state);
    const uint8_t nested_hub_slot =
        AttachHubChild(parent_hub.state, 1, 1, /*bring_online=*/true, USB_SPEED_HIGH);
    const uint32_t nested_hub_id = nested_hub_slot - 1u;
    fbl::RefPtr<DeviceState> nested_hub_state = xhci->GetDeviceState(nested_hub_id);
    ASSERT_TRUE(nested_hub_state);
    ASSERT_OK(xhci->UsbHciConfigureHub(nested_hub_id, USB_SPEED_HIGH, &hub_desc, true));
    const uint8_t grandchild_slot = AttachHubChild(nested_hub_state, 1, 1, /*bring_online=*/true);
    const uint32_t grandchild_id = grandchild_slot - 1u;
    ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
    ASSERT_EQ(bus_.devices().count(nested_hub_id), 1u);
    ASSERT_EQ(bus_.devices().count(grandchild_id), 1u);

    doorbell->fail_disable_slot_id.store(nested_hub_slot, std::memory_order_release);
    bus_.reset_remove_device_calls();
    EXPECT_STATUS(xhci->UsbHciHubDeviceRemoved(parent_hub.id, 1), ZX_ERR_IO);
    doorbell->fail_disable_slot_id.store(0, std::memory_order_release);

    EXPECT_TRUE(xhci->Running());
    EXPECT_FALSE(xhci->IsControllerHalted());
    EXPECT_EQ(bus_.remove_device_calls(), 1u);
    EXPECT_EQ(bus_.devices().count(grandchild_id), 0u);
    EXPECT_EQ(xhci->GetDeviceState(grandchild_id), nullptr);
    EXPECT_EQ(bus_.devices().count(nested_hub_id), 1u);
    EXPECT_NE(xhci->GetDeviceState(nested_hub_id), nullptr);
  }

  // (b) DeviceOffline(): same partial subtree drain when the root hub's DisableSlot fails while
  // its registered downstream child succeeds.
  {
    TestHub offline_hub = ConnectConfiguredHub(2);
    ASSERT_TRUE(offline_hub.state);
    const uint8_t child_slot = AttachHubChild(offline_hub.state, 1, 2, /*bring_online=*/true);
    const uint32_t child_id = child_slot - 1u;
    ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
    ASSERT_EQ(bus_.devices().count(offline_hub.id), 1u);
    ASSERT_EQ(bus_.devices().count(child_id), 1u);

    doorbell->fail_disable_slot_id.store(offline_hub.slot, std::memory_order_release);
    bus_.reset_remove_device_calls();
    auto offline = RunDeviceOfflineAndFlush(offline_hub.slot);
    doorbell->fail_disable_slot_id.store(0, std::memory_order_release);

    EXPECT_TRUE(offline->is_error.load(std::memory_order_acquire));
    EXPECT_STATUS(offline->status.load(std::memory_order_acquire), ZX_ERR_IO);
    EXPECT_TRUE(xhci->Running());
    EXPECT_FALSE(xhci->IsControllerHalted());
    EXPECT_EQ(bus_.remove_device_calls(), 1u);
    EXPECT_EQ(bus_.devices().count(child_id), 0u);
    EXPECT_EQ(xhci->GetDeviceState(child_id), nullptr);
    EXPECT_EQ(bus_.devices().count(offline_hub.id), 1u);
    EXPECT_NE(xhci->GetDeviceState(offline_hub.id), nullptr);
  }
}

TEST_F(XhciMmioHarness, DeviceOfflineSkipsUnaddedBusDevicesAndResolvesOnStop) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  // (a) DeviceOffline() runs while DeviceOnline()'s PostCallback is queued behind a blocker: the
  // online callback sees IsDisconnecting() and skips bus.AddDevice(), and DeviceOffline() skips
  // bus.RemoveDevice() under strict_remove.
  bus_.set_strict_remove(true);
  {
    const uint8_t skip_blocker_slot = AllocateSlot();
    xhci->SetDeviceInformation(skip_blocker_slot, 2, std::nullopt);
    const uint8_t skip_offline_slot = AddressRootSlot(2);
    AddDeviceBlocker blocker(&bus_, skip_blocker_slot - 1u, ZX_OK);
    ASSERT_OK(xhci->DeviceOnline(skip_blocker_slot, 2, USB_SPEED_HIGH));
    ASSERT_OK(blocker.WaitEntered());
    ASSERT_OK(xhci->DeviceOnline(skip_offline_slot, 2, USB_SPEED_HIGH));
    bus_.reset_remove_device_calls();
    auto skip_offline = ScheduleDeviceOffline(skip_offline_slot);
    xhci->RunUntilIdle();
    blocker.Release();
    ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
    xhci->RunUntilIdle();
    ASSERT_OK(skip_offline->completion.Wait(zx::sec(5)));
    EXPECT_OK(skip_offline->status.load(std::memory_order_acquire));
    EXPECT_EQ(bus_.remove_device_calls(), 0u);
    EXPECT_FALSE(xhci->IsHaltedOrStopping());
  }

  // (b) Steady-state bus.AddDevice() failure while running_ == true leaves
  // bus_registration_state_ at kNotAdded so a subsequent DeviceOffline() skips bus.RemoveDevice()
  // under strict_remove.
  {
    const uint8_t fail_add_slot = AddressRootSlot(3);
    bus_.set_add_device_hook(
        [target_id = fail_add_slot - 1u](uint32_t device_id, uint32_t /*hub_id*/,
                                         usb_speed_t /*speed*/) -> std::optional<zx_status_t> {
          return device_id == target_id ? std::optional<zx_status_t>(ZX_ERR_IO) : std::nullopt;
        });
    ASSERT_OK(xhci->DeviceOnline(fail_add_slot, 3, USB_SPEED_HIGH));
    ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
    bus_.clear_add_device_hook();
    EXPECT_EQ(bus_.devices().count(fail_add_slot - 1u), 0u);
    bus_.reset_remove_device_calls();
    auto fail_add_offline = ScheduleDeviceOffline(fail_add_slot);
    xhci->RunUntilIdle();
    ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
    xhci->RunUntilIdle();
    ASSERT_OK(fail_add_offline->completion.Wait(zx::sec(5)));
    EXPECT_FALSE(fail_add_offline->is_error.load(std::memory_order_acquire));
    EXPECT_OK(fail_add_offline->status.load(std::memory_order_acquire));
    EXPECT_EQ(bus_.remove_device_calls(), 0u);
    EXPECT_EQ(xhci->GetDeviceState(fail_add_slot - 1u), nullptr);
  }

  // (c) Hub-attached child whose bus.AddDevice() was never called is not passed to
  // bus.RemoveDevice() when the parent hub goes offline (only the parent hub is removed).
  TestHub strict_hub = ConnectConfiguredHub(4);
  ASSERT_TRUE(strict_hub.state);
  (void)AttachHubChild(strict_hub.state, 1, 4);
  bus_.reset_remove_device_calls();
  RunDeviceOffline(strict_hub.slot);
  EXPECT_EQ(bus_.remove_device_calls(), 1u);
  EXPECT_FALSE(xhci->IsHaltedOrStopping());
  bus_.set_strict_remove(false);

  // (d) StopDriver() while ddk_interaction_dispatcher_ is blocked in bus.AddDevice() with queued
  // DeviceOnline(), DeviceOffline(), and UsbHciHubDeviceRemoved() callbacks: queued DeviceOnline()
  // skips bus.AddDevice(), UsbHciHubDeviceRemoved() wakes cleanly with ZX_OK, and queued
  // DeviceOffline() promises resolve cleanly instead of abandoning downstream continuations.
  TestHub stop_hub = ConnectConfiguredHub(1);
  ASSERT_TRUE(stop_hub.state);
  const uint8_t hub_child_slot = AttachHubChild(stop_hub.state, 1, 1);
  const uint8_t blocked_slot = AddressRootSlot(2);
  const uint8_t queued_online_slot = AddressRootSlot(3);
  const uint8_t queued_offline_slot = AddressRootSlot(4);

  AddDeviceBlocker blocker(&bus_, blocked_slot - 1u, ZX_ERR_IO);
  ASSERT_OK(xhci->DeviceOnline(blocked_slot, 2, USB_SPEED_HIGH));
  ASSERT_OK(blocker.WaitEntered());
  ASSERT_OK(xhci->DeviceOnline(queued_online_slot, 3, USB_SPEED_HIGH));

  auto queued_offline = ScheduleDeviceOffline(queued_offline_slot);
  xhci->RunUntilIdle();
  EXPECT_EQ(xhci->GetDeviceState(queued_offline_slot - 1u), nullptr);
  EXPECT_FALSE(queued_offline->done.load(std::memory_order_acquire));

  HubRemoveOp stop_remove(xhci, stop_hub.id, 1, blocker.release_completion());
  ASSERT_OK(stop_remove.WaitEnqueued());
  EXPECT_EQ(xhci->GetDeviceState(hub_child_slot - 1u), nullptr);
  EXPECT_FALSE(stop_remove.IsDone());

  // Release bus.AddDevice() once ShutdownDdkInteractionDispatcher() initiates dispatcher shutdown
  // so the queued callbacks are canceled by dispatcher shutdown rather than executing normally.
  std::thread release_on_stop([xhci, release = blocker.release_completion()] {
    WaitUntil([xhci] { return xhci->IsDdkInteractionShuttingDownForTesting(); });
    release->Signal();
  });
  auto join_release = fit::defer([release = blocker.release_completion(), &release_on_stop] {
    release->Signal();
    if (release_on_stop.joinable()) {
      release_on_stop.join();
    }
  });

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  release_on_stop.join();
  ASSERT_OK(stop_remove.WaitAndJoin());

  EXPECT_OK(stop_remove.status());
  EXPECT_EQ(bus_.devices().count(queued_online_slot - 1u), 0u);
  EXPECT_TRUE(queued_offline->done.load(std::memory_order_acquire));
  EXPECT_TRUE(queued_offline->is_error.load(std::memory_order_acquire));
  EXPECT_STATUS(queued_offline->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciMmioHarness, SetInterfaceLifecycleAndPeerClosedHandling) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  // (a) Calling SetInterface while an active UsbHciInterface channel is already open fails with
  // ZX_ERR_ALREADY_BOUND and leaves the existing binding intact.
  EXPECT_STATUS(TryRegisterBusInterface(), ZX_ERR_ALREADY_BOUND);
  EXPECT_TRUE(xhci->IsBusInterfaceValidForTesting());

  // (b) Closing the UsbHciInterface server end while an AddDevice() call is in flight unblocks
  // ddk_interaction_dispatcher_ cleanly with PEER_CLOSED and prevents queued DeviceOnline()
  // callbacks behind it from invoking AddDevice().
  {
    const uint8_t in_flight_slot = AddressRootSlot(1);
    const uint8_t queued_slot = AddressRootSlot(2);
    auto stalled_entered = std::make_shared<libsync::Completion>();
    bus_.set_stall_add_device(in_flight_slot - 1u, stalled_entered);
    auto clear_stall = fit::defer([this] {
      bus_.clear_stall_add_device();
      CloseBusInterface();
    });

    ASSERT_OK(xhci->DeviceOnline(in_flight_slot, 1, USB_SPEED_HIGH));
    ASSERT_OK(stalled_entered->Wait(zx::sec(5)));
    ASSERT_OK(xhci->DeviceOnline(queued_slot, 2, USB_SPEED_HIGH));

    CloseBusInterface();
    EXPECT_FALSE(xhci->IsBusInterfaceValidForTesting());
    ASSERT_OK(xhci->FlushDdkCallbacksForTesting(zx::sec(5)));
    EXPECT_EQ(bus_.devices().count(in_flight_slot - 1u), 0u);
    EXPECT_EQ(bus_.devices().count(queued_slot - 1u), 0u);
  }

  // (c) After the previous UsbHciInterface peer closes, a fresh SetInterface() succeeds and
  // delivers subsequent DeviceOnline() notifications.
  {
    ASSERT_OK(TryRegisterBusInterface());
    EXPECT_TRUE(xhci->IsBusInterfaceValidForTesting());

    const uint8_t rebound_slot = AddressRootSlot(3);
    bus_.reset();
    ASSERT_OK(xhci->DeviceOnline(rebound_slot, 3, USB_SPEED_HIGH));

    EXPECT_OK(driver_test().RunOnBackgroundDispatcherSync([this] { bus_.wait(); }));
    EXPECT_EQ(bus_.devices().count(rebound_slot - 1u), 1u);
  }

  // (d) Stopping the driver clears the bus interface client and rejects subsequent SetInterface().
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  EXPECT_FALSE(xhci->IsBusInterfaceValidForTesting());
}

TEST_F(XhciMmioHarness, SetInterfaceGuardsAgainstSurpriseRemovalTimeoutAndStop) {
  UsbXhci* xhci = driver_test().driver();
  constexpr auto kUsbCmd = 7 * sizeof(uint32_t);
  constexpr auto kUsbSts = 8 * sizeof(uint32_t);
  constexpr uint8_t kCapLength = 0x1c;

  // Release the initial bus registration from SetUp() so we can exercise SetInterface() directly.
  CloseBusInterface();
  ASSERT_FALSE(xhci->IsBusInterfaceValidForTesting());

  struct MmioControl {
    std::atomic<uint32_t> cmd_read_value{0};
    std::atomic<uint32_t> sts_read_value{0};
    std::atomic<size_t> cmd_writes{0};
  };
  auto mmio_ctrl = std::make_shared<MmioControl>();
  driver_test().RunInEnvironmentTypeContext([mmio_ctrl](XhciTestEnvironment& env) {
    env.fake_device().region()[kUsbCmd].SetReadCallback(
        [mmio_ctrl] { return mmio_ctrl->cmd_read_value.load(std::memory_order_acquire); });
    env.fake_device().region()[kUsbCmd].SetWriteCallback([mmio_ctrl](uint64_t /*value*/) {
      mmio_ctrl->cmd_writes.fetch_add(1, std::memory_order_acq_rel);
    });
    env.fake_device().region()[kUsbSts].SetReadCallback(
        [mmio_ctrl] { return mmio_ctrl->sts_read_value.load(std::memory_order_acquire); });
  });

  // (a) USBCMD == 0xFFFFFFFF (PCIe surprise removal): skip RMW write, roll back bus_, and return
  // ZX_ERR_IO_NOT_PRESENT without hanging.
  mmio_ctrl->cmd_read_value.store(std::numeric_limits<uint32_t>::max(), std::memory_order_release);
  mmio_ctrl->sts_read_value.store(std::numeric_limits<uint32_t>::max(), std::memory_order_release);
  mmio_ctrl->cmd_writes.store(0, std::memory_order_release);
  EXPECT_STATUS(TryRegisterBusInterface(), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(mmio_ctrl->cmd_writes.load(std::memory_order_acquire), 0u);
  EXPECT_FALSE(xhci->IsBusInterfaceValidForTesting());
  CloseBusInterface();

  // (b) USBCMD readable, but USBSTS == 0xFFFFFFFF: roll back bus_ and return ZX_ERR_IO_NOT_PRESENT.
  mmio_ctrl->cmd_read_value.store(0, std::memory_order_release);
  mmio_ctrl->sts_read_value.store(std::numeric_limits<uint32_t>::max(), std::memory_order_release);
  mmio_ctrl->cmd_writes.store(0, std::memory_order_release);
  EXPECT_STATUS(TryRegisterBusInterface(), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(mmio_ctrl->cmd_writes.load(std::memory_order_acquire), 1u);
  EXPECT_FALSE(xhci->IsBusInterfaceValidForTesting());
  CloseBusInterface();

  // (c) USBSTS.HCHalted stays 1 past start timeout: poll asynchronously, time out with
  // ZX_ERR_TIMED_OUT, and roll back bus_.
  const uint32_t halted_sts = USBSTS::Get(kCapLength).FromValue(0).set_HCHalted(1).reg_value();
  mmio_ctrl->cmd_read_value.store(0, std::memory_order_release);
  mmio_ctrl->sts_read_value.store(halted_sts, std::memory_order_release);
  xhci->SetStartTimeoutForTesting(zx::msec(10));
  EXPECT_STATUS(TryRegisterBusInterface(), ZX_ERR_TIMED_OUT);
  EXPECT_FALSE(xhci->IsSetInterfacePollActiveForTesting());
  EXPECT_FALSE(xhci->IsBusInterfaceValidForTesting());
  CloseBusInterface();

  // (d) While SetInterface() is polling HCHalted asynchronously, StopDriver() runs immediately
  // without wedging, cancels the poll, clears bus_, and completes SetInterface() with
  // ZX_ERR_BAD_STATE.
  xhci->SetStartTimeoutForTesting(zx::sec(15));
  zx::result hci_client_end =
      driver_test().Connect<fuchsia_hardware_usb_hci::UsbHciService::Device>();
  ASSERT_OK(hci_client_end);
  fidl::Client<fuchsia_hardware_usb_hci::UsbHci> hci_client(
      std::move(*hci_client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  auto [bus_client_end, bus_server_end] =
      fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHciInterface>::Create();
  bool set_intf_done = false;
  zx_status_t set_intf_status = ZX_OK;
  hci_client->SetInterface({std::move(bus_client_end)})
      .ThenExactlyOnce([&](fidl::Result<fuchsia_hardware_usb_hci::UsbHci::SetInterface>& result) {
        ASSERT_TRUE(result.is_error());
        ASSERT_TRUE(result.error_value().is_domain_error())
            << result.error_value().FormatDescription();
        set_intf_status = result.error_value().domain_error();
        set_intf_done = true;
      });

  driver_test().runtime().RunUntil([&] { return xhci->IsSetInterfacePollActiveForTesting(); });
  EXPECT_FALSE(set_intf_done);

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  driver_test().runtime().RunUntil([&] { return set_intf_done; });
  EXPECT_EQ(set_intf_status, ZX_ERR_BAD_STATE);
  EXPECT_FALSE(xhci->IsSetInterfacePollActiveForTesting());
  EXPECT_FALSE(xhci->IsBusInterfaceValidForTesting());
}

TEST_F(XhciMmioHarness, Writes64BitDmaPointersHiBeforeLoOnNonCoherentPlatform) {
  fdf::MmioBuffer mmio =
      driver_test().RunInEnvironmentTypeContext<fdf::MmioBuffer>([](XhciTestEnvironment& env) {
        EXPECT_TRUE(env.fake_device().dcbaa_wrote_hi_before_lo());
        EXPECT_TRUE(env.fake_device().crcr_wrote_hi_before_lo());
        EXPECT_FALSE(env.fake_device().dcbaa_hi_pending());
        EXPECT_FALSE(env.fake_device().crcr_hi_pending());
        EXPECT_NE(env.fake_device().dcbaa_phys(), 0u);
        EXPECT_NE(env.fake_device().crcr(), nullptr);
        return env.fake_device().mmio();
      });

  UsbXhci* xhci = driver_test().driver();
  constexpr uint8_t kCapLength = 0x1c;
  constexpr zx_paddr_t kHighDcbaa = 0x8'1234'5640ULL;
  constexpr zx_paddr_t kHighCrcr = 0x9'ABCD'EF40ULL;

  // Non-coherent platform controller writes HI (+0x4) before LO (+0x0) for addresses > 4 GiB.
  driver_test().RunInEnvironmentTypeContext(
      [](XhciTestEnvironment& env) { env.fake_device().Reset64BitWriteTracking(); });
  xhci->Write64Reg(&mmio, DCBAAP::Get(kCapLength).FromValue(0).set_PTR(kHighDcbaa));
  xhci->Write64Reg(&mmio, CRCR::Get(kCapLength).FromValue(0).set_PTR(kHighCrcr));
  driver_test().RunInEnvironmentTypeContext([&](XhciTestEnvironment& env) {
    EXPECT_TRUE(env.fake_device().dcbaa_wrote_hi_before_lo());
    EXPECT_FALSE(env.fake_device().dcbaa_hi_pending());
    EXPECT_EQ(env.fake_device().dcbaa_hi(), 0x8u);
    EXPECT_EQ(env.fake_device().dcbaa_phys(), kHighDcbaa);

    EXPECT_TRUE(env.fake_device().crcr_wrote_hi_before_lo());
    EXPECT_FALSE(env.fake_device().crcr_hi_pending());
    EXPECT_EQ(env.fake_device().crcr_hi(), 0x9u);
    EXPECT_EQ(env.fake_device().crcr_phys(), kHighCrcr);
  });

  // Coherent controller retains single 64-bit Qword store (HI register is not written separately),
  // and a subsequent < 4 GiB 64-bit Qword write without Reset64BitWriteTracking() does not merge
  // stale |hi| from the prior non-coherent write.
  auto restore_coherency =
      fit::defer([xhci] { xhci->SetHasCoherentCacheForTesting(/*coherent=*/false); });
  xhci->SetHasCoherentCacheForTesting(/*coherent=*/true);
  constexpr zx_paddr_t kCoherentDcbaa = 0xA'2233'4440ULL;
  constexpr zx_paddr_t kCoherentCrcr = 0xB'5566'7740ULL;
  driver_test().RunInEnvironmentTypeContext(
      [](XhciTestEnvironment& env) { env.fake_device().Reset64BitWriteTracking(); });
  xhci->Write64Reg(&mmio, DCBAAP::Get(kCapLength).FromValue(0).set_PTR(kCoherentDcbaa));
  xhci->Write64Reg(&mmio, CRCR::Get(kCapLength).FromValue(0).set_PTR(kCoherentCrcr));
  driver_test().RunInEnvironmentTypeContext([&](XhciTestEnvironment& env) {
    EXPECT_FALSE(env.fake_device().dcbaa_wrote_hi_before_lo());
    EXPECT_FALSE(env.fake_device().dcbaa_hi_pending());
    EXPECT_EQ(env.fake_device().dcbaa_hi(), 0u);
    EXPECT_EQ(env.fake_device().dcbaa_phys(), kCoherentDcbaa);

    EXPECT_FALSE(env.fake_device().crcr_wrote_hi_before_lo());
    EXPECT_FALSE(env.fake_device().crcr_hi_pending());
    EXPECT_EQ(env.fake_device().crcr_hi(), 0u);
    EXPECT_EQ(env.fake_device().crcr_phys(), kCoherentCrcr);
  });

  xhci->SetHasCoherentCacheForTesting(/*coherent=*/false);
  xhci->Write64Reg(&mmio, DCBAAP::Get(kCapLength).FromValue(0).set_PTR(kHighDcbaa));
  xhci->SetHasCoherentCacheForTesting(/*coherent=*/true);
  constexpr zx_paddr_t kLowCoherentDcbaa = 0x0'2233'4440ULL;
  xhci->Write64Reg(&mmio, DCBAAP::Get(kCapLength).FromValue(0).set_PTR(kLowCoherentDcbaa));
  driver_test().RunInEnvironmentTypeContext([&](XhciTestEnvironment& env) {
    EXPECT_FALSE(env.fake_device().dcbaa_wrote_hi_before_lo());
    EXPECT_FALSE(env.fake_device().dcbaa_hi_pending());
    EXPECT_EQ(env.fake_device().dcbaa_phys(), kLowCoherentDcbaa);
  });
}

// Verify initial EP0 MAX_PACKET_SIZE matches port and hub-child speed prior to
// GetMaxPacketSize() (USB 2.0 §5.5.3; xHCI 1.2 §4.3.3).
TEST_F(XhciMmioHarness, InitialEp0MaxPacketSizeMatchesPortSpeed) {
  auto cleanup = InstallCommandDoorbellListener();
  UsbXhci* xhci = driver_test().driver();

  struct Case {
    uint8_t port;
    usb_speed_t port_speed;
    std::optional<HubInfo> hub_info;
    uint32_t expected_mps;
  };
  auto run_case = [&](const Case& c) {
    const usb_speed_t effective_speed = c.hub_info ? c.hub_info->speed : c.port_speed;
    SCOPED_TRACE(::testing::Message()
                 << "port=" << static_cast<int>(c.port) << " port_speed=" << c.port_speed
                 << " effective_speed=" << effective_speed << " hub=" << c.hub_info.has_value());
    driver_test().RunInEnvironmentTypeContext(
        [&](XhciTestEnvironment& env) { env.fake_device().set_port_speed(c.port, c.port_speed); });
    const uint8_t slot = AllocateSlot();
    xhci->SetDeviceInformation(slot, c.port, c.hub_info);
    ASSERT_OK(
        xhci->RunSynchronously(0, xhci->AddressDeviceCommand(slot, c.port, c.hub_info, false)));

    auto state = xhci->GetDeviceState(slot - 1);
    ASSERT_TRUE(state);
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_NE(state->GetInputContext(), nullptr);
    const EndpointContext ep0_ctx =
        ReadEndpointContext(*state->GetInputContext(), xhci->slot_size_bytes(), 0);
    EXPECT_EQ(ep0_ctx.MAX_PACKET_SIZE(), c.expected_mps);
  };

  for (const Case& c : {
           Case{
               .port = 1,
               .port_speed = USB_SPEED_LOW,
               .hub_info = std::nullopt,
               .expected_mps = 8,
           },
           Case{
               .port = 2,
               .port_speed = USB_SPEED_FULL,
               .hub_info = std::nullopt,
               .expected_mps = 8,
           },
           Case{
               .port = 3,
               .port_speed = USB_SPEED_HIGH,
               .hub_info = std::nullopt,
               .expected_mps = 64,
           },
           Case{
               .port = 4,
               .port_speed = USB_SPEED_SUPER,
               .hub_info = std::nullopt,
               .expected_mps = 512,
           },
           // TODO(https://fxbug.dev/42109653): Expect 512 once SSP is handled.
           Case{
               .port = 2,
               .port_speed = USB_SPEED_ENHANCED_SUPER,
               .hub_info = std::nullopt,
               .expected_mps = 8,
           },
       }) {
    ASSERT_NO_FATAL_FAILURE(run_case(c));
  }

  // Exercise FS/LS/HS children behind an HS hub on ports whose underlying
  // root-port speeds differ so hub_info->speed overrides GetPortSpeed(port).
  TestHub hs_hub = ConnectConfiguredHub(/*root_port=*/3);
  ASSERT_TRUE(hs_hub.state);
  auto hub_child = [&](uint8_t parent_port, usb_speed_t speed) {
    HubInfo info = {};
    info.hub_state = hs_hub.state;
    info.speed = speed;
    info.hub_speed = USB_SPEED_HIGH;
    info.rh_port = 3;
    info.parent_port_number = parent_port;
    return info;
  };
  for (const Case& c : {
           Case{
               .port = 1,
               .port_speed = USB_SPEED_HIGH,
               .hub_info = hub_child(1, USB_SPEED_FULL),
               .expected_mps = 8,
           },
           Case{
               .port = 2,
               .port_speed = USB_SPEED_SUPER,
               .hub_info = hub_child(2, USB_SPEED_LOW),
               .expected_mps = 8,
           },
           Case{
               .port = 4,
               .port_speed = USB_SPEED_LOW,
               .hub_info = hub_child(4, USB_SPEED_HIGH),
               .expected_mps = 64,
           },
       }) {
    ASSERT_NO_FATAL_FAILURE(run_case(c));
  }
}

TEST_F(XhciMmioHarness, PostDelayedTaskChecksBoundsAndForwardsToInterrupter) {
  UsbXhci* xhci = driver_test().driver();
  ASSERT_GE(xhci->irq_count(), 1u);
  EXPECT_EQ(xhci->PostDelayedTask(xhci->irq_count(), zx::time::infinite(), [] {}),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(xhci->PostDelayedTask(999, zx::time::infinite(), [] {}), ZX_ERR_INVALID_ARGS);
  EXPECT_OK(xhci->PostDelayedTask(0, zx::time::infinite(), [] {}));
  xhci->interrupter(0).Stop();
  EXPECT_EQ(xhci->PostDelayedTask(0, zx::time::infinite(), [] {}), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciMmioHarness, DeviceOfflineWakesPrimaryInterrupterOnSuccessAndRemoveError) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  struct WakeCall {
    uint16_t interrupter;
    zx::time deadline;
    fit::closure task;
  };
  struct WakeCapture {
    fbl::Mutex lock;
    std::vector<WakeCall> calls __TA_GUARDED(lock);
    std::optional<zx_status_t> status_override __TA_GUARDED(lock);
    libsync::Completion posted;
    libsync::Completion release_post;
  };
  auto capture = std::make_shared<WakeCapture>();
  auto clear_wake_hook = fit::defer([this] { ClearPostDelayedTaskHook(); });
  SetPostDelayedTaskHook([capture](uint16_t interrupter, zx::time deadline,
                                   fit::closure task) -> std::optional<zx_status_t> {
    std::optional<zx_status_t> status;
    {
      fbl::AutoLock _(&capture->lock);
      capture->calls.push_back(
          WakeCall{.interrupter = interrupter, .deadline = deadline, .task = std::move(task)});
      status = capture->status_override;
    }
    capture->posted.Signal();
    // Block the ddk_interaction_dispatcher_ thread so running the captured wake
    // task on the test thread deterministically fails if PostDelayedTask() were
    // moved ahead of completer.complete_*().
    capture->release_post.Wait();
    return status;
  });

  auto run_case = [&](uint8_t port, std::optional<zx_status_t> remove_status,
                      std::optional<zx_status_t> wake_status_override,
                      zx_status_t expected_status) {
    SCOPED_TRACE(static_cast<int>(port));
    {
      fbl::AutoLock _(&capture->lock);
      capture->calls.clear();
      capture->status_override = wake_status_override;
      capture->posted.Reset();
      capture->release_post.Reset();
    }
    auto release_post = fit::defer([capture] { capture->release_post.Signal(); });

    const uint8_t slot = AddressRootSlot(port);
    ASSERT_OK(xhci->DeviceOnline(slot, port, USB_SPEED_HIGH));
    ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
    bus_.reset_remove_device_calls();

    // Gate RemoveDevice so ddk_interaction_dispatcher_ cannot complete the
    // bridge before the first RunUntilIdle() returns.
    auto remove_gate = std::make_shared<libsync::Completion>();
    auto clear_remove_hook = fit::defer([this] { bus_.clear_remove_device_hook(); });
    auto release_remove = fit::defer([remove_gate] { remove_gate->Signal(); });
    bus_.set_remove_device_hook([target_id = slot - 1u, remove_status,
                                 remove_gate](uint32_t device_id) -> std::optional<zx_status_t> {
      if (device_id == target_id) {
        remove_gate->Wait();
        return remove_status;
      }
      return std::nullopt;
    });

    auto offline = ScheduleDeviceOffline(slot);
    xhci->RunUntilIdle();
    EXPECT_FALSE(offline->done.load(std::memory_order_acquire));
    release_remove.call();

    capture->posted.Wait();
    EXPECT_FALSE(offline->done.load(std::memory_order_acquire));

    fit::closure wake_task;
    {
      fbl::AutoLock _(&capture->lock);
      ASSERT_EQ(capture->calls.size(), 1u);
      EXPECT_EQ(capture->calls[0].interrupter, kPrimaryInterrupter);
      EXPECT_EQ(capture->calls[0].deadline, zx::time::infinite_past());
      wake_task = std::move(capture->calls[0].task);
    }
    ASSERT_TRUE(wake_task);
    wake_task();
    EXPECT_TRUE(offline->done.load(std::memory_order_acquire));
    EXPECT_EQ(offline->is_error.load(std::memory_order_acquire), expected_status != ZX_OK);
    EXPECT_EQ(offline->status.load(std::memory_order_acquire), expected_status);
    EXPECT_EQ(bus_.remove_device_calls(), 1u);
    EXPECT_EQ(bus_.devices().count(slot - 1u), 0u);

    release_post.call();
    ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
    EXPECT_FALSE(xhci->IsHaltedOrStopping());
  };

  ASSERT_NO_FATAL_FAILURE(run_case(/*port=*/2, std::nullopt, ZX_OK, ZX_OK));
  ASSERT_NO_FATAL_FAILURE(run_case(/*port=*/3, ZX_ERR_IO, ZX_OK, ZX_ERR_IO));
  ASSERT_NO_FATAL_FAILURE(run_case(/*port=*/4, std::nullopt, ZX_ERR_INTERNAL, ZX_OK));
}

TEST_F(XhciMmioHarness, DeviceOfflineHandlesStoppedPrimaryInterrupterWake) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();
  const uint8_t slot = AddressRootSlot(2);
  ASSERT_OK(xhci->DeviceOnline(slot, 2, USB_SPEED_HIGH));
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  bus_.reset_remove_device_calls();

  auto wake_calls = std::make_shared<std::atomic<size_t>>(0);
  auto clear_wake_hook = fit::defer([this] { ClearPostDelayedTaskHook(); });
  SetPostDelayedTaskHook([wake_calls](uint16_t, zx::time, fit::closure) {
    wake_calls->fetch_add(1, std::memory_order_release);
    return std::optional<zx_status_t>(ZX_OK);
  });

  auto remove_gate = std::make_shared<libsync::Completion>();
  auto clear_remove_hook = fit::defer([this] { bus_.clear_remove_device_hook(); });
  auto release_remove = fit::defer([remove_gate] { remove_gate->Signal(); });
  bus_.set_remove_device_hook(
      [target_id = slot - 1u, remove_gate](uint32_t device_id) -> std::optional<zx_status_t> {
        if (device_id == target_id) {
          remove_gate->Wait();
        }
        return std::nullopt;
      });

  xhci->interrupter(kPrimaryInterrupter).Stop();
  auto offline = ScheduleDeviceOffline(slot);
  // Use the single-interrupter overload because 0-arg RunUntilIdle() skips
  // stopped interrupters (mirroring DrainUntilQuiescent()).
  xhci->RunUntilIdle(kPrimaryInterrupter);
  EXPECT_FALSE(offline->done.load(std::memory_order_acquire));
  release_remove.call();
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());

  EXPECT_EQ(wake_calls->load(std::memory_order_acquire), 0u);
  EXPECT_EQ(bus_.remove_device_calls(), 1u);
  EXPECT_EQ(bus_.devices().count(slot - 1u), 0u);
  EXPECT_FALSE(offline->done.load(std::memory_order_acquire));

  xhci->RunUntilIdle(kPrimaryInterrupter);
  EXPECT_TRUE(offline->done.load(std::memory_order_acquire));
  EXPECT_FALSE(offline->is_error.load(std::memory_order_acquire));
  EXPECT_OK(offline->status.load(std::memory_order_acquire));
  EXPECT_FALSE(xhci->IsHaltedOrStopping());
}

TEST_F(XhciMmioHarness, HaltControllerSkipsRmwOnSurpriseRemovalAllOnesRead) {
  constexpr auto kUsbCmd = 7 * sizeof(uint32_t);
  constexpr auto kUsbSts = 8 * sizeof(uint32_t);
  auto wrote_usbcmd = std::make_shared<std::atomic<bool>>(false);
  driver_test().RunInEnvironmentTypeContext([wrote_usbcmd](XhciTestEnvironment& env) {
    env.fake_device().region()[kUsbCmd].SetReadCallback([] { return UINT32_MAX; });
    env.fake_device().region()[kUsbCmd].SetWriteCallback(
        [wrote_usbcmd](uint64_t) { wrote_usbcmd->store(true, std::memory_order_release); });
    env.fake_device().region()[kUsbSts].SetReadCallback([] { return UINT32_MAX; });
  });

  driver_test().driver()->Shutdown(ZX_ERR_IO_NOT_PRESENT);
  EXPECT_FALSE(driver_test().driver()->Running());
  EXPECT_FALSE(wrote_usbcmd->load(std::memory_order_acquire));
}

class XhciResetPollPhyMmioHarness : public XhciMmioHarness {
 public:
  void SetUp() override {
    driver_test().RunInEnvironmentTypeContext(
        [](XhciTestEnvironment& env) { env.fake_device().set_hold_reset_and_cnr_once(true); });
    XhciMmioHarness::SetUp();
  }
};

TEST_F(XhciResetPollPhyMmioHarness, NotifiesUsbPhyAfterResetOnly) {
  ASSERT_NO_FATAL_FAILURE(VerifyPhyNotificationsAndStop());
}

class XhciNoPhyMmioHarness : public XhciMmioHarness {
 public:
  void SetUp() override {
    driver_test().RunInEnvironmentTypeContext(
        [](XhciTestEnvironment& env) { env.set_serve_phy(false); });
    XhciMmioHarness::SetUp();
  }
};

TEST_F(XhciNoPhyMmioHarness, StartsCleanlyWithoutOptionalUsbPhyService) {
  VerifyStartedWithoutPhy();
}

class XhciServiceValidatedNoPhyMmioHarness : public XhciNoPhyMmioHarness {
 public:
  void SetUp() override {
    driver_test().SetServiceValidator(true);
    XhciNoPhyMmioHarness::SetUp();
  }
};

TEST_F(XhciServiceValidatedNoPhyMmioHarness, StartsCleanlyWhenConnectRejectsAbsentUsbPhyService) {
  VerifyStartedWithoutPhy();
}

class XhciClosingPhyMmioHarness : public XhciMmioHarness {
 public:
  void SetUp() override {
    driver_test().RunInEnvironmentTypeContext(
        [](XhciTestEnvironment& env) { env.fake_phy().set_close_on_connect_status(ZX_ERR_IO); });
    XhciMmioHarness::SetUp();
  }
};

TEST_F(XhciClosingPhyMmioHarness, ContinuesBringupAndClearsClientWhenUsbPhyClosesChannel) {
  VerifyStartedWithoutPhy(/*expected_events=*/1u);
}

class XhciFailingPhyMmioHarness : public XhciMmioHarness {
 public:
  void SetUp() override {
    driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
      env.fake_phy().set_connect_status_result(ZX_ERR_INTERNAL);
    });
    XhciMmioHarness::SetUp();
  }
};

TEST_F(XhciFailingPhyMmioHarness, ContinuesBringupAndRetainsClientOnUsbPhyDomainError) {
  ASSERT_NO_FATAL_FAILURE(VerifyPhyNotificationsAndStop());
}

TEST_F(XhciMmioHarness, DisableSlotSingleSlotFailureQuarantinesSlotWithoutHaltingController) {
  UsbXhci* xhci = driver_test().driver();
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev1 = ConnectDevice(1, USB_SPEED_HIGH);
  const uint8_t slot1 = static_cast<uint8_t>(dev1.device_id + 1u);
  fbl::RefPtr<DeviceState> state1 = xhci->GetDeviceState(dev1.device_id);
  ASSERT_TRUE(state1);
  ASSERT_NE(dcbaa[slot1], 0u);
  auto dev1_ep0 = QueueControlEp0Request(dev1.device_id);
  auto dev1_bulk = QueueBulkOutRequest(dev1.device_id);

  TestHub hub = ConnectConfiguredHub(2);
  ASSERT_TRUE(hub.state);
  const uint8_t child_slot = AttachHubChild(hub.state, 1, 2, /*bring_online=*/true);
  const uint32_t child_id = child_slot - 1u;
  fbl::RefPtr<DeviceState> child_state = xhci->GetDeviceState(child_id);
  ASSERT_TRUE(child_state);
  ASSERT_NE(dcbaa[child_slot], 0u);
  auto child_ep0 = QueueControlEp0Request(child_id);
  auto child_bulk = QueueBulkOutRequest(child_id);

  FakeUsbDevice dev2 = ConnectDevice(3, USB_SPEED_HIGH);
  const uint8_t slot2 = static_cast<uint8_t>(dev2.device_id + 1u);
  ASSERT_NE(dcbaa[slot2], 0u);
  auto dev2_bulk = QueueBulkOutRequest(dev2.device_id);

  FakeUsbDevice dev3 = ConnectDevice(4, USB_SPEED_HIGH);
  const uint8_t slot3 = static_cast<uint8_t>(dev3.device_id + 1u);
  ASSERT_NE(dcbaa[slot3], 0u);
  auto dev3_bulk = QueueBulkOutRequest(dev3.device_id);

  // (a) Single-slot ContextStateError on DeviceOffline() quarantines only dev1 (preserving its
  // bus registration, active EP0/Bulk transfer rings, and DMA buffers) while leaving the
  // controller running for healthy sibling devices.
  doorbell->fail_disable_slot_id.store(slot1, std::memory_order_release);
  auto offline1 = RunDeviceOfflineAndFlush(slot1);
  doorbell->fail_disable_slot_id.store(0, std::memory_order_release);

  EXPECT_TRUE(offline1->is_error.load(std::memory_order_acquire));
  EXPECT_STATUS(offline1->status.load(std::memory_order_acquire), ZX_ERR_IO);
  EXPECT_TRUE(xhci->Running());
  EXPECT_FALSE(xhci->IsControllerHalted());
  EXPECT_EQ(bus_.devices().count(dev1.device_id), 1u);
  EXPECT_NE(dcbaa[slot1], 0u);
  EXPECT_EQ(xhci->GetDeviceState(dev1.device_id), state1);
  EXPECT_FALSE(dev1_ep0->done.signaled());
  EXPECT_FALSE(dev1_bulk->done.signaled());
  EXPECT_NE(dcbaa[slot2], 0u);
  EXPECT_FALSE(dev2_bulk->done.signaled());

  // (b) Single-slot ContextStateError on UsbHciHubDeviceRemoved() likewise skips RemoveDevice()
  // and keeps downstream child EP0/Bulk DMA pinned without halting the controller.
  doorbell->fail_disable_slot_id.store(child_slot, std::memory_order_release);
  EXPECT_STATUS(xhci->UsbHciHubDeviceRemoved(hub.id, 1), ZX_ERR_IO);
  doorbell->fail_disable_slot_id.store(0, std::memory_order_release);

  EXPECT_TRUE(xhci->Running());
  EXPECT_FALSE(xhci->IsControllerHalted());
  EXPECT_EQ(bus_.devices().count(child_id), 1u);
  EXPECT_NE(dcbaa[child_slot], 0u);
  EXPECT_EQ(xhci->GetDeviceState(child_id), child_state);
  EXPECT_FALSE(child_ep0->done.signaled());
  EXPECT_FALSE(child_bulk->done.signaled());

  const uint8_t bulk_ep_index = static_cast<uint8_t>(XhciEndpointIndex(0x01) - 1);
  for (const auto& state : {state1, child_state}) {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_TRUE(state->IsDisconnecting());
    EXPECT_TRUE(state->GetEndpoint().transfer_ring().active());
    EXPECT_TRUE(state->GetEndpoint(bulk_ep_index).transfer_ring().active());
  }

  // (c) A transient non-fatal software error such as ZX_ERR_NO_MEMORY on a healthy controller
  // quarantines only the failed slot without halting the controller.
  doorbell->next_command_error.store(ZX_ERR_NO_MEMORY, std::memory_order_release);
  auto offline2 = RunDeviceOfflineAndFlush(slot2);

  EXPECT_TRUE(offline2->is_error.load(std::memory_order_acquire));
  EXPECT_STATUS(offline2->status.load(std::memory_order_acquire), ZX_ERR_NO_MEMORY);
  EXPECT_TRUE(xhci->Running());
  EXPECT_FALSE(xhci->IsControllerHalted());
  EXPECT_NE(dcbaa[slot2], 0u);
  EXPECT_NE(xhci->GetDeviceState(dev2.device_id), nullptr);
  EXPECT_FALSE(dev2_bulk->done.signaled());

  // (d) ZX_ERR_IO_NOT_PRESENT while running_ && !IsHaltedOrStopping() must NOT escalate to
  // Shutdown() (killing any mutant that drops the IsHaltedOrStopping() guard in
  // DrainDisabledSubtree()).
  ASSERT_FALSE(xhci->IsHaltedOrStopping());
  doorbell->not_present_slot.store(slot3, std::memory_order_release);
  auto offline3 = RunDeviceOfflineAndFlush(slot3);
  doorbell->not_present_slot.store(0, std::memory_order_release);

  EXPECT_TRUE(offline3->is_error.load(std::memory_order_acquire));
  EXPECT_STATUS(offline3->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(xhci->Running());
  EXPECT_FALSE(xhci->IsControllerHalted());
  EXPECT_NE(dcbaa[slot3], 0u);
  EXPECT_NE(xhci->GetDeviceState(dev3.device_id), nullptr);
  EXPECT_FALSE(dev3_bulk->done.signaled());

  // Once the controller halts during StopDriver(), all quarantined transfers drain cleanly and
  // transfer rings are deactivated.
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());

  for (const auto& req : {dev1_ep0, dev1_bulk, child_ep0, child_bulk, dev2_bulk, dev3_bulk}) {
    EXPECT_TRUE(req->done.signaled());
    EXPECT_STATUS(req->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  }
  for (const auto& state : {state1, child_state}) {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_FALSE(state->GetEndpoint().transfer_ring().active());
    EXPECT_FALSE(state->GetEndpoint(bulk_ep_index).transfer_ring().active());
  }
  state1.reset();
  child_state.reset();
  driver_test().ShutdownAndDestroyDriver();
}

TEST_F(XhciMmioHarness, DrainDisabledSubtreeShutsDownWhenHardwareClearedEnableWhileRunning) {
  UsbXhci* xhci = driver_test().driver();
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);
  ASSERT_TRUE(HasXhciChildNode());
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev_err = ConnectDevice(2, USB_SPEED_HIGH);
  const uint8_t slot_err = static_cast<uint8_t>(dev_err.device_id + 1u);
  ASSERT_NE(dcbaa[slot_err], 0u);

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  const uint8_t slot = static_cast<uint8_t>(dev.device_id + 1u);
  ASSERT_NE(dcbaa[slot], 0u);
  auto req = QueueBulkOutRequest(dev.device_id);

  // Hold DisableSlot for slot_err while USBCMD.ENABLE == 1, then simulate a hardware fault that
  // cleared USBCMD.ENABLE while running_ is still true, INTE/HSEE and IMAN(0).IE are still armed,
  // and USBSTS.HCHalted has not asserted yet (IsHaltedOrStopping() == true while
  // IsControllerHalted() == false and running_ == true).
  doorbell->hold_commands.store(true, std::memory_order_release);
  auto offline_err = ScheduleDeviceOffline(xhci, slot_err);
  xhci->RunUntilIdle();
  auto held_cmds = xhci->GetCommandRing()->TakePendingTRBs();
  ASSERT_FALSE(held_cmds.is_empty());
  auto held_err_cmd = held_cmds.pop_front();
  ASSERT_TRUE(held_err_cmd->completer.has_value());
  doorbell->hold_commands.store(false, std::memory_order_release);

  constexpr uint8_t kCapLength = 0x1c;
  auto halt_ctrl = InstallHaltStatusControl();
  halt_ctrl->AllowHaltAfterPollEntry(xhci, xhci->HaltPollEntriesForTesting());
  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    USBCMD::Get(kCapLength).ReadFrom(&mmio).set_ENABLE(0).set_INTE(1).set_HSEE(1).WriteTo(&mmio);
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    IMAN::Get(rtsoff, 0).ReadFrom(&mmio).set_IP(0).set_IE(1).WriteTo(&mmio);
    EXPECT_EQ(IMAN::Get(rtsoff, 0).ReadFrom(&mmio).IE(), 1u);
  });
  ASSERT_TRUE(xhci->Running());
  ASSERT_TRUE(xhci->IsHaltedOrStopping());
  ASSERT_FALSE(xhci->IsControllerHalted());

  // A non-ZX_ERR_IO_NOT_PRESENT DisableSlot completion error (ContextStateError -> ZX_ERR_IO)
  // while running_ && IsHaltedOrStopping() must NOT escalate to Shutdown().
  held_err_cmd->completer->complete_ok(&doorbell->error_event);
  xhci->RunUntilIdle();
  offline_err->completion.Wait();
  EXPECT_STATUS(offline_err->status.load(std::memory_order_acquire), ZX_ERR_IO);
  EXPECT_TRUE(xhci->Running());
  EXPECT_FALSE(xhci->IsControllerHalted());
  EXPECT_TRUE(HasXhciChildNode());
  EXPECT_NE(dcbaa[slot_err], 0u);

  // Now DisableSlotCommand() on |slot| takes the IsHaltedOrStopping() early
  // exit (-> ZX_ERR_IO_NOT_PRESENT) while running_ && IsHaltedOrStopping();
  // DrainDisabledSubtree() must invoke Shutdown(ZX_ERR_IO_NOT_PRESENT), clear
  // INTE/HSEE and IMAN(0).IE, wait for HCHalted, drain pending transfers, clear
  // DCBAA, and remove the controller child node.
  auto offline = RunDeviceOfflineAndFlush(slot);

  EXPECT_OK(offline->status.load(std::memory_order_acquire));
  EXPECT_FALSE(xhci->Running());
  EXPECT_TRUE(xhci->IsControllerHalted());
  EXPECT_TRUE(halt_ctrl->wait_entry_observed());
  EXPECT_EQ(halt_ctrl->unhalted_reads_remaining(), 0u);
  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    const USBCMD cmd = USBCMD::Get(kCapLength).ReadFrom(&mmio);
    EXPECT_EQ(cmd.ENABLE(), 0u);
    EXPECT_EQ(cmd.INTE(), 0u);
    EXPECT_EQ(cmd.HSEE(), 0u);
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    EXPECT_EQ(IMAN::Get(rtsoff, 0).ReadFrom(&mmio).IE(), 0u);
  });
  req->done.Wait();
  EXPECT_TRUE(req->halted_before_complete.load(std::memory_order_acquire));
  EXPECT_STATUS(req->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(dcbaa[slot], 0u);
  EXPECT_EQ(xhci->GetDeviceState(dev.device_id), nullptr);
  EXPECT_TRUE(WaitUntil([this] { return !HasXhciChildNode(); }));
}

TEST_F(XhciMmioHarness, DrainDisabledSubtreePreservesReusedDcbaaWhenMixedSuccessAndHalted) {
  UsbXhci* xhci = driver_test().driver();
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);
  auto doorbell = InstallCommandDoorbellListener();

  TestHub hub = ConnectConfiguredHub(1);
  ASSERT_TRUE(hub.state);
  const uint8_t child_slot = AttachHubChild(hub.state, 1, 1);
  const uint32_t child_id = child_slot - 1u;
  fbl::RefPtr<DeviceState> child_state = xhci->GetDeviceState(child_id);
  ASSERT_TRUE(child_state);
  ASSERT_NE(dcbaa[hub.slot], 0u);
  ASSERT_NE(dcbaa[child_slot], 0u);
  auto hub_req = QueueBulkOutRequest(hub.id);
  auto child_req = QueueBulkOutRequest(child_id);

  // Hold both DisableSlot commands so child_slot succeeds first (zeroing dcbaa[child_slot]), then
  // write a slot-reuse sentinel into dcbaa[child_slot], halt the controller, and fail hub.slot.
  // DrainDisabledSubtree() must drain child_slot with clear_dcbaa=false (preserving the reused
  // slot sentinel) and drain hub.slot with clear_dcbaa=true (clearing dcbaa[hub.slot] once halted).
  constexpr uint64_t kReusedSlotDcbaaSentinel = 0xfeedface00001000ULL;
  auto restore_dcbaa = fit::defer([dcbaa, slot = child_slot] {
    if (dcbaa[slot] == kReusedSlotDcbaaSentinel) {
      dcbaa[slot] = 0;
    }
  });

  doorbell->hold_commands.store(true, std::memory_order_release);
  auto offline = ScheduleDeviceOffline(xhci, hub.slot);
  xhci->RunUntilIdle();
  auto pending = xhci->GetCommandRing()->TakePendingTRBs();
  std::unique_ptr<TRBContext> hub_disable_cmd;
  std::unique_ptr<TRBContext> child_disable_cmd;
  while (!pending.is_empty()) {
    auto cmd = pending.pop_front();
    ASSERT_NE(cmd->trb, nullptr);
    ASSERT_EQ(Control::FromTRB(cmd->trb).Type(), Control::DisableSlot);
    DisableSlot disable_cmd;
    static_cast<TRB&>(disable_cmd) = *cmd->trb;
    if (disable_cmd.slot() == hub.slot) {
      hub_disable_cmd = std::move(cmd);
    } else if (disable_cmd.slot() == child_slot) {
      child_disable_cmd = std::move(cmd);
    }
  }
  ASSERT_NE(hub_disable_cmd, nullptr);
  ASSERT_NE(child_disable_cmd, nullptr);
  ASSERT_TRUE(hub_disable_cmd->completer.has_value());
  ASSERT_TRUE(child_disable_cmd->completer.has_value());

  child_disable_cmd->completer->complete_ok(&doorbell->success_event);
  xhci->RunUntilIdle();
  ASSERT_EQ(dcbaa[child_slot], 0u);
  dcbaa[child_slot] = kReusedSlotDcbaaSentinel;

  xhci->Shutdown(ZX_ERR_BAD_STATE);
  ASSERT_TRUE(xhci->IsControllerHalted());
  doorbell->hold_commands.store(false, std::memory_order_release);
  hub_disable_cmd->completer->complete_ok(&doorbell->error_event);
  xhci->RunUntilIdle();
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  xhci->RunUntilIdle();
  offline->completion.Wait();
  EXPECT_OK(offline->status.load(std::memory_order_acquire));

  child_req->done.Wait();
  EXPECT_STATUS(child_req->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(dcbaa[child_slot], kReusedSlotDcbaaSentinel);
  dcbaa[child_slot] = 0;
  EXPECT_EQ(xhci->GetDeviceState(child_id), nullptr);

  hub_req->done.Wait();
  EXPECT_STATUS(hub_req->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(dcbaa[hub.slot], 0u);
  EXPECT_EQ(xhci->GetDeviceState(hub.id), nullptr);
}

class XhciHCHaltedTimeoutHarness : public XhciMmioHarness {
 protected:
  static zx_status_t RunBlockedCommandAcrossShutdown(UsbXhci* xhci,
                                                     CommandDoorbellControl* doorbell,
                                                     fit::function<zx_status_t()> run_cmd,
                                                     fit::closure before_shutdown = nullptr,
                                                     bool non_blocking_shutdown = false) {
    doorbell->command_queued.Reset();
    doorbell->hold_commands.store(true, std::memory_order_release);
    auto status = std::make_shared<std::atomic<zx_status_t>>(ZX_OK);
    std::thread worker([run_cmd = std::move(run_cmd), status] mutable {
      status->store(run_cmd(), std::memory_order_release);
    });
    doorbell->command_queued.Wait();
    if (before_shutdown) {
      before_shutdown();
    }
    if (non_blocking_shutdown) {
      RunOnNonBlockingDispatcher("test-blocked-cmd-shutdown",
                                 [xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); });
    } else {
      xhci->Shutdown(ZX_ERR_BAD_STATE);
    }
    worker.join();
    return status->load(std::memory_order_acquire);
  }

  static zx_status_t RunScheduledCommandAcrossShutdown(
      UsbXhci* xhci, CommandDoorbellControl* doorbell,
      fit::function<fpromise::promise<void, zx_status_t>()> make_promise) {
    doorbell->command_queued.Reset();
    doorbell->hold_commands.store(true, std::memory_order_release);
    auto done = std::make_shared<libsync::Completion>();
    auto status = std::make_shared<std::atomic<zx_status_t>>(ZX_OK);
    xhci->ScheduleTask(0, make_promise()
                              .then([done, status](fpromise::result<void, zx_status_t>& res) {
                                status->store(res.is_ok() ? ZX_OK : res.error(),
                                              std::memory_order_release);
                                done->Signal();
                                return res;
                              })
                              .box());
    xhci->RunUntilIdle();
    doorbell->command_queued.Wait();

    xhci->Shutdown(ZX_ERR_BAD_STATE);
    EXPECT_TRUE(xhci->IsControllerHalted());
    xhci->RunUntilIdle();
    done->Wait();
    return status->load(std::memory_order_acquire);
  }

  void RunUsbHciEnableEndpointHaltTimeoutTest(bool abort_via_stop) {
    UsbXhci* xhci = driver_test().driver();
    auto doorbell = InstallCommandDoorbellListener();

    FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
    fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
    ASSERT_TRUE(state);

    constexpr uint8_t kBulkOutEp = 0x02;
    const uint8_t ep_out_idx = static_cast<uint8_t>(XhciEndpointIndex(kBulkOutEp) - 1);
    usb_endpoint_descriptor_t ep_out_desc = {};
    ep_out_desc.b_length = sizeof(ep_out_desc);
    ep_out_desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
    ep_out_desc.b_endpoint_address = kBulkOutEp;
    ep_out_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
    ep_out_desc.w_max_packet_size = htole16(512);

    auto halt_ctrl = InstallHaltStatusControl();
    doorbell->hold_commands.store(true, std::memory_order_release);

    if (!abort_via_stop) {
      // Path 1: RunSynchronously(UsbHciEnableEndpoint) aborts during Shutdown()'s halt window
      // while HCHalted == 0; neither InputContext rollback nor transfer_ring().Deinit() may run
      // unhalted.
      EXPECT_STATUS(RunBlockedCommandAcrossShutdown(
                        xhci, doorbell.get(),
                        [xhci, dev_id = dev.device_id, ep_out_desc] {
                          return xhci->RunSynchronously(
                              0, xhci->UsbHciEnableEndpoint(dev_id, &ep_out_desc, nullptr));
                        },
                        /*before_shutdown=*/nullptr, /*non_blocking_shutdown=*/true),
                    ZX_ERR_IO_NOT_PRESENT);
      {
        fbl::AutoLock _(&state->transaction_lock());
        const InputControlContext control = ReadInputControlContext(*state->GetInputContext());
        EXPECT_NE(control.add_flags, 0u);
        EXPECT_TRUE(state->GetEndpoint(ep_out_idx).transfer_ring().active());
      }
      halt_ctrl->AllowHaltAfterReads(0);
      stopped_ = true;
      ASSERT_TRUE(driver_test().StopDriver().is_ok());
      {
        fbl::AutoLock _(&state->transaction_lock());
        EXPECT_FALSE(state->GetEndpoint(ep_out_idx).transfer_ring().active());
      }
      state.reset();
      driver_test().ShutdownAndDestroyDriver();
    } else {
      // Path 2: Stop() calls DrainUntilQuiescent() -> DrainPendingOnce() after a halt timeout; an
      // in-flight UsbHciEnableEndpoint continuation must still keep InputContext and
      // transfer_ring() pinned while HCHalted == 0 before Stop() self-terminates.
      auto in_unhalted_stop = std::make_shared<std::atomic<bool>>(false);
      auto enable_done = std::make_shared<libsync::Completion>();
      auto enable_status = std::make_shared<std::atomic<zx_status_t>>(ZX_OK);
      xhci->ScheduleTask(0, xhci->UsbHciEnableEndpoint(dev.device_id, &ep_out_desc, nullptr)
                                .then([in_unhalted_stop, enable_done, enable_status, state,
                                       ep_out_idx](fpromise::result<void, zx_status_t>& res) {
                                  const zx_status_t status = res.is_ok() ? ZX_OK : res.error();
                                  enable_status->store(status, std::memory_order_release);
                                  if (in_unhalted_stop->load(std::memory_order_acquire)) {
                                    bool pinned = false;
                                    {
                                      fbl::AutoLock _(&state->transaction_lock());
                                      const InputControlContext control =
                                          ReadInputControlContext(*state->GetInputContext());
                                      pinned =
                                          control.add_flags != 0u &&
                                          state->GetEndpoint(ep_out_idx).transfer_ring().active();
                                    }
                                    if (status != ZX_ERR_IO_NOT_PRESENT || !pinned) {
                                      _exit(0);
                                    }
                                    std::println(stderr, "ENABLE_EP_STOP_ABORTED_PINNED");
                                    fflush(stderr);
                                  }
                                  enable_done->Signal();
                                  return res;
                                })
                                .box());
      xhci->RunUntilIdle();
      doorbell->command_queued.Wait();

      ASSERT_DEATH(
          {
            in_unhalted_stop->store(true, std::memory_order_release);
            (void)driver_test().StopDriver();
          },
          "ENABLE_EP_STOP_ABORTED_PINNED.*xHCI controller failed to halt with DMA buffers pinned");

      halt_ctrl->AllowHaltAfterPollEntry(xhci, xhci->HaltPollEntriesForTesting());
      stopped_ = true;
      ASSERT_TRUE(driver_test().StopDriver().is_ok());
      enable_done->Wait();
      EXPECT_STATUS(enable_status->load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
      {
        fbl::AutoLock _(&state->transaction_lock());
        EXPECT_FALSE(state->GetEndpoint(ep_out_idx).transfer_ring().active());
      }
      state.reset();
      driver_test().ShutdownAndDestroyDriver();
    }
  }

  struct BlockedAddDeviceOnEp0 {
    uint8_t slot = 0;
    std::shared_ptr<libsync::Completion> add_entered;
    std::shared_ptr<libsync::Completion> add_returned;
    std::shared_ptr<std::shared_ptr<BulkRequestResult>> ep0_req;
    std::shared_ptr<std::atomic<zx_status_t>> ep0_status;
    fit::deferred_callback clear_hook;
  };

  BlockedAddDeviceOnEp0 StartBlockedAddDeviceOnEp0(uint8_t root_port) {
    UsbXhci* xhci = driver_test().driver();
    const uint8_t slot = AddressRootSlot(root_port);
    const uint32_t dev_id = slot - 1u;
    BlockedAddDeviceOnEp0 blocked{
        .slot = slot,
        .add_entered = std::make_shared<libsync::Completion>(),
        .add_returned = std::make_shared<libsync::Completion>(),
        .ep0_req = std::make_shared<std::shared_ptr<BulkRequestResult>>(),
        .ep0_status = std::make_shared<std::atomic<zx_status_t>>(ZX_OK),
        .clear_hook = fit::defer_callback([this] { bus_.clear_add_device_hook(); }),
    };
    bus_.set_add_device_hook(
        [this, xhci, dev_id, add_entered = blocked.add_entered, add_returned = blocked.add_returned,
         ep0_req = blocked.ep0_req,
         ep0_status = blocked.ep0_status](uint32_t device_id, uint32_t /*hub_id*/,
                                          usb_speed_t /*speed*/) -> std::optional<zx_status_t> {
          if (device_id != dev_id) {
            return std::nullopt;
          }
          auto req = QueueControlEp0Request(dev_id, xhci);
          *ep0_req = req;
          add_entered->Signal();
          req->done.Wait();
          ep0_status->store(req->status.load(std::memory_order_acquire), std::memory_order_release);
          add_returned->Signal();
          return ZX_ERR_IO_NOT_PRESENT;
        });
    EXPECT_OK(xhci->DeviceOnline(slot, root_port, USB_SPEED_HIGH));
    if (!HasFailure()) {
      blocked.add_entered->Wait();
    }
    return blocked;
  }

  void RunBlockedAddDeviceUnhaltedDeathTest(const char* sentinel, bool fail_on_cmd_drain,
                                            bool require_node_present,
                                            fit::function<void(UsbXhci*)> trigger_death) {
    UsbXhci* xhci = driver_test().driver();
    auto doorbell = InstallCommandDoorbellListener();

    BlockedAddDeviceOnEp0 blocked = StartBlockedAddDeviceOnEp0(1);
    ASSERT_NE(*blocked.ep0_req, nullptr);
    if (require_node_present) {
      ASSERT_TRUE(HasXhciChildNode());
    }

    auto death_ctrl = InstallUnhaltedDeathTestControlOn(
        driver_test(), xhci, sentinel,
        [xhci, add_returned = blocked.add_returned, require_node_present] {
          return add_returned->signaled() ||
                 (require_node_present && !xhci->HasControllerNodeForTesting());
        },
        [add_entered = blocked.add_entered] { return add_entered->signaled(); });
    auto release_on_exit = fit::defer([&] {
      death_ctrl->AllowHalt();
      xhci->Shutdown(ZX_ERR_BAD_STATE);
    });

    const std::string expected_regex =
        std::string(sentinel) + ".*xHCI controller failed to halt with DMA buffers pinned";
    ASSERT_DEATH(
        {
          (*blocked.ep0_req)->exit_on_complete.store(true, std::memory_order_release);
          if (fail_on_cmd_drain) {
            g_fail_on_take_pending_ring.store(xhci->GetCommandRing(), std::memory_order_release);
          }
          death_ctrl->EnterDeathChild();
          trigger_death(xhci);
        },
        expected_regex.c_str());

    // Parent-process cleanup: once HCHalted asserts and Shutdown() drains EP0, bus.AddDevice()
    // unblocks so StopDriver() tears down cleanly.
    death_ctrl->AllowHalt();
    xhci->Shutdown(ZX_ERR_BAD_STATE);
    blocked.add_returned->Wait();
    release_on_exit.cancel();
    EXPECT_STATUS(blocked.ep0_status->load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
    stopped_ = true;
    ASSERT_TRUE(driver_test().StopDriver().is_ok());
  }
};

TEST_F(XhciHCHaltedTimeoutHarness, UsbHciEnableEndpointCommandRingFailureRollsBackWhileRunning) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  constexpr uint8_t kBulkOutEp = 0x02;
  const uint8_t ep_out_ctx_idx = XhciEndpointIndex(kBulkOutEp);
  const uint8_t ep_out_idx = static_cast<uint8_t>(ep_out_ctx_idx - 1);
  usb_endpoint_descriptor_t ep_out_desc = {};
  ep_out_desc.b_length = sizeof(ep_out_desc);
  ep_out_desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  ep_out_desc.b_endpoint_address = kBulkOutEp;
  ep_out_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  ep_out_desc.w_max_packet_size = htole16(512);

  // Inject a non-disconnect async command error (such as ZX_ERR_NO_MEMORY) on a
  // healthy, unhalted controller; rollback must restore InputContext and deinit
  // transfer_ring() so retrying UsbHciEnableEndpoint() succeeds.
  doorbell->next_command_error.store(ZX_ERR_NO_MEMORY, std::memory_order_release);

  EXPECT_STATUS(
      xhci->RunSynchronously(0, xhci->UsbHciEnableEndpoint(dev.device_id, &ep_out_desc, nullptr)),
      ZX_ERR_NO_MEMORY);
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    const SlotContext slot_context = ReadSlotContext(input_context, xhci->slot_size_bytes());
    const EndpointContext ep_context =
        ReadEndpointContext(input_context, xhci->slot_size_bytes(), ep_out_ctx_idx);
    EXPECT_EQ(control.add_flags, 0u);
    EXPECT_EQ(slot_context.CONTEXT_ENTRIES(), 1u);
    EXPECT_EQ(slot_context.PORTNO(), 1u);
    EXPECT_EQ(slot_context.SPEED(), USB_SPEED_HIGH);
    EXPECT_EQ(ep_context.EP_TYPE(), EndpointContext::Invalid);
    EXPECT_FALSE(state->GetEndpoint(ep_out_idx).transfer_ring().active());
  }

  // Retrying UsbHciEnableEndpoint() after the transient command failure now succeeds.
  EXPECT_OK(
      xhci->RunSynchronously(0, xhci->UsbHciEnableEndpoint(dev.device_id, &ep_out_desc, nullptr)));
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_TRUE(state->GetEndpoint(ep_out_idx).transfer_ring().active());
  }

  // Seed distinct InputControlContext and lower CONTEXT_ENTRIES so any
  // premature InputContext write before rejecting an active endpoint is caught.
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    WriteInputControlContext(input_context, {.drop_flags = 0x55u, .add_flags = 0xaau});
    SlotContext lowered = ReadSlotContext(input_context, xhci->slot_size_bytes());
    lowered.set_CONTEXT_ENTRIES(1u);
    WriteSlotContext(input_context, xhci->slot_size_bytes(), lowered);
  }
  usb_endpoint_descriptor_t dup_ep_desc = ep_out_desc;
  dup_ep_desc.w_max_packet_size = htole16(64);
  EXPECT_STATUS(
      xhci->RunSynchronously(0, xhci->UsbHciEnableEndpoint(dev.device_id, &dup_ep_desc, nullptr)),
      ZX_ERR_ALREADY_BOUND);
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    SlotContext slot_context = ReadSlotContext(input_context, xhci->slot_size_bytes());
    const EndpointContext ep_context =
        ReadEndpointContext(input_context, xhci->slot_size_bytes(), ep_out_ctx_idx);
    EXPECT_EQ(control.drop_flags, 0x55u);
    EXPECT_EQ(control.add_flags, 0xaau);
    EXPECT_EQ(slot_context.CONTEXT_ENTRIES(), 1u);
    EXPECT_EQ(ep_context.EP_TYPE(), EndpointContext::BulkOut);
    EXPECT_EQ(ep_context.MAX_PACKET_SIZE(), 512u);
    EXPECT_TRUE(state->GetEndpoint(ep_out_idx).transfer_ring().active());
    // Restore CONTEXT_ENTRIES before testing second-endpoint rollback below.
    slot_context.set_CONTEXT_ENTRIES(ep_out_ctx_idx + 1);
    WriteSlotContext(input_context, xhci->slot_size_bytes(), slot_context);
  }

  // When Shutdown() halts the hardware (HCHalted == 1) while a ConfigureEndpoint command is
  // in flight and DrainPendingOnce() aborts it with ZX_ERR_IO_NOT_PRESENT, rollback must run
  // immediately without deferring to ResetAllDevices().
  constexpr uint8_t kSecondBulkOutEp = 0x04;
  const uint8_t ep2_out_ctx_idx = XhciEndpointIndex(kSecondBulkOutEp);
  const uint8_t ep2_out_idx = static_cast<uint8_t>(ep2_out_ctx_idx - 1);
  usb_endpoint_descriptor_t ep2_out_desc = ep_out_desc;
  ep2_out_desc.b_endpoint_address = kSecondBulkOutEp;
  EXPECT_STATUS(
      RunScheduledCommandAcrossShutdown(
          xhci, doorbell.get(),
          [&] { return xhci->UsbHciEnableEndpoint(dev.device_id, &ep2_out_desc, nullptr); }),
      ZX_ERR_IO_NOT_PRESENT);
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    const SlotContext slot_context = ReadSlotContext(input_context, xhci->slot_size_bytes());
    const EndpointContext ep2_context =
        ReadEndpointContext(input_context, xhci->slot_size_bytes(), ep2_out_ctx_idx);
    EXPECT_EQ(control.add_flags, 0u);
    EXPECT_EQ(slot_context.CONTEXT_ENTRIES(), static_cast<uint32_t>(ep_out_ctx_idx + 1));
    EXPECT_EQ(ep2_context.EP_TYPE(), EndpointContext::Invalid);
    EXPECT_FALSE(state->GetEndpoint(ep2_out_idx).transfer_ring().active());
  }
}

TEST_F(XhciHCHaltedTimeoutHarness, ConfigureHubCommandRollbackRespectsHaltedState) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  usb_hub_descriptor_t hub_desc = {};
  hub_desc.b_nbr_ports = 4;

  // Case 1: Transient non-disconnect error while running rolls back InputContext and hub state.
  doorbell->next_command_error.store(ZX_ERR_NO_MEMORY, std::memory_order_release);
  EXPECT_STATUS(xhci->UsbHciConfigureHub(dev.device_id, USB_SPEED_HIGH, &hub_desc, false),
                ZX_ERR_NO_MEMORY);
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_FALSE(state->GetHubLocked().has_value());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    const SlotContext slot_context = ReadSlotContext(input_context, xhci->slot_size_bytes());
    EXPECT_EQ(control.add_flags, 0u);
    EXPECT_EQ(slot_context.HUB(), 0u);
  }

  // Case 2: Aborted during Shutdown() while HCHalted == 0 leaves InputContext unmodified while
  // rolling back software hub state.
  FakeUsbDevice unhalted_dev = ConnectDevice(2, USB_SPEED_HIGH);
  fbl::RefPtr<DeviceState> unhalted_state = xhci->GetDeviceState(unhalted_dev.device_id);
  ASSERT_TRUE(unhalted_state);

  auto halt_ctrl = InstallHaltStatusControl();
  EXPECT_STATUS(RunBlockedCommandAcrossShutdown(
                    xhci, doorbell.get(),
                    [xhci, dev_id = unhalted_dev.device_id, hub_desc] {
                      return xhci->UsbHciConfigureHub(dev_id, USB_SPEED_HIGH, &hub_desc, false);
                    },
                    /*before_shutdown=*/nullptr, /*non_blocking_shutdown=*/true),
                ZX_ERR_IO_NOT_PRESENT);
  ASSERT_FALSE(xhci->IsControllerHalted());
  {
    fbl::AutoLock _(&unhalted_state->transaction_lock());
    EXPECT_FALSE(unhalted_state->GetHubLocked().has_value());
    const dma_buffer::PagedBuffer& input_context = *unhalted_state->GetInputContext();
    const InputControlContext unhalted_control = ReadInputControlContext(input_context);
    const SlotContext unhalted_slot_context =
        ReadSlotContext(input_context, xhci->slot_size_bytes());
    EXPECT_EQ(unhalted_control.add_flags, 1u);
    EXPECT_EQ(unhalted_slot_context.HUB(), 1u);
  }

  // Clean up once HCHalted == 1.
  halt_ctrl->AllowHaltAfterReads(0);
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  state.reset();
  unhalted_state.reset();
  driver_test().ShutdownAndDestroyDriver();
}

TEST_F(XhciHCHaltedTimeoutHarness, ConfigureHubCommandAbortedWhenHaltedRollsBackInputContext) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);

  // Hold HCHalted == 0 while UsbHciConfigureHub() submits the command, then transition HCHalted to
  // 1 right before Shutdown() flips running_ = false so RunSynchronously() cannot abort the command
  // in the narrow window between running_ = false and InitiateControllerHalt().
  auto halt_ctrl = InstallHaltStatusControl();
  usb_hub_descriptor_t hub_desc = {};
  hub_desc.b_nbr_ports = 4;
  EXPECT_STATUS(RunBlockedCommandAcrossShutdown(
                    xhci, doorbell.get(),
                    [xhci, dev_id = dev.device_id, hub_desc] {
                      return xhci->UsbHciConfigureHub(dev_id, USB_SPEED_HIGH, &hub_desc, false);
                    },
                    [halt_ctrl = halt_ctrl.get()] { halt_ctrl->AllowHaltAfterReads(0); }),
                ZX_ERR_IO_NOT_PRESENT);
  ASSERT_TRUE(xhci->IsControllerHalted());
  xhci->RunUntilIdle();
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_FALSE(state->GetHubLocked().has_value());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    const SlotContext slot_context = ReadSlotContext(input_context, xhci->slot_size_bytes());
    EXPECT_EQ(control.add_flags, 0u);
    EXPECT_EQ(slot_context.HUB(), 0u);
  }
}

TEST_F(XhciHCHaltedTimeoutHarness, DisableEndpointCommandRollbackRespectsHaltedState) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);
  EnableEndpoint(dev.device_id, 1, false);
  xhci->RunUntilIdle();

  constexpr uint8_t kBulkOutEp = 0x01;

  // Case 1: Transient non-disconnect error while running rolls back InputContext immediately.
  doorbell->next_command_error.store(ZX_ERR_NO_MEMORY, std::memory_order_release);
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->UsbHciDisableEndpoint(dev.device_id, kBulkOutEp)),
                ZX_ERR_NO_MEMORY);
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    const SlotContext slot_context = ReadSlotContext(input_context, xhci->slot_size_bytes());
    EXPECT_EQ(control.drop_flags, 0u);
    EXPECT_EQ(control.add_flags, 0u);
    EXPECT_EQ(slot_context.CONTEXT_ENTRIES(), 2u);
    EXPECT_EQ(slot_context.PORTNO(), 1u);
    EXPECT_EQ(slot_context.SPEED(), USB_SPEED_HIGH);
  }

  // Case 2: Aborted during Shutdown() while HCHalted == 0 leaves InputContext unmodified.
  // Also connect a sibling device to verify new UsbHciDisableEndpoint() / UsbHciEnableEndpoint()
  // calls after Shutdown() reject before mutating InputContext or TransferRing.
  FakeUsbDevice stopped_dev = ConnectDevice(2, USB_SPEED_HIGH);
  fbl::RefPtr<DeviceState> stopped_state = xhci->GetDeviceState(stopped_dev.device_id);
  ASSERT_TRUE(stopped_state);
  EnableEndpoint(stopped_dev.device_id, 1, false);
  xhci->RunUntilIdle();

  auto halt_ctrl = InstallHaltStatusControl();
  EXPECT_STATUS(RunBlockedCommandAcrossShutdown(
                    xhci, doorbell.get(),
                    [xhci, dev_id = dev.device_id] {
                      return xhci->RunSynchronously(
                          0, xhci->UsbHciDisableEndpoint(dev_id, kBulkOutEp));
                    },
                    /*before_shutdown=*/nullptr, /*non_blocking_shutdown=*/true),
                ZX_ERR_IO_NOT_PRESENT);
  ASSERT_FALSE(xhci->IsControllerHalted());
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    const SlotContext slot_context = ReadSlotContext(input_context, xhci->slot_size_bytes());
    EXPECT_NE(control.drop_flags, 0u);
    EXPECT_EQ(control.add_flags, 1u);
    EXPECT_EQ(slot_context.CONTEXT_ENTRIES(), 1u);
  }

  // Case 3: New configure/enable/disable calls once IsHaltedOrStopping() is already true (both
  // while !running_ and while running_ == true with USBCMD.ENABLE == 0 && HCHalted == 0) must
  // reject immediately without modifying DMA-visible InputContext, hub state, or TransferRings.
  constexpr uint8_t kSecondBulkOutEp = 0x04;
  const uint8_t ep2_out_idx = static_cast<uint8_t>(XhciEndpointIndex(kSecondBulkOutEp) - 1);
  usb_endpoint_descriptor_t ep2_out_desc = {};
  ep2_out_desc.b_length = sizeof(ep2_out_desc);
  ep2_out_desc.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
  ep2_out_desc.b_endpoint_address = kSecondBulkOutEp;
  ep2_out_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  ep2_out_desc.w_max_packet_size = htole16(512);
  usb_hub_descriptor_t hub_desc = {};
  hub_desc.b_nbr_ports = 4;
  uint32_t prev_c0 = 0;
  uint32_t prev_c1 = 0;
  uint32_t prev_entries = 0;
  {
    fbl::AutoLock _(&stopped_state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *stopped_state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    const SlotContext slot_context = ReadSlotContext(input_context, xhci->slot_size_bytes());
    prev_c0 = control.drop_flags;
    prev_c1 = control.add_flags;
    prev_entries = slot_context.CONTEXT_ENTRIES();
  }
  // Subcase 3a: !running_ && !IsControllerHalted().
  EXPECT_STATUS(
      xhci->RunSynchronously(0, xhci->UsbHciDisableEndpoint(stopped_dev.device_id, kBulkOutEp)),
      ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(xhci->RunSynchronously(
                    0, xhci->UsbHciEnableEndpoint(stopped_dev.device_id, &ep2_out_desc, nullptr)),
                ZX_ERR_IO_NOT_PRESENT);
  // Subcase 3b: running_ == true with USBCMD.ENABLE == 0 && HCHalted == 0 (kills weakening
  // IsHaltedOrStopping() -> !running_ across ConfigureHubAsync, UsbHciDisableEndpoint, and
  // UsbHciEnableEndpoint).
  xhci->SetRunningForTesting(true);
  auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(false); });
  ASSERT_TRUE(xhci->IsHaltedOrStopping());
  ASSERT_FALSE(xhci->IsControllerHalted());
  EXPECT_STATUS(xhci->UsbHciConfigureHub(stopped_dev.device_id, USB_SPEED_HIGH, &hub_desc, false),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(
      xhci->RunSynchronously(0, xhci->UsbHciDisableEndpoint(stopped_dev.device_id, kBulkOutEp)),
      ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(xhci->RunSynchronously(
                    0, xhci->UsbHciEnableEndpoint(stopped_dev.device_id, &ep2_out_desc, nullptr)),
                ZX_ERR_IO_NOT_PRESENT);
  restore_running.call();
  {
    fbl::AutoLock _(&stopped_state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *stopped_state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    const SlotContext slot_context = ReadSlotContext(input_context, xhci->slot_size_bytes());
    EXPECT_EQ(control.drop_flags, prev_c0);
    EXPECT_EQ(control.add_flags, prev_c1);
    EXPECT_EQ(slot_context.CONTEXT_ENTRIES(), prev_entries);
    EXPECT_FALSE(stopped_state->GetHubLocked().has_value());
    EXPECT_EQ(stopped_state->TryGetEndpoint(ep2_out_idx), nullptr);
  }

  halt_ctrl->AllowHaltAfterReads(0);
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  state.reset();
  stopped_state.reset();
  driver_test().ShutdownAndDestroyDriver();
}

TEST_F(XhciHCHaltedTimeoutHarness, DisableEndpointCommandAbortedWhenHaltedRollsBackInputContext) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_TRUE(state);
  EnableEndpoint(dev.device_id, 1, false);
  xhci->RunUntilIdle();

  constexpr uint8_t kBulkOutEp = 0x01;
  EXPECT_STATUS(RunScheduledCommandAcrossShutdown(
                    xhci, doorbell.get(),
                    [&] { return xhci->UsbHciDisableEndpoint(dev.device_id, kBulkOutEp); }),
                ZX_ERR_IO_NOT_PRESENT);
  {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    const InputControlContext control = ReadInputControlContext(input_context);
    const SlotContext slot_context = ReadSlotContext(input_context, xhci->slot_size_bytes());
    EXPECT_EQ(control.drop_flags, 0u);
    EXPECT_EQ(control.add_flags, 0u);
    EXPECT_EQ(slot_context.CONTEXT_ENTRIES(), 2u);
    EXPECT_EQ(slot_context.PORTNO(), 1u);
    EXPECT_EQ(slot_context.SPEED(), USB_SPEED_HIGH);
  }
}

TEST_F(XhciHCHaltedTimeoutHarness, DelayedHCHaltedOffloadsPollToDriverDispatcherAndDrains) {
  UsbXhci* xhci = driver_test().driver();
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  const uint8_t slot = static_cast<uint8_t>(dev.device_id + 1u);
  ASSERT_NE(dcbaa[slot], 0u);
  ASSERT_TRUE(HasXhciChildNode());
  auto req = QueueBulkOutRequest(dev.device_id);

  // Shutdown() from a non-blocking dispatcher while HCHalted == 0 must return immediately without
  // blocking, schedule a delayed poll loop on dispatcher(), keep pending transfers pinned and the
  // child node alive while HCHalted == 0, and drain transfers + remove the child node once
  // HCHalted transitions 0 -> 1.
  auto gate = InstallDeferredHaltGate(/*unhalted_polls_after_release=*/1);
  const uint32_t wait_entries_before = xhci->HaltWaitEntriesForTesting();

  ASSERT_NO_FATAL_FAILURE(RunOnNonBlockingDispatcher("test-nonblocking-delayed-halt",
                                                     [xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); }));
  EXPECT_EQ(xhci->HaltWaitEntriesForTesting(), wait_entries_before);

  RunUntilDeferredHaltPolls(gate.get(), 2u);
  EXPECT_FALSE(xhci->Running());
  EXPECT_FALSE(xhci->IsControllerHalted());
  EXPECT_TRUE(xhci->IsDeferredHaltPollActiveForTesting());
  EXPECT_TRUE(HasXhciChildNode());
  EXPECT_FALSE(req->done.signaled());

  // A duplicate non-blocking Shutdown() while the deferred poll is already active must not start
  // a second poll loop.
  const uint32_t poll_entries_during = xhci->HaltPollEntriesForTesting();
  ASSERT_NO_FATAL_FAILURE(RunOnNonBlockingDispatcher("test-nonblocking-duplicate-shutdown",
                                                     [xhci] { xhci->Shutdown(ZX_ERR_IO); }));
  driver_test().runtime().RunUntilIdle();
  EXPECT_EQ(xhci->HaltPollEntriesForTesting(), poll_entries_during);
  EXPECT_TRUE(xhci->IsDeferredHaltPollActiveForTesting());

  const size_t polls_before_release = gate->dispatcher_polls();
  gate->Release();
  WaitForDeferredHalt();
  EXPECT_FALSE(xhci->IsDeferredHaltPollActiveForTesting());
  EXPECT_EQ(gate->remaining_unhalted_polls(), 0u);
  EXPECT_GE(gate->dispatcher_polls(), polls_before_release + 2u);
  EXPECT_TRUE(xhci->IsControllerHalted());
  req->done.Wait();
  EXPECT_TRUE(req->halted_before_complete.load(std::memory_order_acquire));
  EXPECT_STATUS(req->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(WaitUntil([this] { return !HasXhciChildNode(); }));

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
}

TEST_F(XhciHCHaltedTimeoutHarness, StopCancelsPendingDeferredHaltPollOnDriverDispatcher) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  auto req = QueueBulkOutRequest(dev.device_id);
  ASSERT_TRUE(HasXhciChildNode());
  auto gate = InstallDeferredHaltGate();

  ASSERT_NO_FATAL_FAILURE(RunOnNonBlockingDispatcher("test-nonblocking-cancel-stop",
                                                     [xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); }));
  RunUntilDeferredHaltPolls(gate.get(), 2u);
  ASSERT_TRUE(xhci->IsDeferredHaltPollActiveForTesting());
  EXPECT_TRUE(HasXhciChildNode());
  EXPECT_FALSE(req->done.signaled());

  // Hold HCHalted == 0 until Stop() enters WaitForControllerHalt(), ensuring
  // CancelDeferredHaltPollOnDispatcher() cancels the pending halt_poll_task_ and clears
  // deferred_shutdown_remove_status_ before HCHalted transitions 0 -> 1 so
  // FinishDeferredShutdownOnDispatcher() never runs or removes the child node.
  gate->ReleaseAfterWaitEntry(xhci, xhci->HaltWaitEntriesForTesting());
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  EXPECT_TRUE(gate->wait_entry_observed());
  EXPECT_FALSE(xhci->IsDeferredHaltPollActiveForTesting());
  EXPECT_TRUE(HasXhciChildNode());
  req->done.Wait();
  EXPECT_STATUS(req->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciHCHaltedTimeoutHarness, QueuedDeferredShutdownAfterStopDoesNotPollOrRemoveNode) {
  UsbXhci* xhci = driver_test().driver();
  ASSERT_TRUE(HasXhciChildNode());

  auto gate = InstallDeferredHaltGate();
  // Queue StartDeferredShutdownOnDispatcher(true, ZX_ERR_BAD_STATE) onto dispatcher() from a
  // non-blocking dispatcher while running_ == true, then run Stop() before dispatcher() services
  // that queued task. Stop() sets halt_poll_state_ = kStopped so the late queued task skips
  // polling and skips FinishDeferredShutdownOnDispatcher() / RemoveControllerOnError().
  ASSERT_NO_FATAL_FAILURE(RunOnNonBlockingDispatcher("test-nonblocking-queued-before-stop",
                                                     [xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); }));
  const uint32_t poll_entries_before_stop = xhci->HaltPollEntriesForTesting();
  gate->ReleaseAfterWaitEntry(xhci, xhci->HaltWaitEntriesForTesting());

  libsync::Completion stop_done;
  zx_status_t stop_status = ZX_ERR_INTERNAL;
  xhci->Stop(fdf::StopCompleter([&](zx::result<> result) {
    stop_status = result.status_value();
    stop_done.Signal();
  }));
  stop_done.Wait();
  EXPECT_OK(stop_status);
  EXPECT_TRUE(gate->wait_entry_observed());

  const uint32_t poll_entries_after_stop = xhci->HaltPollEntriesForTesting();
  EXPECT_EQ(poll_entries_after_stop, poll_entries_before_stop);
  // Register a synchronous probe after Stop() so any regression dropping the kStopped guard in
  // StartDeferredShutdownOnDispatcher() fires the callback immediately during RunUntilIdle()
  // instead of relying on async TestNode channel delivery.
  bool deferred_finish_ran = false;
  xhci->SetDeferredHaltDoneCallbackForTesting([&] { deferred_finish_ran = true; });
  auto clear_cb = fit::defer([xhci] { xhci->SetDeferredHaltDoneCallbackForTesting(nullptr); });
  driver_test().runtime().RunUntilIdle();
  EXPECT_FALSE(deferred_finish_ran);
  EXPECT_EQ(xhci->HaltPollEntriesForTesting(), poll_entries_after_stop);
  EXPECT_FALSE(xhci->IsDeferredHaltPollActiveForTesting());
  EXPECT_TRUE(HasXhciChildNode());

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
}

TEST_F(XhciHCHaltedTimeoutHarness, QueuedRemoveControllerAfterStopDoesNotRemoveNode) {
  UsbXhci* xhci = driver_test().driver();
  ASSERT_TRUE(HasXhciChildNode());

  // Hold HCHalted == 1 (after 0 initial unhalted reads) so non-blocking Shutdown() reaches
  // finish_shutdown() -> ScheduleRemoveControllerOnError() and queues RemoveControllerOnError()
  // onto dispatcher() instead of StartDeferredShutdownOnDispatcher().
  auto halt_ctrl = InstallHaltStatusControl(0);
  ASSERT_NO_FATAL_FAILURE(RunOnNonBlockingDispatcher("test-nonblocking-remove-queued-before-stop",
                                                     [xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); }));

  libsync::Completion stop_done;
  zx_status_t stop_status = ZX_ERR_INTERNAL;
  xhci->Stop(fdf::StopCompleter([&](zx::result<> result) {
    stop_status = result.status_value();
    stop_done.Signal();
  }));
  stop_done.Wait();
  EXPECT_OK(stop_status);

  // Stop() sets halt_poll_state_ = kStopped so pumping dispatcher() must not call
  // controller_->Remove() for the previously queued ScheduleRemoveControllerOnError() closure.
  driver_test().runtime().RunUntilIdle();
  EXPECT_TRUE(xhci->HasControllerNodeForTesting());
  EXPECT_TRUE(HasXhciChildNode());

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
}

TEST_F(XhciHCHaltedTimeoutHarness, ShutdownOnDriverDispatcherRemovesControllerInline) {
  UsbXhci* xhci = driver_test().driver();
  ASSERT_TRUE(HasXhciChildNode());

  auto halt_ctrl = InstallHaltStatusControl(0);
  bool callback_ran = false;
  bool node_removed_inline = false;
  ASSERT_OK(async::PostTask(xhci->dispatcher(), [xhci, &callback_ran, &node_removed_inline] {
    xhci->Shutdown(ZX_ERR_BAD_STATE);
    node_removed_inline = !xhci->HasControllerNodeForTesting();
    callback_ran = true;
  }));
  driver_test().runtime().RunUntilIdle();

  EXPECT_TRUE(callback_ran);
  EXPECT_TRUE(node_removed_inline);
  EXPECT_FALSE(xhci->Running());
  EXPECT_TRUE(WaitUntil([this] { return !HasXhciChildNode(); }));
}

TEST_F(XhciHCHaltedTimeoutHarness, NonBlockingDispatcherHCHaltedTimeoutPinsDmaAndSelfTerminates) {
  UsbXhci* xhci = driver_test().driver();
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  const uint8_t slot = static_cast<uint8_t>(dev.device_id + 1u);
  auto req = QueueBulkOutRequest(dev.device_id);
  ASSERT_TRUE(HasXhciChildNode());

  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    IMAN::Get(rtsoff, 0).ReadFrom(&mmio).set_IP(0).set_IE(1).WriteTo(&mmio);
  });

  // Hold HCHalted == 0 so non-blocking Shutdown() returns immediately (masking USBCMD/IMAN and
  // scheduling a deferred poll on dispatcher() without removing the child node or unpinning DMA),
  // and once PollControllerHaltOnDispatcher() times out, FinishDeferredShutdownOnDispatcher()
  // self-terminates before draining rings or calling controller_->Remove().
  constexpr uint8_t kCapLength = 0x1c;
  const uint32_t wait_entries_before = xhci->HaltWaitEntriesForTesting();
  auto death_ctrl = InstallUnhaltedDeathTestControlOn(
      driver_test(), xhci, "DEFERRED_SHUTDOWN_UNHALTED_PINNED", [xhci, req, dcbaa, slot] {
        return req->done.signaled() || dcbaa[slot] == 0u || !xhci->HasControllerNodeForTesting();
      });

  ASSERT_NO_FATAL_FAILURE(RunOnNonBlockingDispatcher("test-nonblocking-timeout",
                                                     [xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); }));
  EXPECT_EQ(xhci->HaltWaitEntriesForTesting(), wait_entries_before);
  EXPECT_FALSE(xhci->Running());
  EXPECT_FALSE(xhci->IsControllerHalted());
  EXPECT_TRUE(HasXhciChildNode());
  EXPECT_FALSE(req->done.signaled());
  EXPECT_NE(dcbaa[slot], 0u);
  EXPECT_NE(xhci->GetDeviceState(dev.device_id), nullptr);
  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    const USBCMD cmd = USBCMD::Get(kCapLength).ReadFrom(&mmio);
    EXPECT_EQ(cmd.ENABLE(), 0u);
    EXPECT_EQ(cmd.INTE(), 0u);
    EXPECT_EQ(cmd.HSEE(), 0u);
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    EXPECT_EQ(IMAN::Get(rtsoff, 0).ReadFrom(&mmio).IE(), 0u);
  });

  xhci->SetHaltTimeoutForTesting(zx::msec(5));
  ASSERT_DEATH(
      {
        req->exit_on_complete.store(true, std::memory_order_release);
        g_fail_on_take_pending_ring.store(xhci->GetCommandRing(), std::memory_order_release);
        death_ctrl->EnterDeathChild();
        WaitForDeferredHalt();
      },
      "DEFERRED_SHUTDOWN_UNHALTED_PINNED.*xHCI controller failed to halt with DMA buffers pinned");

  // Parent-process cleanup: once HCHalted asserts, the deferred poll drains and tears down cleanly.
  death_ctrl->AllowHalt();
  WaitForDeferredHalt();
  EXPECT_TRUE(xhci->IsControllerHalted());
  EXPECT_FALSE(xhci->HasControllerNodeForTesting());
  EXPECT_TRUE(WaitUntil([this] { return !HasXhciChildNode(); }));
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  req->done.Wait();
  EXPECT_STATUS(req->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciHCHaltedTimeoutHarness, DrainDisabledSubtreeDefersDrainUntilDeferredShutdownHalts) {
  UsbXhci* xhci = driver_test().driver();
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  const uint8_t slot = static_cast<uint8_t>(dev.device_id + 1u);
  ASSERT_NE(dcbaa[slot], 0u);
  ASSERT_TRUE(HasXhciChildNode());
  auto req = QueueBulkOutRequest(dev.device_id);

  // Hardware clears USBCMD.ENABLE while running_ is still true and HCHalted stays 0. When
  // DeviceOffline() runs on a non-blocking dispatcher, DrainDisabledSubtree() invokes
  // Shutdown(ZX_ERR_IO_NOT_PRESENT) which offloads halt polling onto dispatcher() while leaving
  // the slot quarantined in device_state_. Once HCHalted transitions 0 -> 1, the deferred poll
  // drains the slot's pending transfer rings and removes the child node.
  constexpr uint8_t kCapLength = 0x1c;
  auto gate = InstallDeferredHaltGate(/*unhalted_polls_after_release=*/1);
  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    USBCMD::Get(kCapLength).ReadFrom(&mmio).set_ENABLE(0).set_INTE(1).set_HSEE(1).WriteTo(&mmio);
  });

  std::shared_ptr<OfflineResult> offline;
  ASSERT_NO_FATAL_FAILURE(
      RunOnNonBlockingDispatcher("test-nonblocking-offline-hw-stopped", [xhci, slot, &offline] {
        offline = ScheduleDeviceOffline(xhci, slot);
        xhci->RunUntilIdle();
      }));
  ASSERT_NE(offline, nullptr);
  offline->completion.Wait();
  EXPECT_OK(offline->status.load(std::memory_order_acquire));

  RunUntilDeferredHaltPolls(gate.get(), 2u);
  EXPECT_FALSE(xhci->Running());
  EXPECT_FALSE(xhci->IsControllerHalted());
  EXPECT_FALSE(req->done.signaled());
  EXPECT_NE(xhci->GetDeviceState(dev.device_id), nullptr);

  gate->Release();
  WaitForDeferredHalt();
  EXPECT_TRUE(xhci->IsControllerHalted());
  req->done.Wait();
  EXPECT_TRUE(req->halted_before_complete.load(std::memory_order_acquire));
  EXPECT_STATUS(req->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(WaitUntil([this] { return !HasXhciChildNode(); }));

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
}

TEST_F(XhciHCHaltedTimeoutHarness, ShutdownFromNonBlockingDispatcherUnblocksBusAddDeviceOnEp0) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  // Address a device and install a bus.AddDevice hook that queues an EP0 transfer and blocks
  // ddk_interaction_dispatcher_ until that EP0 transfer completes (mirroring UsbDevice::Init() ->
  // GetDescriptor() -> UsbDevice::Control(..., ZX_TIME_INFINITE, ...)).
  auto gate = InstallDeferredHaltGate();
  BlockedAddDeviceOnEp0 blocked = StartBlockedAddDeviceOnEp0(1);
  ASSERT_NE(*blocked.ep0_req, nullptr);
  auto release_on_exit = fit::defer([&] {
    gate->Release();
    xhci->Shutdown(ZX_ERR_BAD_STATE);
  });

  // Trigger Shutdown(ZX_ERR_BAD_STATE) from a non-blocking dispatcher while HCHalted == 0 and
  // ddk_interaction_dispatcher_ is blocked inside bus.AddDevice() waiting on EP0. Because
  // Shutdown() offloads halt polling onto the default driver dispatcher() rather than
  // ddk_interaction_dispatcher_, polling runs freely and releasing the gate drains EP0 and
  // unblocks bus.AddDevice() without deadlocking.
  ASSERT_NO_FATAL_FAILURE(RunOnNonBlockingDispatcher("test-nonblocking-shutdown-add-device",
                                                     [xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); }));
  RunUntilDeferredHaltPolls(gate.get(), 2u);
  EXPECT_FALSE(xhci->Running());
  EXPECT_TRUE(xhci->IsDeferredHaltPollActiveForTesting());
  EXPECT_FALSE(blocked.add_returned->signaled());

  gate->Release();
  WaitForDeferredHalt();
  blocked.add_returned->Wait();
  release_on_exit.cancel();
  EXPECT_STATUS(blocked.ep0_status->load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
}

TEST_F(XhciHCHaltedTimeoutHarness,
       StopSelfTerminatesWithoutHangingWhenBusAddDeviceBlockedOnUnhaltedEp0) {
  // Hold HCHalted == 0 while bus.AddDevice() on ddk_interaction_dispatcher_ is blocked waiting on
  // EP0. Stop() must self-terminate directly before ShutdownDdkInteractionDispatcher() or
  // returning to DriverServer2::Stop() so driver_host does not hang in
  // fdf_env_shutdown_dispatchers_async() waiting for ddk_interaction_dispatcher_.
  RunBlockedAddDeviceUnhaltedDeathTest("STOP_BLOCKED_ADD_DEVICE_UNHALTED",
                                       /*fail_on_cmd_drain=*/false,
                                       /*require_node_present=*/false,
                                       [this](UsbXhci*) { (void)driver_test().StopDriver(); });
}

TEST_F(XhciMmioHarness, ConcurrentShutdownWaitsForInProgressHalt) {
  UsbXhci* xhci = driver_test().driver();
  constexpr auto kUsbSts = 8 * sizeof(uint32_t);
  constexpr uint8_t kCapLength = 0x1c;
  struct HaltState {
    fbl::Mutex lock;
    std::thread::id t1_id __TA_GUARDED(lock);
    std::thread::id t2_id __TA_GUARDED(lock);
    size_t t1_reads __TA_GUARDED(lock) = 0;
    size_t t2_reads __TA_GUARDED(lock) = 0;
    bool halted __TA_GUARDED(lock) = false;
    libsync::Completion t1_poll_loop_entered;
  };
  auto halt_state = std::make_shared<HaltState>();
  auto set_halted = [halt_state] {
    fbl::AutoLock _(&halt_state->lock);
    halt_state->halted = true;
  };
  xhci->SetHaltTimeoutForTesting(zx::duration::infinite());
  auto restore_timeout = fit::defer([this, xhci] {
    if (!stopped_) {
      xhci->SetHaltTimeoutForTesting(zx::msec(50));
    }
  });
  driver_test().RunInEnvironmentTypeContext([halt_state](XhciTestEnvironment& env) {
    env.fake_device().region()[kUsbSts].SetReadCallback([halt_state] {
      bool is_halted = false;
      bool signal_t1_entered = false;
      {
        fbl::AutoLock _(&halt_state->lock);
        const std::thread::id self = std::this_thread::get_id();
        if (self == halt_state->t1_id) {
          if (++halt_state->t1_reads == 2u) {
            signal_t1_entered = true;
          }
        } else if (self == halt_state->t2_id) {
          ++halt_state->t2_reads;
        }
        is_halted = halt_state->halted;
      }
      if (signal_t1_entered) {
        halt_state->t1_poll_loop_entered.Signal();
      }
      auto sts = USBSTS::Get(kCapLength).FromValue(0);
      sts.set_HCHalted(is_halted ? 1 : 0);
      return sts.reg_value();
    });
  });

  auto t1_done = std::make_shared<libsync::Completion>();
  auto t1_saw_halted = std::make_shared<std::atomic<bool>>(false);
  std::thread t1([xhci, halt_state, t1_done, t1_saw_halted] {
    {
      fbl::AutoLock _(&halt_state->lock);
      halt_state->t1_id = std::this_thread::get_id();
    }
    xhci->Shutdown(ZX_ERR_BAD_STATE);
    t1_saw_halted->store(xhci->IsControllerHalted(), std::memory_order_release);
    t1_done->Signal();
  });
  auto join_t1 = fit::defer([set_halted, &t1] {
    set_halted();
    if (t1.joinable()) {
      t1.join();
    }
  });

  ASSERT_TRUE(WaitUntil(
      [&] { return t1_done->signaled() || halt_state->t1_poll_loop_entered.signaled(); }));
  ASSERT_FALSE(t1_done->signaled());

  auto t2_done = std::make_shared<libsync::Completion>();
  auto t2_saw_halted = std::make_shared<std::atomic<bool>>(false);
  std::thread t2([xhci, halt_state, t2_done, t2_saw_halted] {
    {
      fbl::AutoLock _(&halt_state->lock);
      halt_state->t2_id = std::this_thread::get_id();
    }
    xhci->Shutdown(ZX_ERR_BAD_STATE);
    t2_saw_halted->store(xhci->IsControllerHalted(), std::memory_order_release);
    t2_done->Signal();
  });
  auto join_t2 = fit::defer([set_halted, &t2] {
    set_halted();
    if (t2.joinable()) {
      t2.join();
    }
  });

  // Both concurrent blocking Shutdown() callers must enter WaitForControllerHalt()'s poll loop
  // and execute repeated USBSTS reads until HCHalted asserts rather than returning early on
  // !was_running. Stop waiting immediately if either thread exits early so a regression fails fast.
  auto read_counts = [halt_state] -> std::pair<size_t, size_t> {
    fbl::AutoLock _(&halt_state->lock);
    return {halt_state->t1_reads, halt_state->t2_reads};
  };
  ASSERT_TRUE(WaitUntil([&] {
    if (t1_done->signaled() || t2_done->signaled()) {
      return true;
    }
    const auto [t1_reads, t2_reads] = read_counts();
    return t1_reads >= 3u && t2_reads >= 3u;
  }));
  EXPECT_FALSE(t1_done->signaled());
  EXPECT_FALSE(t2_done->signaled());
  const auto [t1_reads, t2_reads] = read_counts();
  EXPECT_GE(t1_reads, 3u);
  EXPECT_GE(t2_reads, 3u);

  set_halted();
  t1_done->Wait();
  t2_done->Wait();
  t1.join();
  t2.join();
  EXPECT_TRUE(t1_saw_halted->load(std::memory_order_acquire));
  EXPECT_TRUE(t2_saw_halted->load(std::memory_order_acquire));

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
}

TEST_F(XhciMmioHarness, StopRetriesHaltAndRemasksImanAfterEarlyShutdown) {
  UsbXhci* xhci = driver_test().driver();
  xhci->Shutdown(ZX_ERR_BAD_STATE);
  ASSERT_TRUE(xhci->IsControllerHalted());

  // Simulate USBCMD.ENABLE/INTE/HSEE (plus a stray RESET=1 read and RsvdP bit) being set after an
  // early Shutdown() and IMAN(0).IE/IP (plus an RsvdP bit) being set. On the first IMAN(0) clear
  // during Stop() (from WaitForControllerHalt("Stop") before it.Stop()), re-assert IE=1/IP=1
  // (keeping RsvdP set) to simulate an in-flight HandleIRQ() defer so we also verify the
  // post-it.Stop() InitiateControllerHalt() guard clears IE again, clears USBCMD.RESET=0, preserves
  // RW1C IP by writing IP=0, and preserves RsvdP bits in both USBCMD and IMAN(0).
  constexpr auto kUsbCmd = 7 * sizeof(uint32_t);
  constexpr auto kUsbSts = 8 * sizeof(uint32_t);
  constexpr uint8_t kCapLength = 0x1c;
  static constexpr uint32_t kUsbCmdRsvdP = 1u << 17u;
  static constexpr uint32_t kImanRsvdP = 1u << 16u;
  auto usbcmd = std::make_shared<std::atomic<uint32_t>>(0);
  auto usbcmd_written_reset = std::make_shared<std::atomic<bool>>(false);
  auto tracking_active = std::make_shared<std::atomic<bool>>(false);
  driver_test().RunInEnvironmentTypeContext([usbcmd, usbcmd_written_reset,
                                             tracking_active](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    env.fake_device().region()[kUsbCmd].SetReadCallback(
        [usbcmd] { return usbcmd->load(std::memory_order_acquire); });
    env.fake_device().region()[kUsbCmd].SetWriteCallback(
        [usbcmd, usbcmd_written_reset, tracking_active](uint64_t value) {
          const auto written = USBCMD::Get(kCapLength).FromValue(static_cast<uint32_t>(value));
          if (tracking_active->load(std::memory_order_acquire) && written.RESET() != 0u) {
            usbcmd_written_reset->store(true, std::memory_order_release);
          }
          usbcmd->store(written.reg_value(), std::memory_order_release);
        });
    env.fake_device().region()[kUsbSts].SetReadCallback([usbcmd] {
      const auto cmd = USBCMD::Get(kCapLength).FromValue(usbcmd->load(std::memory_order_acquire));
      auto sts = USBSTS::Get(kCapLength).FromValue(0);
      sts.set_HCHalted(!cmd.ENABLE());
      return sts.reg_value();
    });
    USBCMD::Get(kCapLength)
        .FromValue(kUsbCmdRsvdP)
        .set_ENABLE(1)
        .set_RESET(1)
        .set_INTE(1)
        .set_HSEE(1)
        .WriteTo(&mmio);
    const uint32_t iman_reassert =
        IMAN::Get(rtsoff, 0).FromValue(kImanRsvdP).set_IP(1).set_IE(1).reg_value();
    env.fake_device().reset_iman0_tracking();
    env.fake_device().set_iman0(iman_reassert);
    // Simulate an in-flight EventRing::HandleIRQ() exit re-enabling IE=1 before interrupter
    // Stop() finishes.
    env.fake_device().set_iman0_reassert_once(iman_reassert);
    EXPECT_EQ(USBCMD::Get(kCapLength).ReadFrom(&mmio).RESET(), 1u);
    EXPECT_EQ(IMAN::Get(rtsoff, 0).ReadFrom(&mmio).IE(), 1u);
    EXPECT_EQ(IMAN::Get(rtsoff, 0).ReadFrom(&mmio).IP(), 1u);
    tracking_active->store(true, std::memory_order_release);
  });
  ASSERT_FALSE(xhci->IsControllerHalted());

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  EXPECT_TRUE(xhci->IsControllerHalted());
  EXPECT_FALSE(usbcmd_written_reset->load(std::memory_order_acquire));
  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    EXPECT_GE(env.fake_device().iman0_writes(), 2u);
    EXPECT_FALSE(env.fake_device().iman0_ip_written_one());
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    const USBCMD cmd = USBCMD::Get(kCapLength).ReadFrom(&mmio);
    EXPECT_EQ(cmd.ENABLE(), 0u);
    EXPECT_EQ(cmd.RESET(), 0u);
    EXPECT_EQ(cmd.INTE(), 0u);
    EXPECT_EQ(cmd.HSEE(), 0u);
    EXPECT_EQ(cmd.reg_value() & kUsbCmdRsvdP, kUsbCmdRsvdP);
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    const IMAN iman = IMAN::Get(rtsoff, 0).ReadFrom(&mmio);
    EXPECT_EQ(iman.IE(), 0u);
    EXPECT_EQ(iman.IP(), 1u);
    EXPECT_EQ(iman.reg_value() & kImanRsvdP, kImanRsvdP);
  });
}

TEST_F(XhciMmioHarness, InitiateControllerHaltStatelesslyRemasksUsbcmdAndIman) {
  UsbXhci* xhci = driver_test().driver();
  ASSERT_GT(xhci->irq_count(), 0u);
  xhci->Shutdown(ZX_ERR_BAD_STATE);
  ASSERT_TRUE(xhci->IsControllerHalted());

  constexpr uint8_t kCapLength = 0x1c;
  // InitiateControllerHalt() is stateless: even when USBCMD.ENABLE is already 0 on a repeat
  // Shutdown() call, it re-masks USBCMD.INTE/HSEE and IMAN(0).IE while preserving RW1C IP.
  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    USBCMD::Get(kCapLength).FromValue(0).set_ENABLE(0).set_INTE(1).set_HSEE(1).WriteTo(&mmio);
    env.fake_device().reset_usbcmd_writes();
    env.fake_device().reset_iman0_tracking();
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    env.fake_device().set_iman0(IMAN::Get(rtsoff, 0).FromValue(0).set_IP(1).set_IE(1).reg_value());
  });
  xhci->Shutdown(ZX_ERR_BAD_STATE);
  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    EXPECT_GE(env.fake_device().usbcmd_writes(), 1u);
    EXPECT_GE(env.fake_device().iman0_writes(), 1u);
    EXPECT_FALSE(env.fake_device().iman0_ip_written_one());
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    const USBCMD cmd_after = USBCMD::Get(kCapLength).ReadFrom(&mmio);
    EXPECT_EQ(cmd_after.ENABLE(), 0u);
    EXPECT_EQ(cmd_after.INTE(), 0u);
    EXPECT_EQ(cmd_after.HSEE(), 0u);
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    const IMAN iman_after = IMAN::Get(rtsoff, 0).ReadFrom(&mmio);
    EXPECT_EQ(iman_after.IE(), 0u);
    EXPECT_EQ(iman_after.IP(), 1u);
  });
}

TEST_F(XhciMmioHarness, InitiateControllerHaltSkipsImanWhenRuntimeOffsetIsInvalid) {
  UsbXhci* xhci = driver_test().driver();
  ASSERT_GT(xhci->irq_count(), 0u);

  constexpr uint8_t kCapLength = 0x1c;
  auto low_iman_writes = std::make_shared<std::atomic<size_t>>(0);
  driver_test().RunInEnvironmentTypeContext([low_iman_writes](XhciTestEnvironment& env) {
    const RuntimeRegisterOffset zero_rtsoff = RuntimeRegisterOffset::Get().FromValue(0);
    env.fake_device().region()[IMAN::Get(zero_rtsoff, 0).addr()].SetWriteCallback(
        [low_iman_writes](uint64_t) { low_iman_writes->fetch_add(1, std::memory_order_relaxed); });
  });

  for (const uint32_t offset : {0u, std::numeric_limits<uint32_t>::max()}) {
    SCOPED_TRACE(offset);
    low_iman_writes->store(0, std::memory_order_release);
    driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
      fdf::MmioBuffer mmio = env.fake_device().mmio();
      USBCMD::Get(kCapLength).FromValue(0).set_ENABLE(1).set_INTE(1).set_HSEE(1).WriteTo(&mmio);
      env.fake_device().reset_usbcmd_writes();
    });

    xhci->SetRuntimeOffsetForTesting(offset);
    xhci->Shutdown(ZX_ERR_BAD_STATE);
    driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
      fdf::MmioBuffer mmio = env.fake_device().mmio();
      const USBCMD cmd = USBCMD::Get(kCapLength).ReadFrom(&mmio);
      EXPECT_EQ(cmd.ENABLE(), 0u);
      EXPECT_EQ(cmd.INTE(), 0u);
      EXPECT_EQ(cmd.HSEE(), 0u);
      EXPECT_EQ(env.fake_device().usbcmd_writes(), 1u);
    });
    EXPECT_EQ(low_iman_writes->load(std::memory_order_relaxed), 0u);
  }

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  driver_test().ShutdownAndDestroyDriver();

  EXPECT_EQ(low_iman_writes->load(std::memory_order_relaxed), 0u);
}

TEST_F(XhciMmioHarness, SurpriseRemovalSkipsUsbcmdResetRmwAndImanWrites) {
  UsbXhci* xhci = driver_test().driver();
  constexpr auto kUsbCmd = 7 * sizeof(uint32_t);
  constexpr auto kUsbSts = 8 * sizeof(uint32_t);
  auto usbcmd_reads = std::make_shared<std::atomic<size_t>>(0);
  auto usbcmd_writes = std::make_shared<std::atomic<size_t>>(0);
  auto iman0_writes = std::make_shared<std::atomic<size_t>>(0);
  auto surprise_removed = std::make_shared<std::atomic<bool>>(false);
  auto hold_usbsts_zero = std::make_shared<std::atomic<bool>>(true);
  auto release_usbsts =
      fit::defer([hold_usbsts_zero] { hold_usbsts_zero->store(false, std::memory_order_release); });
  auto doorbell0_rings = std::make_shared<std::atomic<size_t>>(0);
  SetDoorbellListener([doorbell0_rings](uint8_t doorbell, uint8_t /*target*/) {
    if (doorbell == 0) {
      doorbell0_rings->fetch_add(1, std::memory_order_relaxed);
    }
  });
  auto clear_doorbell = fit::defer([this] { SetDoorbellListener([](uint8_t, uint8_t) {}); });
  driver_test().RunInEnvironmentTypeContext([usbcmd_reads, usbcmd_writes, iman0_writes,
                                             surprise_removed,
                                             hold_usbsts_zero](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    env.fake_device().region()[kUsbCmd].SetReadCallback([usbcmd_reads, surprise_removed] {
      usbcmd_reads->fetch_add(1, std::memory_order_relaxed);
      return surprise_removed->load(std::memory_order_acquire)
                 ? std::numeric_limits<uint32_t>::max()
                 : 0u;
    });
    env.fake_device().region()[kUsbCmd].SetWriteCallback(
        [usbcmd_writes](uint64_t) { usbcmd_writes->fetch_add(1, std::memory_order_relaxed); });
    env.fake_device().region()[kUsbSts].SetReadCallback([surprise_removed, hold_usbsts_zero] {
      if (hold_usbsts_zero->load(std::memory_order_acquire)) {
        return 0u;
      }
      return surprise_removed->load(std::memory_order_acquire)
                 ? std::numeric_limits<uint32_t>::max()
                 : 1u;
    });
    env.fake_device().region()[IMAN::Get(rtsoff, 0).addr()].SetWriteCallback(
        [iman0_writes](uint64_t) { iman0_writes->fetch_add(1, std::memory_order_relaxed); });
  });

  // USBCMD == 0xFFFFFFFF must be treated as halted/stopping even if USBSTS has not yet read
  // all-ones, and SubmitCommand() must reject commands immediately without enqueueing a TRB or
  // ringing doorbell 0.
  surprise_removed->store(true, std::memory_order_release);
  EXPECT_TRUE(xhci->IsHaltedOrStopping());
  {
    auto cmd_promise = xhci->EnableSlotCommand();
    EXPECT_EQ(doorbell0_rings->load(std::memory_order_relaxed), 0u);
    EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
    EXPECT_STATUS(xhci->RunSynchronously(0, std::move(cmd_promise)), ZX_ERR_IO_NOT_PRESENT);
  }

  // On PCIe surprise removal (USBCMD/USBSTS == 0xFFFFFFFF), Shutdown() and Stop() must not
  // perform a RESET=1 RMW on USBCMD or touch IMAN, and clean Stop() records stopped_cleanly_ so
  // ~UsbXhci() performs no further MMIO accesses.
  hold_usbsts_zero->store(false, std::memory_order_release);
  usbcmd_writes->store(0, std::memory_order_release);
  iman0_writes->store(0, std::memory_order_release);
  xhci->Shutdown(ZX_ERR_BAD_STATE);
  EXPECT_EQ(usbcmd_writes->load(std::memory_order_relaxed), 0u);
  EXPECT_EQ(iman0_writes->load(std::memory_order_relaxed), 0u);

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  EXPECT_EQ(usbcmd_writes->load(std::memory_order_relaxed), 0u);
  EXPECT_EQ(iman0_writes->load(std::memory_order_relaxed), 0u);

  usbcmd_reads->store(0, std::memory_order_release);
  driver_test().ShutdownAndDestroyDriver();

  EXPECT_EQ(usbcmd_writes->load(std::memory_order_relaxed), 0u);
  EXPECT_EQ(iman0_writes->load(std::memory_order_relaxed), 0u);
  EXPECT_EQ(usbcmd_reads->load(std::memory_order_acquire), 0u);
}

TEST_F(XhciMmioHarness, ShutdownHaltTimeoutSkipsCommandRingDrain) {
  UsbXhci* xhci = driver_test().driver();
  auto cmd_ctx = xhci->GetCommandRing()->AllocateContext();
  ASSERT_TRUE(cmd_ctx);
  fpromise::bridge<TRB*, zx_status_t> cmd_bridge;
  cmd_ctx->completer = std::move(cmd_bridge.completer);
  auto cmd_done = std::make_shared<std::atomic<bool>>(false);
  auto cmd_status = std::make_shared<std::atomic<zx_status_t>>(ZX_OK);
  xhci->ScheduleTask(0, cmd_bridge.consumer.promise()
                            .then([cmd_done, cmd_status](fpromise::result<TRB*, zx_status_t>& res)
                                      -> fpromise::result<void, zx_status_t> {
                              cmd_status->store(res.is_ok() ? ZX_OK : res.error(),
                                                std::memory_order_release);
                              cmd_done->store(true, std::memory_order_release);
                              return fpromise::ok();
                            })
                            .box());
  TRB cmd_trb{};
  ASSERT_OK(xhci->GetCommandRing()->AddTRB(cmd_trb, std::move(cmd_ctx)));

  // Hold HCHalted == 0 so blocking Shutdown() times out without confirming controller halt;
  // Shutdown() must leave command_ring_ TRBs undrained and self-terminate before removing the
  // controller node.
  auto death_ctrl = InstallUnhaltedDeathTestControlOn(
      driver_test(), xhci, "SHUTDOWN_CMD_PINNED", [xhci, cmd_done] {
        return cmd_done->load(std::memory_order_acquire) || !xhci->HasControllerNodeForTesting();
      });

  xhci->SetHaltTimeoutForTesting(zx::msec(5));
  ASSERT_DEATH(
      {
        g_fail_on_take_pending_ring.store(xhci->GetCommandRing(), std::memory_order_release);
        death_ctrl->EnterDeathChild();
        xhci->Shutdown(ZX_ERR_BAD_STATE);
      },
      "SHUTDOWN_CMD_PINNED.*xHCI controller failed to halt with DMA buffers pinned");

  // Parent-process cleanup: allow halt so StopDriver() drains the command cleanly.
  death_ctrl->AllowHalt();
  EXPECT_TRUE(HasXhciChildNode());
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  EXPECT_TRUE(cmd_done->load(std::memory_order_acquire));
  EXPECT_STATUS(cmd_status->load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciHCHaltedTimeoutHarness,
       ShutdownSelfTerminatesWithoutRemovingNodeWhenBusAddDeviceBlockedOnUnhaltedEp0) {
  // Hold HCHalted == 0 while bus.AddDevice() is blocked waiting on EP0. Blocking Shutdown() must
  // self-terminate before draining rings or invoking controller_->Remove() so Driver Manager
  // cannot deadlock waiting for usb-bus to stop before calling UsbXhci::Stop().
  driver_test().driver()->SetHaltTimeoutForTesting(zx::msec(5));
  RunBlockedAddDeviceUnhaltedDeathTest("SHUTDOWN_BLOCKED_ADD_DEVICE_UNHALTED",
                                       /*fail_on_cmd_drain=*/true,
                                       /*require_node_present=*/true,
                                       [](UsbXhci* xhci) { xhci->Shutdown(ZX_ERR_BAD_STATE); });
}

TEST_F(XhciMmioHarness, MidHaltImanSurpriseRemovalSkipsImanWrite) {
  UsbXhci* xhci = driver_test().driver();
  constexpr uint8_t kCapLength = 0x1c;
  auto iman0_writes = std::make_shared<std::atomic<size_t>>(0);
  driver_test().RunInEnvironmentTypeContext([iman0_writes](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    auto& iman_reg = env.fake_device().region()[IMAN::Get(rtsoff, 0).addr()];
    iman_reg.SetReadCallback([] { return std::numeric_limits<uint32_t>::max(); });
    iman_reg.SetWriteCallback(
        [iman0_writes](uint64_t) { iman0_writes->fetch_add(1, std::memory_order_relaxed); });
    USBCMD::Get(kCapLength).ReadFrom(&mmio).set_ENABLE(1).set_INTE(1).WriteTo(&mmio);
  });

  xhci->Shutdown(ZX_ERR_BAD_STATE);
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  EXPECT_EQ(iman0_writes->load(std::memory_order_relaxed), 0u);
  driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    const USBCMD cmd = USBCMD::Get(kCapLength).ReadFrom(&mmio);
    EXPECT_EQ(cmd.ENABLE(), 0u);
    EXPECT_EQ(cmd.INTE(), 0u);
  });
}

TEST_F(XhciHCHaltedTimeoutHarness, DisableSlotFastPathAndStopRetriesHalt) {
  UsbXhci* xhci = driver_test().driver();
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  const uint8_t slot = static_cast<uint8_t>(dev.device_id + 1u);
  fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(dev.device_id);
  ASSERT_NE(dcbaa[slot], 0u);
  ASSERT_TRUE(state);
  auto req = QueueBulkOutRequest(dev.device_id);

  auto halt_ctrl = InstallHaltStatusControl();
  xhci->SetHaltTimeoutForTesting(zx::duration::infinite());
  ASSERT_NO_FATAL_FAILURE(RunOnNonBlockingDispatcher("test-disableslot-unhalted-shutdown",
                                                     [xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); }));
  driver_test().runtime().RunUntilIdle();
  ASSERT_TRUE(xhci->IsDeferredHaltPollActiveForTesting());
  EXPECT_FALSE(xhci->Running());
  EXPECT_FALSE(xhci->IsControllerHalted());

  // A DisableSlotCommand() hitting the IsHaltedOrStopping() fast path while USBSTS.HCHalted is
  // still 0 must keep dcbaa_[slot] and DeviceState intact rather than unlinking active DMA.
  EXPECT_STATUS(xhci->RunSynchronously(0, xhci->DisableSlotCommand(*state, state)),
                ZX_ERR_IO_NOT_PRESENT);
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  EXPECT_NE(dcbaa[slot], 0u);
  EXPECT_NE(xhci->GetDeviceState(dev.device_id), nullptr);
  EXPECT_FALSE(req->done.signaled());

  // Stop() cancels the active deferred poll and enters WaitForControllerHalt("Stop").
  // Snapshot halt_poll_entries_ after StartDeferredShutdownOnDispatcher() has already entered
  // kPolling so AllowHaltAfterPollEntry triggers strictly on Stop()'s own poll-loop entry.
  const uint32_t polls_before = xhci->HaltPollEntriesForTesting();
  halt_ctrl->AllowHaltAfterPollEntry(xhci, polls_before);
  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());

  EXPECT_FALSE(xhci->IsDeferredHaltPollActiveForTesting());
  EXPECT_TRUE(halt_ctrl->wait_entry_observed());
  EXPECT_EQ(halt_ctrl->unhalted_reads_remaining(), 0u);
  EXPECT_TRUE(xhci->IsControllerHalted());
  req->done.Wait();
  EXPECT_STATUS(req->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciHCHaltedTimeoutHarness, ShutdownOnNonBlockingDispatcherWhenAlreadyHaltedDrainsInline) {
  UsbXhci* xhci = driver_test().driver();
  uint64_t* dcbaa = GetDcbaa();
  ASSERT_NE(dcbaa, nullptr);
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  const uint8_t slot = static_cast<uint8_t>(dev.device_id + 1u);
  ASSERT_NE(dcbaa[slot], 0u);
  ASSERT_TRUE(HasXhciChildNode());
  auto req = QueueBulkOutRequest(dev.device_id);

  // Immediately report HCHalted == 1 when Shutdown() polls after InitiateControllerHalt().
  auto halt_ctrl = InstallHaltStatusControl(/*initial_unhalted_reads=*/0);
  const uint32_t wait_entries_before = xhci->HaltWaitEntriesForTesting();

  ASSERT_NO_FATAL_FAILURE(RunOnNonBlockingDispatcher("test-nonblocking-already-halted",
                                                     [xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); }));

  // Non-blocking Shutdown() must take the inline IsControllerHalted() fast path: pending transfers
  // drained immediately on the caller thread without entering WaitForControllerHalt() or
  // scheduling a deferred poll on dispatcher().
  EXPECT_TRUE(req->done.signaled());
  WaitForDeferredHalt();
  EXPECT_EQ(xhci->HaltWaitEntriesForTesting(), wait_entries_before);
  EXPECT_FALSE(xhci->IsDeferredHaltPollActiveForTesting());
  EXPECT_TRUE(WaitUntil([this] { return !HasXhciChildNode(); }));
  ASSERT_OK(xhci->FlushDdkCallbacksForTesting());
  EXPECT_STATUS(req->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(XhciHCHaltedTimeoutHarness, UsbHciEnableEndpointShutdownHaltTimeoutKeepsBuffersPinned) {
  RunUsbHciEnableEndpointHaltTimeoutTest(/*abort_via_stop=*/false);
}

TEST_F(XhciHCHaltedTimeoutHarness, UsbHciEnableEndpointStopHaltTimeoutKeepsBuffersPinned) {
  RunUsbHciEnableEndpointHaltTimeoutTest(/*abort_via_stop=*/true);
}

TEST_F(XhciMmioHarness, ShutdownAfterCleanStopPerformsNoMmio) {
  UsbXhci* xhci = driver_test().driver();
  ASSERT_TRUE(HasXhciChildNode());

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());

  constexpr auto kUsbCmd = 7 * sizeof(uint32_t);
  constexpr auto kUsbSts = 8 * sizeof(uint32_t);
  auto mmio_accesses = std::make_shared<std::atomic<size_t>>(0);
  driver_test().RunInEnvironmentTypeContext([mmio_accesses](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
    auto count_read = [mmio_accesses] -> uint64_t {
      mmio_accesses->fetch_add(1, std::memory_order_relaxed);
      return 0;
    };
    auto count_write = [mmio_accesses](uint64_t) {
      mmio_accesses->fetch_add(1, std::memory_order_relaxed);
    };
    env.fake_device().region()[kUsbCmd].SetReadCallback(count_read);
    env.fake_device().region()[kUsbCmd].SetWriteCallback(count_write);
    env.fake_device().region()[kUsbSts].SetReadCallback(count_read);
    env.fake_device().region()[kUsbSts].SetWriteCallback(count_write);
    auto& iman_reg = env.fake_device().region()[IMAN::Get(rtsoff, 0).addr()];
    iman_reg.SetReadCallback(count_read);
    iman_reg.SetWriteCallback(count_write);
  });

  xhci->Shutdown(ZX_ERR_BAD_STATE);
  ASSERT_NO_FATAL_FAILURE(RunOnNonBlockingDispatcher("test-nonblocking-shutdown-after-stop",
                                                     [xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); }));
  driver_test().runtime().RunUntilIdle();
  EXPECT_TRUE(xhci->IsControllerHalted());
  EXPECT_TRUE(xhci->IsHaltedOrStopping());
  EXPECT_TRUE(HasXhciChildNode());
  EXPECT_EQ(mmio_accesses->load(std::memory_order_relaxed), 0u);

  driver_test().ShutdownAndDestroyDriver();
  EXPECT_EQ(mmio_accesses->load(std::memory_order_relaxed), 0u);
}

TEST_F(XhciHCHaltedTimeoutHarness, DeferredShutdownDrainsInlineWhenHaltedBeforeDispatcherRuns) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  FakeUsbDevice dev = ConnectDevice(1, USB_SPEED_HIGH);
  ASSERT_TRUE(HasXhciChildNode());
  auto req = QueueBulkOutRequest(dev.device_id);

  // Hold HCHalted == 0 when non-blocking Shutdown() queues StartDeferredShutdownOnDispatcher(),
  // then assert HCHalted == 1 before dispatcher() runs that task so it drains and removes the
  // node without starting a poll loop.
  auto halt_ctrl = InstallHaltStatusControl();
  const uint32_t poll_entries_before = xhci->HaltPollEntriesForTesting();
  ASSERT_NO_FATAL_FAILURE(RunOnNonBlockingDispatcher("test-nonblocking-halt-before-dispatch",
                                                     [xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); }));
  EXPECT_FALSE(req->done.signaled());

  halt_ctrl->AllowHaltAfterReads(0);
  driver_test().runtime().RunUntilIdle();

  EXPECT_EQ(xhci->HaltPollEntriesForTesting(), poll_entries_before);
  EXPECT_FALSE(xhci->IsDeferredHaltPollActiveForTesting());
  req->done.Wait();
  EXPECT_STATUS(req->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(WaitUntil([this] { return !HasXhciChildNode(); }));

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
}

TEST_F(XhciHCHaltedTimeoutHarness, DeferredHaltPollExitsWhenConcurrentBlockingShutdownHalts) {
  UsbXhci* xhci = driver_test().driver();
  ASSERT_TRUE(HasXhciChildNode());

  // Start deferred polling with an infinite deadline, then run a concurrent blocking Shutdown()
  // that releases the gate upon entering WaitForControllerHalt() so HCHalted asserts to 1.
  // PollControllerHaltOnDispatcher() must observe HCHalted == 1, exit cleanly, and remove the node.
  auto gate = InstallDeferredHaltGate();
  ASSERT_NO_FATAL_FAILURE(RunOnNonBlockingDispatcher("test-nonblocking-midpoll-halt",
                                                     [xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); }));
  RunUntilDeferredHaltPolls(gate.get(), 2u);
  ASSERT_TRUE(xhci->IsDeferredHaltPollActiveForTesting());

  gate->ReleaseAfterWaitEntry(xhci, xhci->HaltWaitEntriesForTesting());
  std::thread blocking_shutdown([xhci] { xhci->Shutdown(ZX_ERR_BAD_STATE); });
  blocking_shutdown.join();

  WaitForDeferredHalt();
  EXPECT_TRUE(gate->wait_entry_observed());
  EXPECT_FALSE(xhci->IsDeferredHaltPollActiveForTesting());
  EXPECT_TRUE(xhci->IsControllerHalted());
  EXPECT_TRUE(WaitUntil([this] { return !HasXhciChildNode(); }));

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
}

TEST_F(XhciHCHaltedTimeoutHarness, StopRedrainsEp0WhenHCHaltedAssertsAfterInterrupterStop) {
  UsbXhci* xhci = driver_test().driver();
  auto doorbell = InstallCommandDoorbellListener();

  BlockedAddDeviceOnEp0 blocked = StartBlockedAddDeviceOnEp0(1);
  ASSERT_NE(*blocked.ep0_req, nullptr);

  // Keep HCHalted == 0 through the first post-stop DrainUntilQuiescent() USBSTS check inside
  // TeardownHardwareAndDispatchers(), then flip HCHalted == 1 on the next USBSTS read
  // (AssertControllerHaltedOrTerminate()'s check). The pre-ShutdownDdkInteractionDispatcher()
  // re-drain must drain EP0 and unblock bus.AddDevice() so Stop() completes cleanly instead of
  // hanging.
  constexpr auto kUsbSts = 8 * sizeof(uint32_t);
  constexpr uint8_t kCapLength = 0x1c;
  struct LateHaltState {
    fbl::Mutex lock;
    bool active __TA_GUARDED(lock) = true;
    size_t post_stop_reads __TA_GUARDED(lock) = 0;
    bool ep0_pending_on_flip __TA_GUARDED(lock) = false;
  };
  auto late_halt = std::make_shared<LateHaltState>();
  auto release_on_exit = fit::defer([late_halt] {
    fbl::AutoLock _(&late_halt->lock);
    late_halt->active = false;
  });
  xhci->SetHaltTimeoutForTesting(zx::msec(5));
  const std::shared_ptr<BulkRequestResult>& tracked_ep0 = *blocked.ep0_req;
  driver_test().RunInEnvironmentTypeContext(
      [late_halt, xhci, tracked_ep0](XhciTestEnvironment& env) {
        env.fake_device().region()[kUsbSts].SetReadCallback([late_halt, xhci, tracked_ep0] {
          bool halted = false;
          {
            fbl::AutoLock _(&late_halt->lock);
            if (!late_halt->active) {
              halted = true;
            } else if (!xhci->interrupter(0).active()) {
              // Read #1 after interrupter(0).Stop() is the first DrainUntilQuiescent() check;
              // flip HCHalted = 1 starting on read #2 (AssertControllerHaltedOrTerminate()).
              ++late_halt->post_stop_reads;
              if (late_halt->post_stop_reads == 2u) {
                late_halt->ep0_pending_on_flip = !tracked_ep0->done.signaled();
              }
              halted = late_halt->post_stop_reads >= 2u;
            }
          }
          auto sts = USBSTS::Get(kCapLength).FromValue(0);
          sts.set_HCHalted(halted ? 1 : 0);
          return sts.reg_value();
        });
      });

  stopped_ = true;
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  blocked.add_returned->Wait();
  EXPECT_STATUS(blocked.ep0_status->load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  {
    fbl::AutoLock _(&late_halt->lock);
    EXPECT_GE(late_halt->post_stop_reads, 2u);
    EXPECT_TRUE(late_halt->ep0_pending_on_flip);
  }
}

class NoOpStopUsbXhci final : public UsbXhci {
 public:
  static DriverRegistration GetDriverRegistration() {
    return FUCHSIA_DRIVER_REGISTRATION_V1(fdf_internal::DriverServer2<NoOpStopUsbXhci>::initialize,
                                          fdf_internal::DriverServer2<NoOpStopUsbXhci>::destroy);
  }

  void Stop(fdf::StopCompleter completer) override { completer(zx::ok()); }
};

class NoOpStopXhciTestConfig final {
 public:
  using DriverType = NoOpStopUsbXhci;
  using EnvironmentType = XhciTestEnvironment;
};

class XhciDirectDestructorTest : public XhciHarness {
 protected:
  XhciDirectDestructorTest() : XhciHarness(std::nullopt) {}

  void SetUp() override {
    ASSERT_TRUE(destructor_driver_test_
                    .StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
                      xhci_config::Config fake_config;
                      fake_config.enable_suspend() = false;
                      args.config(fake_config.ToVmo());
                    })
                    .is_ok());
    ASSERT_OK(destructor_driver_test_.driver()->TestInit(this));
    destructor_driver_test_.driver()->SetHaltTimeoutForTesting(zx::duration::infinite());
  }

  void TearDown() override {
    if (!stopped_) {
      StopDestructorDriver();
    }
    if (!destroyed_) {
      ShutdownAndDestroyDestructorDriver();
    }
  }

  fdf_testing::ForegroundDriverTest<NoOpStopXhciTestConfig>& destructor_driver_test() {
    return destructor_driver_test_;
  }

  void StopDestructorDriver() {
    stopped_ = true;
    ASSERT_TRUE(destructor_driver_test_.StopDriver().is_ok());
  }

  void ShutdownAndDestroyDestructorDriver() {
    destroyed_ = true;
    destructor_driver_test_.ShutdownAndDestroyDriver();
  }

  // DeviceState::AddressDeviceCommand() rejects halted or stopped
  // controllers, so set USBCMD.RS only while addressing |slot| (initializing
  // its EP0 ring and contexts), then clear it again before aborting the
  // pending Address Device command.
  void AddressSlotThenStopAndAbort(uint8_t slot) {
    UsbXhci* xhci = destructor_driver_test_.driver();
    SetControllerEnabledOn(destructor_driver_test_, true);
    auto address_promise = xhci->AddressDeviceCommand(slot, 1, std::nullopt, true);
    SetControllerEnabledOn(destructor_driver_test_, false);
    {
      fbl::RefPtr<DeviceState> state = xhci->GetDeviceState(UsbXhci::SlotIdToDeviceId(slot));
      ASSERT_TRUE(state);
      fbl::AutoLock _(&state->transaction_lock());
      ASSERT_TRUE(state->GetEndpoint().transfer_ring().active());
      ASSERT_NE(state->GetInputContext(), nullptr);
    }
    xhci->AbortPendingCommands();
  }

 private:
  fdf_testing::ForegroundDriverTest<NoOpStopXhciTestConfig> destructor_driver_test_;
  bool stopped_ = false;
  bool destroyed_ = false;
};

TEST_F(XhciDirectDestructorTest, SurpriseRemovalSkipsHaltRetryAndRmw) {
  constexpr auto kUsbCmd = 7 * sizeof(uint32_t);
  constexpr auto kUsbSts = 8 * sizeof(uint32_t);
  auto usbcmd_reads = std::make_shared<std::atomic<size_t>>(0);
  auto usbcmd_writes = std::make_shared<std::atomic<size_t>>(0);
  auto iman0_writes = std::make_shared<std::atomic<size_t>>(0);

  destructor_driver_test().RunInEnvironmentTypeContext(
      [usbcmd_reads, usbcmd_writes, iman0_writes](XhciTestEnvironment& env) {
        fdf::MmioBuffer mmio = env.fake_device().mmio();
        const RuntimeRegisterOffset rtsoff = RuntimeRegisterOffset::Get().ReadFrom(&mmio);
        env.fake_device().region()[kUsbCmd].SetReadCallback([usbcmd_reads] {
          usbcmd_reads->fetch_add(1, std::memory_order_relaxed);
          return std::numeric_limits<uint32_t>::max();
        });
        env.fake_device().region()[kUsbCmd].SetWriteCallback(
            [usbcmd_writes](uint64_t) { usbcmd_writes->fetch_add(1, std::memory_order_relaxed); });
        env.fake_device().region()[kUsbSts].SetReadCallback(
            [] { return std::numeric_limits<uint32_t>::max(); });
        env.fake_device().region()[IMAN::Get(rtsoff, 0).addr()].SetWriteCallback(
            [iman0_writes](uint64_t) { iman0_writes->fetch_add(1, std::memory_order_relaxed); });
      });

  StopDestructorDriver();
  usbcmd_reads->store(0, std::memory_order_release);
  usbcmd_writes->store(0, std::memory_order_release);
  iman0_writes->store(0, std::memory_order_release);
  ShutdownAndDestroyDestructorDriver();

  EXPECT_EQ(usbcmd_reads->load(std::memory_order_acquire), 1u);
  EXPECT_EQ(usbcmd_writes->load(std::memory_order_relaxed), 0u);
  EXPECT_EQ(iman0_writes->load(std::memory_order_relaxed), 0u);
}

TEST_F(XhciDirectDestructorTest, RetriesHaltRemasksImanAndDrains) {
  UsbXhci* xhci = destructor_driver_test().driver();
  constexpr uint8_t kCapLength = 0x1c;

  std::shared_ptr<libsync::Completion> bindings_empty =
      destructor_driver_test().RunInEnvironmentTypeContext<std::shared_ptr<libsync::Completion>>(
          [](XhciTestEnvironment& env) { return env.fake_phy().bindings_empty(); });

  // First run a prior Shutdown() that enters WaitForControllerHalt() and halts after 2 unhalted
  // reads, leaving USBCMD.ENABLE == 0 without self-terminating.
  auto halt_ctrl = InstallHaltStatusControlOn(destructor_driver_test(),
                                              /*initial_unhalted_reads=*/2);
  destructor_driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    USBCMD::Get(kCapLength).ReadFrom(&mmio).set_ENABLE(1).set_INTE(1).WriteTo(&mmio);
  });
  xhci->Shutdown(ZX_ERR_BAD_STATE);
  ASSERT_TRUE(xhci->IsControllerHalted());
  destructor_driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    ASSERT_EQ(USBCMD::Get(kCapLength).ReadFrom(&mmio).ENABLE(), 0u);
  });

  auto cmd_ctx = xhci->GetCommandRing()->AllocateContext();
  ASSERT_TRUE(cmd_ctx);
  fpromise::bridge<TRB*, zx_status_t> cmd_bridge;
  cmd_ctx->completer = std::move(cmd_bridge.completer);
  auto cmd_done = std::make_shared<std::atomic<bool>>(false);
  auto cmd_status = std::make_shared<std::atomic<zx_status_t>>(ZX_OK);
  xhci->ScheduleTask(0, cmd_bridge.consumer.promise()
                            .then([cmd_done, cmd_status](fpromise::result<TRB*, zx_status_t>& res)
                                      -> fpromise::result<void, zx_status_t> {
                              cmd_status->store(res.is_ok() ? ZX_OK : res.error(),
                                                std::memory_order_release);
                              cmd_done->store(true, std::memory_order_release);
                              return fpromise::ok();
                            })
                            .box());
  TRB cmd_trb{};
  ASSERT_OK(xhci->GetCommandRing()->AddTRB(cmd_trb, std::move(cmd_ctx)));

  // Now hold HCHalted == 0 again while USBCMD.ENABLE == 0, and re-assert IMAN(0).IE = 1 after the
  // first pre-interrupter-stop mask. ~UsbXhci() must still enter WaitForControllerHalt() via
  // !IsControllerHalted(), re-mask IMAN(0).IE = 0 after stopping interrupters, and drain pending
  // commands.
  halt_ctrl->AllowHaltAfterPollEntry(xhci, xhci->HaltPollEntriesForTesting(),
                                     /*unhalted_reads_after_entry=*/1);
  destructor_driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    const uint32_t iman_ie =
        IMAN::Get(RuntimeRegisterOffset::Get().FromValue(0), 0).FromValue(0).set_IE(1).reg_value();
    env.fake_device().reset_iman0_tracking();
    env.fake_device().set_iman0(iman_ie);
    env.fake_device().set_iman0_reassert_once(iman_ie);
  });

  StopDestructorDriver();
  ShutdownAndDestroyDestructorDriver();

  bindings_empty->Wait();
  EXPECT_TRUE(cmd_done->load(std::memory_order_acquire));
  EXPECT_STATUS(cmd_status->load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_TRUE(halt_ctrl->wait_entry_observed());
  EXPECT_EQ(halt_ctrl->unhalted_reads_remaining(), 0u);
  destructor_driver_test().RunInEnvironmentTypeContext([](XhciTestEnvironment& env) {
    EXPECT_GE(env.fake_device().iman0_writes(), 2u);
    EXPECT_EQ(IMAN::Get(RuntimeRegisterOffset::Get().FromValue(0), 0)
                  .FromValue(env.fake_device().iman0())
                  .IE(),
              0u);
    fdf::MmioBuffer mmio = env.fake_device().mmio();
    EXPECT_EQ(USBCMD::Get(kCapLength).ReadFrom(&mmio).ENABLE(), 0u);
    EXPECT_EQ(env.fake_phy().binding_count(), 0u);
  });
}

TEST_F(XhciDirectDestructorTest, SelfTerminatesWhenUnhalted) {
  UsbXhci* xhci = destructor_driver_test().driver();
  xhci->SetHaltTimeoutForTesting(zx::msec(50));
  auto death_ctrl = InstallUnhaltedDeathTestControlOn(
      destructor_driver_test(), xhci, "DESTRUCTOR_HALT_POLLED",
      [xhci] { return xhci->IsDdkInteractionShuttingDownForTesting(); },
      [xhci] { return xhci->interrupter(0).active(); });

  StopDestructorDriver();
  ASSERT_DEATH(
      {
        death_ctrl->EnterDeathChild();
        destructor_driver_test().ShutdownAndDestroyDriver();
      },
      "DESTRUCTOR_HALT_POLLED.*xHCI controller failed to halt with DMA buffers pinned");

  // Parent process restores HCHalted == 1 and tears down the driver cleanly.
  death_ctrl->AllowHalt();
  ShutdownAndDestroyDestructorDriver();
}

TEST_F(XhciDirectDestructorTest, UnstoppedDestructorClearsAliveTokenForOutlivingDeviceState) {
  UsbXhci* xhci = destructor_driver_test().driver();
  std::shared_ptr<const std::atomic<bool>> alive_token = xhci->alive_token();
  ASSERT_TRUE(alive_token);
  EXPECT_TRUE(alive_token->load(std::memory_order_acquire));

  constexpr uint8_t kSlot = 1;
  xhci->SetDeviceInformation(kSlot, 1, std::nullopt);
  ASSERT_NO_FATAL_FAILURE(AddressSlotThenStopAndAbort(kSlot));

  std::shared_ptr<RequestOutcome> req_outcome;
  ASSERT_NO_FATAL_FAILURE(QueueTrackedEp0Request(kSlot, &req_outcome, xhci));

  fbl::RefPtr<DeviceState> external_state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(kSlot));
  ASSERT_TRUE(external_state);
  EXPECT_EQ(external_state->GetSlot(), kSlot);

  // NoOpStopXhciTestConfig leaves stopped_cleanly_ == false so
  // ShutdownAndDestroyDestructorDriver() exercises unstopped ~UsbXhci().
  StopDestructorDriver();
  ShutdownAndDestroyDestructorDriver();
  EXPECT_FALSE(alive_token->load(std::memory_order_acquire));
  ASSERT_FALSE(req_outcome->completed.load(std::memory_order_acquire));

  external_state.reset();
  EXPECT_TRUE(req_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(req_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(req_outcome->actual.load(std::memory_order_acquire), 0u);
}

TEST_F(XhciDirectDestructorTest, DestructorHaltsAndReleasesQuarantinedDmaAfterDeviceStatesTaken) {
  UsbXhci* xhci = destructor_driver_test().driver();
  xhci->SetHaltTimeoutForTesting(zx::msec(50));
  auto req_completed = std::make_shared<std::atomic<bool>>(false);
  auto death_ctrl = InstallUnhaltedDeathTestControlOn(
      destructor_driver_test(), xhci, "QUARANTINE_DESTRUCTOR_HALT_POLLED",
      [xhci, req_completed] {
        return xhci->IsDdkInteractionShuttingDownForTesting() ||
               req_completed->load(std::memory_order_acquire);
      },
      [xhci] { return xhci->interrupter(0).active(); });
  std::shared_ptr<const std::atomic<bool>> alive_token = xhci->alive_token();
  ASSERT_TRUE(alive_token);

  constexpr uint8_t kSlot = 1;
  xhci->SetDeviceInformation(kSlot, 1, std::nullopt);
  ASSERT_NO_FATAL_FAILURE(AddressSlotThenStopAndAbort(kSlot));

  std::shared_ptr<RequestOutcome> req_outcome;
  ASSERT_NO_FATAL_FAILURE(QueueTrackedEp0Request(kSlot, &req_outcome, xhci, [req_completed] {
    req_completed->store(true, std::memory_order_release);
  }));

  // Quarantine the Banjo request while !Running() and HCHalted == 0.
  fbl::RefPtr<DeviceState> state = xhci->TakeDeviceState(UsbXhci::SlotIdToDeviceId(kSlot));
  ASSERT_TRUE(state);
  {
    auto restore_running = fit::defer([xhci] { xhci->SetRunningForTesting(true); });
    xhci->SetRunningForTesting(false);
    state.reset();
  }
  ASSERT_FALSE(req_outcome->completed.load(std::memory_order_acquire));
  EXPECT_EQ(xhci->QuarantinedEntryCountForTesting(), 3u);

  // Even after device_state_ is cleared, unhalted ~UsbXhci() must poll for
  // halt and self-terminate instead of skipping teardown or unpinning DMA.
  {
    const fbl::Array<fbl::RefPtr<DeviceState>> taken = xhci->TakeAllDeviceStates();
    ASSERT_FALSE(taken.empty());
  }
  ASSERT_FALSE(xhci->HasDeviceState());
  StopDestructorDriver();
  ASSERT_DEATH(
      {
        death_ctrl->EnterDeathChild();
        destructor_driver_test().ShutdownAndDestroyDriver();
      },
      "QUARANTINE_DESTRUCTOR_HALT_POLLED.*xHCI controller failed to halt with DMA buffers pinned");

  // Once HCHalted == 1, ~UsbXhci() drains and completes the quarantined Banjo
  // request and clears alive_token_.
  death_ctrl->AllowHalt();
  ShutdownAndDestroyDestructorDriver();
  EXPECT_FALSE(alive_token->load(std::memory_order_acquire));
  EXPECT_TRUE(req_outcome->completed.load(std::memory_order_acquire));
  EXPECT_STATUS(req_outcome->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(req_outcome->actual.load(std::memory_order_acquire), 0u);
}

TEST_F(XhciHarness, HciFinalizePartialInterrupterStartFailureReleasesIrqsAndFencesStop) {
  set_fail_interrupter_start_index(1);

  std::shared_ptr<libsync::Completion> phy_empty;
  driver_test().RunInEnvironmentTypeContext([&](XhciTestEnvironment& env) {
    env.fake_device().set_max_intrs(2);
    env.set_irq_count(2);
    phy_empty = env.fake_phy().bindings_empty();
  });
  ASSERT_TRUE(driver_test()
                  .StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
                    xhci_config::Config fake_config;
                    fake_config.enable_suspend() = false;
                    args.config(fake_config.ToVmo());
                  })
                  .is_ok());

  ASSERT_STATUS(driver_test().driver()->TestInit(this), ZX_ERR_INTERNAL);
  EXPECT_EQ(started_interrupters_mask(), 0x1u);
  EXPECT_FALSE(driver_test().driver()->Running());
  EXPECT_FALSE(driver_test().driver()->HasDeviceState());
  EXPECT_FALSE(driver_test().driver()->HasPhyClientForTesting());
  EXPECT_TRUE(driver_test().driver()->IsDdkInteractionShuttingDownForTesting());
  // bringup_ must already be signaled so any waiting interrupter exits immediately.
  EXPECT_TRUE(driver_test().driver()->IsBringupSignaledForTesting());

  phy_empty->Wait();
  size_t cmd_sts_reads_after_fail = 0;
  driver_test().RunInEnvironmentTypeContext([&](XhciTestEnvironment& env) {
    for (size_t i = 0; i < 2; i++) {
      zx_info_handle_count_t info{};
      ASSERT_OK(env.irq(i)->get_info(ZX_INFO_HANDLE_COUNT, &info, sizeof(info), nullptr, nullptr));
      EXPECT_EQ(info.handle_count, 1u) << "irq " << i << " leaked";
    }
    cmd_sts_reads_after_fail = env.fake_device().cmd_or_sts_reads();
  });

  // Subsequent StopDriver() must skip MMIO reads after phy_ was already closed.
  ASSERT_TRUE(driver_test().StopDriver().is_ok());
  driver_test().RunInEnvironmentTypeContext([&](XhciTestEnvironment& env) {
    EXPECT_EQ(env.fake_device().cmd_or_sts_reads(), cmd_sts_reads_after_fail);
  });
}

TEST(InputContextHelpersTest, RoundTrips32And64ByteContexts) {
  auto factory = ddk_fake::CreateBufferFactory();
  const size_t page_size = zx_system_get_page_size();
  constexpr uint32_t kSentinel = 0xa5a5a5a5u;

  for (size_t slot_size : {32u, 64u}) {
    std::unique_ptr<dma_buffer::PagedBuffer> buffer;
    ASSERT_OK(
        factory->CreatePaged(zx::bti(), page_size, dma_buffer::CacheOptions::kDisabled, &buffer));
    for (size_t off = 0; off < page_size; off += sizeof(uint32_t)) {
      ASSERT_OK(buffer->WriteStruct<uint32_t>(kSentinel, off));
    }

    constexpr size_t kLastEpIndex = kMaxEndpoints - 2;
    EndpointContext last_ep_ctx = {};
    last_ep_ctx.set_MAX_ESIT_PAYLOAD_HI(0x12u)
        .set_Interval(9u)
        .set_Mult(2u)
        .set_MAX_PACKET_SIZE(1024u)
        .set_MaxBurstSize(15u)
        .set_EP_TYPE(EndpointContext::BulkIn)
        .set_CErr(3u)
        .set_MAX_ESIT_PAYLOAD_LOW(0x3456u)
        .set_AVG_TRB_LENGTH(0x0400u);
    last_ep_ctx.dequeue_pointer_a = 0x12345671u;
    last_ep_ctx.dequeue_pointer_b = 0x89abcdefu;

    EndpointContext ep0_ctx = {};
    ep0_ctx.set_MAX_ESIT_PAYLOAD_HI(0x34u)
        .set_Interval(3u)
        .set_Mult(1u)
        .set_MAX_PACKET_SIZE(64u)
        .set_MaxBurstSize(0u)
        .set_EP_TYPE(EndpointContext::Control)
        .set_CErr(3u)
        .set_MAX_ESIT_PAYLOAD_LOW(0x0040u)
        .set_AVG_TRB_LENGTH(0x0008u);
    ep0_ctx.dequeue_pointer_a = 0x2468ace1u;
    ep0_ctx.dequeue_pointer_b = 0x13579bdfu;

    SlotContext slot_ctx = {};
    slot_ctx.set_CONTEXT_ENTRIES(31u)
        .set_HUB(1u)
        .set_MULTI_TT(1u)
        .set_SPEED(3u)
        .set_ROUTE_STRING(0x54321u)
        .set_PORT_COUNT(7u)
        .set_PORTNO(5u)
        .set_MAX_EXIT_LATENCY(0x0123u)
        .set_INTERRUPTER_TARGET(2u)
        .set_TTT(3u)
        .set_PARENT_PORT_NUMBER(4u)
        .set_PARENT_HUB_SLOT_ID(6u);
    slot_ctx.d = 0xdeadbeefu;

    // Write higher contexts before lower contexts so any over-wide write from a lower context
    // would clobber higher contexts or intervening padding sentinels.
    WriteEndpointContext(*buffer, slot_size, kLastEpIndex, last_ep_ctx);
    WriteEndpointContext(*buffer, slot_size, 0, ep0_ctx);
    WriteSlotContext(*buffer, slot_size, slot_ctx);
    WriteInputControlContext(*buffer, {.drop_flags = 0x12345678u, .add_flags = 0x9abcdef0u});

    const InputControlContext got_ctrl = ReadInputControlContext(*buffer);
    EXPECT_EQ(got_ctrl.drop_flags, 0x12345678u);
    EXPECT_EQ(got_ctrl.add_flags, 0x9abcdef0u);

    const SlotContext got_slot = ReadSlotContext(*buffer, slot_size);
    EXPECT_EQ(got_slot.a, slot_ctx.a);
    EXPECT_EQ(got_slot.b, slot_ctx.b);
    EXPECT_EQ(got_slot.c, slot_ctx.c);
    EXPECT_EQ(got_slot.d, slot_ctx.d);

    const EndpointContext got_ep0 = ReadEndpointContext(*buffer, slot_size, 0);
    EXPECT_EQ(got_ep0.a, ep0_ctx.a);
    EXPECT_EQ(got_ep0.b, ep0_ctx.b);
    EXPECT_EQ(got_ep0.dequeue_pointer_a, ep0_ctx.dequeue_pointer_a);
    EXPECT_EQ(got_ep0.dequeue_pointer_b, ep0_ctx.dequeue_pointer_b);
    EXPECT_EQ(got_ep0.c, ep0_ctx.c);

    const EndpointContext got_last_ep = ReadEndpointContext(*buffer, slot_size, kLastEpIndex);
    EXPECT_EQ(got_last_ep.a, last_ep_ctx.a);
    EXPECT_EQ(got_last_ep.b, last_ep_ctx.b);
    EXPECT_EQ(got_last_ep.dequeue_pointer_a, last_ep_ctx.dequeue_pointer_a);
    EXPECT_EQ(got_last_ep.dequeue_pointer_b, last_ep_ctx.dequeue_pointer_b);
    EXPECT_EQ(got_last_ep.c, last_ep_ctx.c);

    // Independently verify xHCI 1.2 §6.2.5 raw byte offsets for all dwords and
    // trailing padding.
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(0).value(), 0x12345678u);
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(4).value(), 0x9abcdef0u);
    for (size_t off = sizeof(InputControlContext); off < slot_size; off += sizeof(uint32_t)) {
      EXPECT_EQ(buffer->ReadStruct<uint32_t>(off).value(), kSentinel);
    }

    EXPECT_EQ(buffer->ReadStruct<uint32_t>(slot_size).value(), slot_ctx.a);
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(slot_size + 4).value(), slot_ctx.b);
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(slot_size + 8).value(), slot_ctx.c);
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(slot_size + 12).value(), slot_ctx.d);
    for (size_t off = sizeof(SlotContext); off < slot_size; off += sizeof(uint32_t)) {
      EXPECT_EQ(buffer->ReadStruct<uint32_t>(slot_size + off).value(), kSentinel);
    }

    const size_t ep0_base = 2 * slot_size;
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(ep0_base).value(), ep0_ctx.a);
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(ep0_base + 4).value(), ep0_ctx.b);
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(ep0_base + 8).value(), ep0_ctx.dequeue_pointer_a);
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(ep0_base + 12).value(), ep0_ctx.dequeue_pointer_b);
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(ep0_base + 16).value(), ep0_ctx.c);
    for (size_t off = sizeof(EndpointContext); off < slot_size; off += sizeof(uint32_t)) {
      EXPECT_EQ(buffer->ReadStruct<uint32_t>(ep0_base + off).value(), kSentinel);
    }

    const size_t last_ep_base = (2 + kLastEpIndex) * slot_size;
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(last_ep_base).value(), last_ep_ctx.a);
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(last_ep_base + 4).value(), last_ep_ctx.b);
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(last_ep_base + 8).value(),
              last_ep_ctx.dequeue_pointer_a);
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(last_ep_base + 12).value(),
              last_ep_ctx.dequeue_pointer_b);
    EXPECT_EQ(buffer->ReadStruct<uint32_t>(last_ep_base + 16).value(), last_ep_ctx.c);
    for (size_t off = sizeof(EndpointContext); off < slot_size; off += sizeof(uint32_t)) {
      EXPECT_EQ(buffer->ReadStruct<uint32_t>(last_ep_base + off).value(), kSentinel);
    }
  }
}

TEST_F(XhciMmioHarness, CancelAllHoldsTransferCompletionAcrossRequestComplete) {
  ASSERT_NO_FATAL_FAILURE(VerifyTransferCompletionHeldAcrossRequestComplete(
      ZX_ERR_CANCELED, [](UsbXhci* xhci, uint32_t device_id, uint8_t /*slot*/, uint8_t ep_addr,
                          ScopedControl<CommandDoorbellControl>& /*doorbell*/) {
        ASSERT_FALSE(xhci->IsHaltedOrStopping());
        EXPECT_OK(xhci->UsbHciCancelAll(device_id, ep_addr));
      }));
}

TEST_F(XhciMmioHarness, CancelAllWhileDisconnectingHoldsTransferCompletionAcrossRequestComplete) {
  ASSERT_NO_FATAL_FAILURE(VerifyTransferCompletionHeldAcrossRequestComplete(
      ZX_ERR_CANCELED, [this](UsbXhci* xhci, uint32_t device_id, uint8_t /*slot*/, uint8_t ep_addr,
                              ScopedControl<CommandDoorbellControl>& doorbell) {
        ASSERT_FALSE(xhci->IsHaltedOrStopping());
        auto release_hold = HoldCommands(doorbell);
        auto outcome = ScheduleAsync(xhci->UsbHciCancelAllAsync(device_id, ep_addr));
        ASSERT_TRUE(doorbell->command_queued.signaled());
        auto pending = xhci->GetCommandRing()->TakePendingTRBs();
        ASSERT_EQ(pending.size_slow(), 1u);
        auto stop_cmd = pending.pop_front();
        ASSERT_NE(stop_cmd->trb, nullptr);
        ASSERT_EQ(Control::FromTRB(stop_cmd->trb).Type(), Control::StopEndpointCommand);
        ASSERT_TRUE(stop_cmd->completer.has_value());
        auto state = xhci->GetDeviceState(device_id);
        ASSERT_TRUE(state);
        {
          fbl::AutoLock _(&state->transaction_lock());
          state->Disconnect();
        }
        stop_cmd->completer->complete_ok(&doorbell->success_event);
        xhci->RunUntilIdle();
        EXPECT_TRUE(outcome->done);
        EXPECT_OK(outcome->status);
      }));
}

TEST_F(XhciMmioHarness, CancelAllWhenHaltedHoldsTransferCompletionAcrossRequestComplete) {
  ASSERT_NO_FATAL_FAILURE(VerifyTransferCompletionHeldAcrossRequestComplete(
      ZX_ERR_CANCELED, [this](UsbXhci* xhci, uint32_t device_id, uint8_t /*slot*/, uint8_t ep_addr,
                              ScopedControl<CommandDoorbellControl>& doorbell) {
        auto restore_enabled = fit::defer([this] { SetControllerEnabled(true); });
        SetControllerEnabled(false);
        ASSERT_TRUE(xhci->IsControllerHalted());
        auto release_hold = HoldCommands(doorbell);
        EXPECT_OK(xhci->UsbHciCancelAll(device_id, ep_addr));
        EXPECT_FALSE(doorbell->command_queued.signaled());
        EXPECT_TRUE(xhci->GetCommandRing()->TakePendingTRBs().is_empty());
      }));
}

TEST_F(XhciMmioHarness, DrainDeviceTransferRingsHoldsTransferCompletionAcrossRequestComplete) {
  ASSERT_NO_FATAL_FAILURE(VerifyTransferCompletionHeldAcrossRequestComplete(
      ZX_ERR_IO_NOT_PRESENT,
      [this](UsbXhci* /*xhci*/, uint32_t /*device_id*/, uint8_t slot, uint8_t /*ep_addr*/,
             ScopedControl<CommandDoorbellControl>& /*doorbell*/) {
        ASSERT_NO_FATAL_FAILURE(RunDeviceOffline(slot));
      }));
}

}  // namespace

}  // namespace usb_xhci
