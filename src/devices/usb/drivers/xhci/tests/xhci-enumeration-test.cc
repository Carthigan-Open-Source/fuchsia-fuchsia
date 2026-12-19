// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Theory of operation:
// This file contains unit tests for xhci-enumeration.cc.
// In order to test this code, it is necessary to fake out
// everything that it interacts with (most of which is in usb-xhci.cc,
// while some of it is event ring related).
// Due to the use of TRBs to pass asynchronous state around (which are normally
// owned by the event ring), the test harness ends up owning all of the TRBs
// associated with a TRBContext. The test harness is responsible for the creation
// and destruction of TRBs, since there is no actual event ring present (normally these would
// reside inside of a DMA buffer that is shared with hardware.
// In the future -- we may want to remove this tight coupling, but this is difficult
// due to inability to pass un-instantiated templates between different object files in C++.
// This may later be solved by C++ modules, at which point we can have each callback return a
// unique template instantiation instead of passing TRBs around to everything (resulting in
// tight coupling between the event ring, UsbXhci class, the transfer ring, and the enumerator).

#include "src/devices/usb/drivers/xhci/xhci-enumeration.h"

#include <fuchsia/hardware/usb/descriptor/c/banjo.h>
#include <lib/driver/mmio/cpp/mmio-buffer.h>
#include <lib/driver/mmio/testing/cpp/test-helper.h>
#include <lib/fit/defer.h>
#include <lib/fpromise/bridge.h>
#include <lib/fpromise/promise.h>
#include <lib/mmio-ptr/fake.h>
#include <lib/zx/clock.h>
#include <lib/zx/time.h>
#include <zircon/errors.h>
#include <zircon/syscalls.h>
#include <zircon/types.h>

#include <cstdint>
#include <iterator>
#include <memory>
#include <optional>
#include <utility>
#include <variant>

#include <fake-dma-buffer/fake-dma-buffer.h>
#include <fbl/auto_lock.h>
#include <fbl/ref_ptr.h>
#include <gtest/gtest.h>
#include <usb/descriptors.h>

#include "src/devices/usb/drivers/xhci/registers.h"
#include "src/devices/usb/drivers/xhci/tests/test-env.h"
#include "src/devices/usb/drivers/xhci/xhci-context.h"
#include "src/devices/usb/drivers/xhci/xhci-device-state.h"
#include "src/devices/usb/drivers/xhci/xhci-event-ring.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_xhci {

constexpr size_t kMaxSlabs = -1;
constexpr bool kAllocInitial = true;

struct FakeTRB : TRB {
  enum class Op {
    DisableSlot,
    EnableSlot,
    SetMaxPacketSize,
    AddressDevice,
    OnlineDevice,
    ShutdownController,
    SetDeviceInformation,
    Timeout,
  } Op;
  uint32_t slot;
  uint8_t max_packet_size;
  uint16_t port;
  usb_speed_t speed;
  zx_status_t status;
  zx::time deadline;
  std::optional<HubInfo> hub_info;
  bool bsr = false;
  bool existing_context = false;
  static std::unique_ptr<FakeTRB> FromTRB(TRB* trb) {
    return std::unique_ptr<FakeTRB>(static_cast<FakeTRB*>(trb));
  }
};

struct TestState {
  TestState() : trb_context_allocator_(kMaxSlabs, kAllocInitial) {}
  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> pending_operations;
  AllocatorType trb_context_allocator_;
  uint64_t token = 0;
  uint8_t slot = 1;
  usb_speed_t speeds[32] = {};
  bool inspect_nodes_created[32] = {};

  static void DisposeOp(TRBContext& op, zx_status_t status = ZX_ERR_CANCELED) {
    if (op.completer.has_value()) {
      auto completer = std::move(*op.completer);
      op.completer.reset();
      if (completer) {
        completer.complete_error(status);
      }
    }
    if (op.request.has_value() && std::holds_alternative<Request>(*op.request)) {
      auto req = std::move(std::get<Request>(*op.request));
      op.request.reset();
      req.Complete(status, 0);
    }
    if (op.trb != nullptr) {
      FakeTRB::FromTRB(op.trb);
      op.trb = nullptr;
    }
  }

  ~TestState() {
    while (!pending_operations.is_empty()) {
      auto op = pending_operations.pop_front();
      DisposeOp(*op, ZX_ERR_IO_NOT_PRESENT);
    }
  }
};

class EnumerationTests : public ::testing::Test {
 public:
  struct CommandExpectations {
    std::optional<uint8_t> completion_slot_id;
    std::optional<uint8_t> expected_max_packet_size;
    std::optional<uint8_t> expected_slot;
    std::optional<bool> expected_bsr;
    std::optional<bool> expected_existing_context;
  };

  void SetUp() override {
    ASSERT_TRUE(driver_test()
                    .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
                      xhci_config::Config fake_config;
                      fake_config.enable_suspend() = false;
                      args.config(fake_config.ToVmo());
                    })
                    .is_ok());
    ASSERT_OK(driver_test().driver()->TestInit(this));
  }

  void TearDown() override { ASSERT_TRUE(driver_test().StopDriver().is_ok()); }

  fdf_testing::ForegroundDriverTest<EmptyTestConfig>& driver_test() { return driver_test_; }
  TestState& state() { return state_; }

  HubInfo TestHubInfo(uint8_t hub_depth, uint8_t hub_slot, uint8_t hub_port, usb_speed_t speed,
                      bool multi_tt) {
    auto hub_state = fbl::MakeRefCounted<DeviceState>(hub_slot - 1, driver_test().driver());
    {
      fbl::AutoLock _(&hub_state->transaction_lock());
      hub_state->SetDeviceInformation(hub_slot, hub_port, std::nullopt);
    }
    return HubInfo(std::move(hub_state), hub_depth, speed, multi_tt);
  }

  static ::testing::AssertionResult VerifyHubInfo(const std::optional<HubInfo>& hub_info,
                                                  uint8_t hub_depth, uint8_t hub_slot,
                                                  uint8_t hub_port, usb_speed_t speed,
                                                  bool multi_tt) {
    if (!hub_info.has_value()) {
      return ::testing::AssertionFailure() << "Expected hub_info to have a value";
    }
    if (!hub_info->hub_state) {
      return ::testing::AssertionFailure() << "Expected non-null hub_state";
    }
    if (hub_info->hub_depth != hub_depth) {
      return ::testing::AssertionFailure() << "Expected hub_depth=" << static_cast<int>(hub_depth)
                                           << ", got " << static_cast<int>(hub_info->hub_depth);
    }
    if (hub_info->hub_state->GetSlot() != hub_slot) {
      return ::testing::AssertionFailure()
             << "Expected hub_slot=" << static_cast<int>(hub_slot) << ", got "
             << static_cast<int>(hub_info->hub_state->GetSlot());
    }
    if (hub_info->hub_state->GetPort() != hub_port) {
      return ::testing::AssertionFailure()
             << "Expected hub_port=" << static_cast<int>(hub_port) << ", got "
             << static_cast<int>(hub_info->hub_state->GetPort());
    }
    if (hub_info->hub_speed != speed) {
      return ::testing::AssertionFailure() << "Expected hub_speed=" << static_cast<int>(speed)
                                           << ", got " << static_cast<int>(hub_info->hub_speed);
    }
    if (hub_info->multi_tt != multi_tt) {
      return ::testing::AssertionFailure()
             << "Expected multi_tt=" << multi_tt << ", got " << hub_info->multi_tt;
    }
    return ::testing::AssertionSuccess();
  }

  ::testing::AssertionResult DisconnectSlot(uint8_t slot_id) {
    auto dev_state = driver_test_.driver()->GetDeviceState(slot_id - 1);
    if (!dev_state) {
      return ::testing::AssertionFailure()
             << "Expected DeviceState for slot " << static_cast<int>(slot_id);
    }
    fbl::AutoLock _(&dev_state->transaction_lock());
    dev_state->Disconnect();
    return ::testing::AssertionSuccess();
  }

  ::testing::AssertionResult PopPendingOp(decltype(FakeTRB::Op) expected_op,
                                          std::unique_ptr<TRBContext>* out_op,
                                          std::unique_ptr<FakeTRB>* out_trb,
                                          const CommandExpectations& expected = {}) {
    if (state_.pending_operations.is_empty()) {
      return ::testing::AssertionFailure() << "Expected pending operation";
    }
    auto op = state_.pending_operations.pop_front();
    auto dispose_op = fit::defer([&] { TestState::DisposeOp(*op); });
    if (op->trb == nullptr) {
      return ::testing::AssertionFailure() << "Expected non-null TRB on pending command";
    }
    auto trb = FakeTRB::FromTRB(op->trb);
    op->trb = nullptr;
    if (trb->Op != expected_op) {
      return ::testing::AssertionFailure() << "Expected Op " << std::to_underlying(expected_op)
                                           << ", got " << std::to_underlying(trb->Op);
    }
    if (expected.expected_slot.has_value() && trb->slot != *expected.expected_slot) {
      return ::testing::AssertionFailure()
             << "Expected slot " << static_cast<int>(*expected.expected_slot) << ", got "
             << trb->slot;
    }
    if (expected.expected_max_packet_size.has_value() &&
        trb->max_packet_size != *expected.expected_max_packet_size) {
      return ::testing::AssertionFailure()
             << "Expected max_packet_size " << static_cast<int>(*expected.expected_max_packet_size)
             << ", got " << static_cast<int>(trb->max_packet_size);
    }
    if (expected.expected_bsr.has_value() && trb->bsr != *expected.expected_bsr) {
      return ::testing::AssertionFailure()
             << "Expected bsr=" << *expected.expected_bsr << ", got " << trb->bsr;
    }
    if (expected.expected_existing_context.has_value() &&
        trb->existing_context != *expected.expected_existing_context) {
      return ::testing::AssertionFailure()
             << "Expected existing_context=" << *expected.expected_existing_context << ", got "
             << trb->existing_context;
    }
    dispose_op.cancel();
    *out_op = std::move(op);
    *out_trb = std::move(trb);
    return ::testing::AssertionSuccess();
  }

  ::testing::AssertionResult CompletePendingCommand(decltype(FakeTRB::Op) expected_op,
                                                    uint32_t completion_code,
                                                    CommandExpectations expected = {}) {
    std::unique_ptr<TRBContext> op;
    std::unique_ptr<FakeTRB> trb;
    if (::testing::AssertionResult res = PopPendingOp(expected_op, &op, &trb, expected); !res) {
      return res;
    }
    auto* event = reinterpret_cast<CommandCompletionEvent*>(trb.get());
    event->set_CompletionCode(completion_code);
    if (expected.completion_slot_id.has_value()) {
      event->set_SlotID(*expected.completion_slot_id);
    }
    if (!op->completer.has_value()) {
      TestState::DisposeOp(*op);
      return ::testing::AssertionFailure() << "Expected completer on pending command";
    }
    op->completer->complete_ok(trb.get());
    driver_test_.driver()->RunUntilIdle(0);
    return ::testing::AssertionSuccess();
  }

  ::testing::AssertionResult FailPendingCommand(decltype(FakeTRB::Op) expected_op,
                                                zx_status_t error_status,
                                                CommandExpectations expected = {}) {
    std::unique_ptr<TRBContext> op;
    std::unique_ptr<FakeTRB> trb;
    if (::testing::AssertionResult res = PopPendingOp(expected_op, &op, &trb, expected); !res) {
      return res;
    }
    if (!op->completer.has_value()) {
      TestState::DisposeOp(*op);
      return ::testing::AssertionFailure() << "Expected completer on pending command";
    }
    op->completer->complete_error(error_status);
    driver_test_.driver()->RunUntilIdle(0);
    return ::testing::AssertionSuccess();
  }

  ::testing::AssertionResult PopDeviceInformation(uint8_t expected_slot) {
    std::unique_ptr<TRBContext> op;
    std::unique_ptr<FakeTRB> trb;
    return PopPendingOp(FakeTRB::Op::SetDeviceInformation, &op, &trb,
                        {.expected_slot = expected_slot});
  }

  ::testing::AssertionResult CompleteTimeout(std::optional<zx::time> min_deadline = std::nullopt,
                                             std::optional<zx::time> max_deadline = std::nullopt) {
    std::unique_ptr<TRBContext> op;
    std::unique_ptr<FakeTRB> trb;
    if (::testing::AssertionResult res = PopPendingOp(FakeTRB::Op::Timeout, &op, &trb); !res) {
      return res;
    }
    auto dispose_op = fit::defer([&] { TestState::DisposeOp(*op); });
    if (!trb->deadline.get()) {
      return ::testing::AssertionFailure() << "Expected Timeout TRB with non-zero deadline";
    }
    if (min_deadline.has_value() && trb->deadline < *min_deadline) {
      return ::testing::AssertionFailure() << "Expected Timeout deadline >= " << min_deadline->get()
                                           << ", got " << trb->deadline.get();
    }
    if (max_deadline.has_value() && trb->deadline > *max_deadline) {
      return ::testing::AssertionFailure() << "Expected Timeout deadline <= " << max_deadline->get()
                                           << ", got " << trb->deadline.get();
    }
    if (!op->completer.has_value()) {
      return ::testing::AssertionFailure() << "Expected completer on Timeout";
    }
    dispose_op.cancel();
    op->completer->complete_ok(nullptr);
    driver_test_.driver()->RunUntilIdle(0);
    return ::testing::AssertionSuccess();
  }

  ::testing::AssertionResult CompleteDescriptorRead(
      uint16_t expected_length, uint8_t b_max_packet_size0, zx_status_t completion_status = ZX_OK,
      std::optional<size_t> actual_length = std::nullopt,
      uint8_t descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice)) {
    if (state_.pending_operations.is_empty()) {
      return ::testing::AssertionFailure() << "Expected descriptor read operation";
    }
    auto op = state_.pending_operations.pop_front();
    if (!op->request.has_value() || !std::holds_alternative<Request>(*op->request)) {
      TestState::DisposeOp(*op);
      return ::testing::AssertionFailure() << "Expected USB Request in pending operation";
    }
    auto req = std::move(std::get<Request>(*op->request));
    if (req.request()->setup.w_length != expected_length) {
      const uint16_t actual_w_length = req.request()->setup.w_length;
      req.Complete(ZX_ERR_INVALID_ARGS, 0);
      return ::testing::AssertionFailure()
             << "Expected descriptor w_length=" << expected_length << ", got " << actual_w_length;
    }
    if (completion_status != ZX_OK) {
      req.Complete(completion_status, 0);
      driver_test_.driver()->RunUntilIdle(0);
      return ::testing::AssertionSuccess();
    }
    usb_device_descriptor_t* descriptor;
    zx_status_t status = req.Mmap(reinterpret_cast<void**>(&descriptor));
    if (status != ZX_OK) {
      req.Complete(status, 0);
      return ::testing::AssertionFailure() << "Request Mmap failed: " << status;
    }
    descriptor->b_descriptor_type = descriptor_type;
    descriptor->b_max_packet_size0 = b_max_packet_size0;
    req.Complete(ZX_OK, actual_length.value_or(expected_length));
    driver_test_.driver()->RunUntilIdle(0);
    return ::testing::AssertionSuccess();
  }

  using CompletionStatus = std::shared_ptr<std::optional<zx_status_t>>;

  // Schedules EnumerateDevice() and captures its completion status in a
  // ref-counted cell so a task still pending after an early subcase failure
  // cannot write through a dangling stack pointer.
  CompletionStatus ScheduleEnumeration(uint8_t port,
                                       std::optional<HubInfo> hub_info = std::nullopt) {
    auto completion_code = std::make_shared<std::optional<zx_status_t>>();
    auto task = EnumerateDevice(driver_test_.driver(), port, std::move(hub_info))
                    .then([completion_code](fpromise::result<void, zx_status_t>& result) {
                      *completion_code = result.is_ok() ? ZX_OK : result.error();
                      return result;
                    });
    driver_test_.driver()->ScheduleTask(0, std::move(task));
    driver_test_.driver()->RunUntilIdle(0);
    return completion_code;
  }

  ::testing::AssertionResult StartEnumeration(uint8_t port, uint8_t slot_id,
                                              CompletionStatus* out_completion_code) {
    *out_completion_code = ScheduleEnumeration(port);
    if (::testing::AssertionResult res =
            CompletePendingCommand(FakeTRB::Op::EnableSlot, CommandCompletionEvent::Success,
                                   {.completion_slot_id = slot_id});
        !res) {
      return res;
    }
    return PopDeviceInformation(slot_id);
  }

  ::testing::AssertionResult StartEnumerationAndCompleteAddressDevice(
      uint8_t port, uint8_t slot_id, CompletionStatus* out_completion_code) {
    if (::testing::AssertionResult res = StartEnumeration(port, slot_id, out_completion_code);
        !res) {
      return res;
    }
    return CompletePendingCommand(FakeTRB::Op::AddressDevice, CommandCompletionEvent::Success,
                                  {
                                      .expected_slot = slot_id,
                                      .expected_bsr = false,
                                      .expected_existing_context = false,
                                  });
  }

  ::testing::AssertionResult StartRetryEnumeration(uint8_t port, uint8_t initial_slot,
                                                   uint8_t retry_slot,
                                                   CompletionStatus* out_completion_code) {
    if (::testing::AssertionResult res = StartEnumeration(port, initial_slot, out_completion_code);
        !res) {
      return res;
    }
    if (::testing::AssertionResult res = CompletePendingCommand(
            FakeTRB::Op::AddressDevice, CommandCompletionEvent::UsbTransactionError,
            {
                .expected_slot = initial_slot,
                .expected_bsr = false,
                .expected_existing_context = false,
            });
        !res) {
      return res;
    }
    if (::testing::AssertionResult res =
            CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                   {.expected_slot = initial_slot});
        !res) {
      return res;
    }
    if (::testing::AssertionResult res =
            CompletePendingCommand(FakeTRB::Op::EnableSlot, CommandCompletionEvent::Success,
                                   {.completion_slot_id = retry_slot});
        !res) {
      return res;
    }
    if (::testing::AssertionResult res = PopDeviceInformation(retry_slot); !res) {
      return res;
    }
    return CompletePendingCommand(
        FakeTRB::Op::AddressDevice, CommandCompletionEvent::Success,
        {.expected_slot = retry_slot, .expected_bsr = true, .expected_existing_context = false});
  }

  struct SpeedMpsCase {
    usb_speed_t speed;
    uint8_t mps0;
  };

  static constexpr SpeedMpsCase kNonFullSpeedCases[] = {
      {.speed = USB_SPEED_LOW, .mps0 = 8},
      {.speed = USB_SPEED_HIGH, .mps0 = 64},
      {.speed = USB_SPEED_SUPER, .mps0 = 9},
  };

  ::testing::AssertionResult VerifyDeviceOnline(uint8_t slot_id, uint8_t port, usb_speed_t speed,
                                                const CompletionStatus& completion_code) {
    if (!completion_code) {
      return ::testing::AssertionFailure() << "Expected non-null completion_code";
    }
    if (slot_id == 0 || slot_id > std::size(state_.inspect_nodes_created)) {
      return ::testing::AssertionFailure() << "slot_id out of range: " << static_cast<int>(slot_id);
    }
    std::unique_ptr<TRBContext> op;
    std::unique_ptr<FakeTRB> online_trb;
    if (::testing::AssertionResult res =
            PopPendingOp(FakeTRB::Op::OnlineDevice, &op, &online_trb, {.expected_slot = slot_id});
        !res) {
      return res;
    }
    if (online_trb->port != port || online_trb->speed != speed) {
      return ::testing::AssertionFailure()
             << "OnlineDevice mismatch: slot=" << online_trb->slot << " port=" << online_trb->port
             << " speed=" << online_trb->speed;
    }
    driver_test_.driver()->RunUntilIdle(0);
    if (!completion_code->has_value()) {
      return ::testing::AssertionFailure() << "Expected completed enumeration status, got nullopt";
    }
    if (**completion_code != ZX_OK) {
      return ::testing::AssertionFailure() << "Expected ZX_OK, got " << **completion_code;
    }
    if (!state_.inspect_nodes_created[slot_id - 1]) {
      return ::testing::AssertionFailure()
             << "Expected inspect node for slot " << static_cast<int>(slot_id);
    }
    if (!state_.pending_operations.is_empty()) {
      return ::testing::AssertionFailure() << "Expected empty pending_operations";
    }
    return ::testing::AssertionSuccess();
  }

  ::testing::AssertionResult RunBadStateEnableSlot(CompletionStatus* out_completion_code) {
    *out_completion_code = ScheduleEnumeration(/*port=*/5);
    return FailPendingCommand(FakeTRB::Op::EnableSlot, ZX_ERR_BAD_STATE);
  }

 private:
  fdf_testing::ForegroundDriverTest<EmptyTestConfig> driver_test_;
  TestState state_;
};

// EventRing Methods
zx_status_t EventRing::Init(size_t page_size, const zx::bti& bti, fdf::MmioBuffer* buffer,
                            bool is_32bit, uint32_t erst_max, ERSTSZ erst_size, ERDP erdp_reg,
                            IMAN iman_reg, uint8_t cap_length, HCSPARAMS1 hcs_params_1,
                            CommandRing* command_ring, DoorbellOffset doorbell_offset, UsbXhci* hci,
                            HCCPARAMS1 hcc_params_1, uint64_t* dcbaa, uint16_t interrupter,
                            inspect::Node* interrupter_node) {
  hci_ = hci;
  interrupter_ = interrupter;
  return ZX_OK;
}

void EventRing::ScheduleTask(fpromise::promise<void, zx_status_t> promise) {
  SchedulePromiseWithXhciExecutorPolicy(executor_, hci_, std::move(promise));
}

void EventRing::RunUntilIdle() { executor_.run_until_idle(); }

// Interrupter Methods
zx_status_t Interrupter::Init(uint16_t interrupter, size_t page_size, fdf::MmioBuffer* buffer,
                              const RuntimeRegisterOffset& offset, uint32_t erst_max,
                              DoorbellOffset doorbell_offset, UsbXhci* hci, HCCPARAMS1 hcc_params_1,
                              uint64_t* dcbaa) {
  interrupter_ = interrupter;
  hci_ = hci;
  return event_ring_.Init(page_size, hci->bti(), buffer, /*is_32bit=*/false, erst_max, {}, {}, {},
                          /*cap_length=*/0, {}, /*command_ring=*/nullptr, doorbell_offset, hci,
                          hcc_params_1, dcbaa, interrupter, /*interrupter_node=*/nullptr);
}

zx_status_t Interrupter::Start(const RuntimeRegisterOffset& offset,
                               fdf::MmioView interrupter_regs) {
  return ZX_OK;
}

fpromise::promise<void, zx_status_t> Interrupter::Timeout(zx::time deadline) {
  fpromise::bridge<TRB*, zx_status_t> bridge;
  auto& state = hci_->GetTestHarness<EnumerationTests>()->state();
  auto context = state.trb_context_allocator_.New();
  FakeTRB* trb = new FakeTRB();
  trb->Op = FakeTRB::Op::Timeout;
  trb->deadline = deadline;
  context->trb = trb;
  context->completer = std::move(bridge.completer);
  state.pending_operations.push_back(std::move(context));
  return bridge.consumer.promise().discard_value();
}

// UsbXhci Methods
void UsbXhci::SetDeviceInformation(uint8_t slot, uint8_t port, const std::optional<HubInfo>& hub) {
  auto& state = GetTestHarness<EnumerationTests>()->state();
  auto context = state.trb_context_allocator_.New();
  FakeTRB* trb = new FakeTRB();
  trb->Op = FakeTRB::Op::SetDeviceInformation;
  trb->slot = slot;
  trb->port = port;
  trb->hub_info = hub;
  // NOTE: The TRB for the purposes of the test is owned by our test harness.
  // In a real environment, this would be owned by the transfer ring (it would be
  // a TRB that would be inside of a DMA buffer, since it is shared between the
  // device and the CPU)
  context->trb = trb;
  state.pending_operations.push_back(std::move(context));

  // slot must exist in device_state_ so it's reported as connected.
  SetDeviceState(slot - 1, fbl::MakeRefCounted<DeviceState>(slot - 1, this));
}

std::optional<usb_speed_t> UsbXhci::GetDeviceSpeed(uint8_t slot) {
  auto& state = GetTestHarness<EnumerationTests>()->state();
  if (slot == 0 || slot > std::size(state.speeds) ||
      state.speeds[slot - 1] == fdescriptor::UsbSpeed::kUndefined) {
    return std::nullopt;
  }
  auto dev_state = GetDeviceState(slot - 1);
  if (!dev_state) {
    return std::nullopt;
  }
  {
    fbl::AutoLock _(&dev_state->transaction_lock());
    if (dev_state->IsDisconnecting()) {
      return std::nullopt;
    }
  }
  return state.speeds[slot - 1];
}

zx_status_t UsbXhci::DeviceOnline(uint32_t slot, uint16_t port, usb_speed_t speed) {
  auto& state = GetTestHarness<EnumerationTests>()->state();
  auto context = state.trb_context_allocator_.New();
  FakeTRB* trb = new FakeTRB();
  trb->Op = FakeTRB::Op::OnlineDevice;
  trb->slot = slot;
  trb->port = port;
  trb->speed = speed;
  // NOTE: The TRB for the purposes of the test is owned by our test harness.
  // In a real environment, this would be owned by the transfer ring (it would be
  // a TRB that would be inside of a DMA buffer, since it is shared between the
  // device and the CPU)
  context->trb = trb;
  state.pending_operations.push_back(std::move(context));
  return ZX_OK;
}

bool UsbXhci::Running() const { return running_; }

void UsbXhci::Shutdown(zx_status_t status) {
  running_ = false;
  auto& state = GetTestHarness<EnumerationTests>()->state();
  auto context = state.trb_context_allocator_.New();
  FakeTRB* trb = new FakeTRB();
  trb->Op = FakeTRB::Op::ShutdownController;
  trb->status = status;
  // NOTE: The TRB for the purposes of the test is owned by our test harness.
  // In a real environment, this would be owned by the transfer ring (it would be
  // a TRB that would be inside of a DMA buffer, since it is shared between the
  // device and the CPU)
  context->trb = trb;
  state.pending_operations.push_back(std::move(context));
}

TRBPromise UsbXhci::AddressDeviceCommand(uint8_t slot_id, uint8_t port_id,
                                         std::optional<HubInfo> hub_info, bool bsr) {
  fpromise::bridge<TRB*, zx_status_t> bridge;
  auto& state = GetTestHarness<EnumerationTests>()->state();
  auto context = state.trb_context_allocator_.New();
  FakeTRB* trb = new FakeTRB();
  trb->Op = FakeTRB::Op::AddressDevice;
  trb->slot = slot_id;
  trb->port = port_id;
  trb->hub_info = std::move(hub_info);
  trb->bsr = bsr;
  trb->existing_context = false;
  // NOTE: The TRB for the purposes of the test is owned by our test harness.
  // In a real environment, this would be owned by the transfer ring (it would be
  // a TRB that would be inside of a DMA buffer, since it is shared between the
  // device and the CPU)
  context->trb = trb;
  context->completer = std::move(bridge.completer);
  state.pending_operations.push_back(std::move(context));
  return bridge.consumer.promise();
}

TRBPromise UsbXhci::AddressDeviceCommand(uint8_t slot_id, uint8_t port_id) {
  fpromise::bridge<TRB*, zx_status_t> bridge;
  auto& state = GetTestHarness<EnumerationTests>()->state();
  auto context = state.trb_context_allocator_.New();
  FakeTRB* trb = new FakeTRB();
  trb->Op = FakeTRB::Op::AddressDevice;
  trb->slot = slot_id;
  trb->port = port_id;
  trb->bsr = false;
  trb->existing_context = true;
  // NOTE: The TRB for the purposes of the test is owned by our test harness.
  // In a real environment, this would be owned by the transfer ring (it would be
  // a TRB that would be inside of a DMA buffer, since it is shared between the
  // device and the CPU)
  context->trb = trb;
  context->completer = std::move(bridge.completer);
  state.pending_operations.push_back(std::move(context));
  return bridge.consumer.promise();
}

TRBPromise UsbXhci::SetMaxPacketSizeCommand(uint8_t slot_id, uint8_t bMaxPacketSize0) {
  fpromise::bridge<TRB*, zx_status_t> bridge;
  auto& state = GetTestHarness<EnumerationTests>()->state();
  auto context = state.trb_context_allocator_.New();
  FakeTRB* trb = new FakeTRB();
  trb->Op = FakeTRB::Op::SetMaxPacketSize;
  trb->slot = slot_id;
  trb->max_packet_size = bMaxPacketSize0;
  // NOTE: The TRB for the purposes of the test is owned by our test harness.
  // In a real environment, this would be owned by the transfer ring (it would be
  // a TRB that would be inside of a DMA buffer, since it is shared between the
  // device and the CPU)
  context->trb = trb;
  context->completer = std::move(bridge.completer);
  state.pending_operations.push_back(std::move(context));
  return bridge.consumer.promise();
}

TRBPromise UsbXhci::EnableSlotCommand() {
  fpromise::bridge<TRB*, zx_status_t> bridge;
  auto& state = GetTestHarness<EnumerationTests>()->state();
  auto context = state.trb_context_allocator_.New();
  FakeTRB* trb = new FakeTRB();
  trb->Op = FakeTRB::Op::EnableSlot;
  trb->slot = state.slot;
  state.slot++;
  // NOTE: The TRB for the purposes of the test is owned by our test harness.
  // In a real environment, this would be owned by the transfer ring (it would be
  // a TRB that would be inside of a DMA buffer, since it is shared between the
  // device and the CPU)
  context->trb = trb;
  context->completer = std::move(bridge.completer);
  state.pending_operations.push_back(std::move(context));
  return bridge.consumer.promise();
}

fpromise::promise<void, zx_status_t> UsbXhci::DisableSlotCommand(uint32_t slot) {
  fpromise::bridge<TRB*, zx_status_t> bridge;
  auto& state = GetTestHarness<EnumerationTests>()->state();
  auto context = state.trb_context_allocator_.New();
  FakeTRB* trb = new FakeTRB();
  trb->Op = FakeTRB::Op::DisableSlot;
  trb->slot = slot;
  // NOTE: The TRB for the purposes of the test is owned by our test harness.
  // In a real environment, this would be owned by the transfer ring (it would be
  // a TRB that would be inside of a DMA buffer, since it is shared between the
  // device and the CPU)
  context->trb = trb;
  context->completer = std::move(bridge.completer);
  state.pending_operations.push_back(std::move(context));
  return bridge.consumer.promise().discard_value();
}

void UsbXhci::UsbHciRequestQueue(usb_request_t* usb_request,
                                 const usb_request_complete_callback_t* complete_cb) {
  auto& state = GetTestHarness<EnumerationTests>()->state();
  auto context = state.trb_context_allocator_.New();
  context->request = Request(usb_request, *complete_cb, sizeof(usb_request_t));
  context->token = state.token;
  state.pending_operations.push_back(std::move(context));
}

uint64_t UsbXhci::UsbHciGetCurrentFrame() { return 0; }

zx_status_t UsbXhci::UsbHciCancelAll(uint32_t device_id, uint8_t ep_address) {
  return ZX_ERR_NOT_SUPPORTED;
}

// Interrupter takes a View which needs to refer back to a MmioBuffer that
// hasn't gone out of scope, so since there's no other scaffolding here we're
// going to just hold it here.
fdf::MmioBuffer kInterruptorMmio = fdf_testing::CreateMmioBuffer(zx_system_get_page_size());

zx::result<> UsbXhci::Init(std::unique_ptr<dma_buffer::BufferFactory> buffer_factory) {
  buffer_factory_ = std::move(buffer_factory);

  interrupters_ = fbl::MakeArray<Interrupter>(1);
  if (zx_status_t status = interrupters_[0].Init(0, 0, nullptr, {}, 0, {}, this, {}, nullptr);
      status != ZX_OK) {
    return zx::error(status);
  }
  if (zx_status_t status = interrupters_[0].Start(RuntimeRegisterOffset::Get().FromValue(0),
                                                  kInterruptorMmio.View(0));
      status != ZX_OK) {
    return zx::error(status);
  }
  max_slots_ = 32;
  InitDeviceState(fbl::MakeArray<fbl::RefPtr<DeviceState>>(max_slots_));
  return zx::ok();
}

fpromise::promise<OwnedRequest, void> UsbXhci::UsbHciRequestQueue(OwnedRequest usb_request) {
  fpromise::bridge<OwnedRequest, void> bridge;
  usb_request_complete_callback_t completion;
  completion.callback = [](void* ctx, usb_request_t* req) {
    auto completer = static_cast<fpromise::completer<OwnedRequest, void>*>(ctx);
    completer->complete_ok(OwnedRequest(req, sizeof(usb_request_t)));
    delete completer;
  };
  completion.ctx = new fpromise::completer<OwnedRequest, void>(std::move(bridge.completer));
  UsbHciRequestQueue(usb_request.take(), &completion);
  return bridge.consumer.promise().box();
}

fpromise::promise<void, zx_status_t> UsbXhci::Timeout(uint16_t target_interrupter,
                                                      zx::time deadline) {
  return interrupter(target_interrupter).Timeout(deadline);
}

// NOLINTNEXTLINE(readability-make-member-function-const)
void UsbXhci::CreateDeviceInspectNode(uint32_t slot, uint16_t vendor_id, uint16_t product_id) {
  auto& state = GetTestHarness<EnumerationTests>()->state();
  if (slot > 0 && slot <= std::size(state.inspect_nodes_created)) {
    state.inspect_nodes_created[slot - 1] = true;
  }
}

// TransferRing Methods
zx_status_t TransferRing::DeinitIfActive() { return ZX_OK; }

TEST_F(EnumerationTests, EnableSlotCommandPassesThroughFailureCode) {
  constexpr uint8_t kPort = 5;
  auto completion_code = ScheduleEnumeration(kPort);
  ASSERT_TRUE(FailPendingCommand(FakeTRB::Op::EnableSlot, ZX_ERR_UNAVAILABLE));
  ASSERT_EQ(*completion_code, ZX_ERR_UNAVAILABLE);
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, EnableSlotCommandReturnsIOErrorOnFailure) {
  constexpr uint8_t kPort = 5;
  auto completion_code = ScheduleEnumeration(kPort);
  ASSERT_TRUE(
      CompletePendingCommand(FakeTRB::Op::EnableSlot, CommandCompletionEvent::UndefinedError));
  ASSERT_EQ(*completion_code, ZX_ERR_IO);
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, EnableSlotCommandSetsDeviceInformationOnSuccess) {
  constexpr uint8_t kPort = 5;
  constexpr uint8_t kHubDepth = 52;
  constexpr uint8_t kHubSlot = 28;
  constexpr uint8_t kHubPort = 39;
  constexpr usb_speed_t kSpeed = USB_SPEED_HIGH;
  constexpr bool kMultiTT = false;
  auto enumeration_task = EnumerateDevice(
      driver_test().driver(), kPort, TestHubInfo(kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  auto enable_slot_task = state().pending_operations.pop_front();
  auto enum_slot_trb = FakeTRB::FromTRB(enable_slot_task->trb);
  ASSERT_EQ(enum_slot_trb->Op, FakeTRB::Op::EnableSlot);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())->set_SlotID(1);
  enable_slot_task->completer->complete_ok(enum_slot_trb.get());
  driver_test().driver()->ScheduleTask(0, std::move(enumeration_task));
  driver_test().driver()->RunUntilIdle(0);
  auto device_information = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(device_information->Op, FakeTRB::Op::SetDeviceInformation);
  ASSERT_TRUE(
      VerifyHubInfo(device_information->hub_info, kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  ASSERT_EQ(device_information->port, kPort);
  ASSERT_EQ(device_information->slot, 1UL);
  driver_test().driver()->RunUntilIdle(0);
  auto address_device_op = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(address_device_op->Op, FakeTRB::Op::AddressDevice);
}

TEST_F(EnumerationTests, AddressDeviceCommandPassesThroughFailureCode) {
  // EnableSlot
  constexpr uint8_t kPort = 5;
  constexpr uint8_t kHubDepth = 52;
  constexpr uint8_t kHubSlot = 28;
  constexpr uint8_t kHubPort = 39;
  constexpr usb_speed_t kSpeed = USB_SPEED_HIGH;
  constexpr bool kMultiTT = false;
  auto completion_code =
      ScheduleEnumeration(kPort, TestHubInfo(kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  auto enable_slot_task = state().pending_operations.pop_front();
  auto enum_slot_trb = FakeTRB::FromTRB(enable_slot_task->trb);
  ASSERT_EQ(enum_slot_trb->Op, FakeTRB::Op::EnableSlot);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())->set_SlotID(1);
  enable_slot_task->completer->complete_ok(enum_slot_trb.get());
  driver_test().driver()->RunUntilIdle(0);
  auto device_information = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(device_information->Op, FakeTRB::Op::SetDeviceInformation);
  ASSERT_TRUE(
      VerifyHubInfo(device_information->hub_info, kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  ASSERT_EQ(device_information->port, kPort);
  ASSERT_EQ(device_information->slot, 1UL);
  driver_test().driver()->RunUntilIdle(0);

  // AddressDevice
  auto address_device = state().pending_operations.pop_front();
  auto address_device_op = FakeTRB::FromTRB(address_device->trb);
  ASSERT_EQ(address_device_op->Op, FakeTRB::Op::AddressDevice);
  ASSERT_EQ(address_device_op->slot, 1UL);
  ASSERT_EQ(address_device_op->port, kPort);
  ASSERT_TRUE(
      VerifyHubInfo(address_device_op->hub_info, kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  address_device->completer->complete_error(ZX_ERR_IO_OVERRUN);
  driver_test().driver()->RunUntilIdle(0);
  auto disable_trb = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(disable_trb->Op, FakeTRB::Op::DisableSlot);
  ASSERT_EQ(disable_trb->slot, 1UL);
  ASSERT_EQ(*completion_code, ZX_ERR_IO_OVERRUN);
}

TEST_F(EnumerationTests, AddressDeviceCommandReturnsErrorOnFailure) {
  // EnableSlot
  constexpr uint8_t kPort = 5;
  constexpr uint8_t kHubDepth = 52;
  constexpr uint8_t kHubSlot = 28;
  constexpr uint8_t kHubPort = 39;
  constexpr usb_speed_t kSpeed = USB_SPEED_HIGH;
  constexpr bool kMultiTT = false;
  auto completion_code =
      ScheduleEnumeration(kPort, TestHubInfo(kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  auto enable_slot_task = state().pending_operations.pop_front();
  auto enum_slot_trb = FakeTRB::FromTRB(enable_slot_task->trb);
  ASSERT_EQ(enum_slot_trb->Op, FakeTRB::Op::EnableSlot);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())->set_SlotID(1);
  enable_slot_task->completer->complete_ok(enum_slot_trb.get());
  driver_test().driver()->RunUntilIdle(0);
  auto device_information = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(device_information->Op, FakeTRB::Op::SetDeviceInformation);
  ASSERT_TRUE(
      VerifyHubInfo(device_information->hub_info, kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  ASSERT_EQ(device_information->port, kPort);
  ASSERT_EQ(device_information->slot, 1UL);
  driver_test().driver()->RunUntilIdle(0);

  // AddressDevice
  auto address_device = state().pending_operations.pop_front();
  auto address_device_op = FakeTRB::FromTRB(address_device->trb);
  ASSERT_EQ(address_device_op->Op, FakeTRB::Op::AddressDevice);
  ASSERT_EQ(address_device_op->slot, 1UL);
  ASSERT_EQ(address_device_op->port, kPort);
  ASSERT_TRUE(
      VerifyHubInfo(address_device_op->hub_info, kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  reinterpret_cast<CommandCompletionEvent*>(address_device_op.get())
      ->set_CompletionCode(CommandCompletionEvent::Stopped);
  address_device->completer->complete_ok(address_device_op.get());
  driver_test().driver()->RunUntilIdle(0);
  auto disable_trb = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(disable_trb->Op, FakeTRB::Op::DisableSlot);
  ASSERT_EQ(disable_trb->slot, 1UL);
  ASSERT_EQ(*completion_code, ZX_ERR_IO);
}

TEST_F(EnumerationTests, AddressDeviceCommandShouldOnlineDeviceUponCompletion) {
  // EnableSlot
  constexpr uint8_t kPort = 5;
  constexpr uint8_t kHubDepth = 52;
  constexpr uint8_t kHubSlot = 28;
  constexpr uint8_t kHubPort = 39;
  constexpr usb_speed_t kSpeed = USB_SPEED_HIGH;
  constexpr bool kMultiTT = false;
  state().speeds[0] = kSpeed;
  auto completion_code =
      ScheduleEnumeration(kPort, TestHubInfo(kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  auto enable_slot_task = state().pending_operations.pop_front();
  auto enum_slot_trb = FakeTRB::FromTRB(enable_slot_task->trb);
  ASSERT_EQ(enum_slot_trb->Op, FakeTRB::Op::EnableSlot);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())->set_SlotID(1);
  enable_slot_task->completer->complete_ok(enum_slot_trb.get());
  driver_test().driver()->RunUntilIdle(0);
  auto device_information = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(device_information->Op, FakeTRB::Op::SetDeviceInformation);
  ASSERT_TRUE(
      VerifyHubInfo(device_information->hub_info, kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  ASSERT_EQ(device_information->port, kPort);
  ASSERT_EQ(device_information->slot, 1UL);

  // AddressDevice
  auto address_device = state().pending_operations.pop_front();
  auto address_device_op = FakeTRB::FromTRB(address_device->trb);
  ASSERT_EQ(address_device_op->Op, FakeTRB::Op::AddressDevice);
  ASSERT_EQ(address_device_op->slot, 1UL);
  ASSERT_EQ(address_device_op->port, kPort);
  ASSERT_TRUE(
      VerifyHubInfo(address_device_op->hub_info, kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  reinterpret_cast<CommandCompletionEvent*>(address_device_op.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  address_device->completer->complete_ok(address_device_op.get());
  driver_test().driver()->RunUntilIdle(0);
  // Timeout
  auto timeout = state().pending_operations.pop_front();
  ASSERT_TRUE(FakeTRB::FromTRB(timeout->trb)->deadline.get());
  timeout->completer->complete_ok(address_device_op.get());
  driver_test().driver()->RunUntilIdle(0);
  // GetMaxPacketSize
  auto get_max_packet_size = state().pending_operations.pop_front();
  auto get_max_packet_size_request = std::move(std::get<Request>(*get_max_packet_size->request));
  ASSERT_EQ(get_max_packet_size_request.request()->header.device_id, 0UL);
  ASSERT_EQ(get_max_packet_size_request.request()->header.ep_address, 0UL);
  ASSERT_EQ(get_max_packet_size_request.request()->header.length, 8UL);
  ASSERT_EQ(get_max_packet_size_request.request()->setup.bm_request_type, kStandardDeviceIn);
  ASSERT_EQ(get_max_packet_size_request.request()->setup.w_value,
            usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice));
  ASSERT_EQ(get_max_packet_size_request.request()->setup.w_index, 0UL);
  ASSERT_EQ(get_max_packet_size_request.request()->setup.b_request,
            fdescriptor::StandardRequest::kGetDescriptor);
  ASSERT_EQ(get_max_packet_size_request.request()->setup.w_length, 8UL);
  ASSERT_TRUE(get_max_packet_size_request.request()->direct);
  usb_device_descriptor_t* descriptor;
  ASSERT_OK(get_max_packet_size_request.Mmap(reinterpret_cast<void**>(&descriptor)));
  descriptor->b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice);
  descriptor->b_max_packet_size0 = 42;
  get_max_packet_size_request.Complete(ZX_OK, 8);
  driver_test().driver()->RunUntilIdle(0);

  // GetDeviceDescriptor
  auto get_descriptor = state().pending_operations.pop_front();
  auto get_descriptor_request = std::move(std::get<Request>(*get_descriptor->request));
  ASSERT_EQ(get_descriptor_request.request()->header.device_id, 0UL);
  ASSERT_EQ(get_descriptor_request.request()->header.ep_address, 0UL);
  ASSERT_EQ(get_descriptor_request.request()->header.length, sizeof(usb_device_descriptor_t));
  ASSERT_EQ(get_descriptor_request.request()->setup.bm_request_type, kStandardDeviceIn);
  ASSERT_EQ(get_descriptor_request.request()->setup.w_value,
            usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice));
  ASSERT_EQ(get_descriptor_request.request()->setup.w_index, 0UL);
  ASSERT_EQ(get_descriptor_request.request()->setup.b_request,
            fdescriptor::StandardRequest::kGetDescriptor);
  ASSERT_EQ(get_descriptor_request.request()->setup.w_length, sizeof(usb_device_descriptor_t));
  ASSERT_TRUE(get_descriptor_request.request()->direct);
  ASSERT_OK(get_descriptor_request.Mmap(reinterpret_cast<void**>(&descriptor)));
  descriptor->b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice);
  descriptor->b_device_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVendor);
  get_descriptor_request.Complete(ZX_OK, sizeof(usb_device_descriptor_t));
  driver_test().driver()->RunUntilIdle(0);

  // Online Device
  auto online_trb = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(online_trb->Op, FakeTRB::Op::OnlineDevice);
  ASSERT_EQ(online_trb->slot, 1UL);
  ASSERT_EQ(online_trb->port, kPort);
  ASSERT_EQ(online_trb->speed, USB_SPEED_HIGH);
  driver_test().driver()->RunUntilIdle(0UL);
  ASSERT_EQ(*completion_code, ZX_OK);
  ASSERT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, AddressDeviceCommandShouldOnlineDeviceAfterSuccessfulRetry) {
  // EnableSlot
  constexpr uint8_t kPort = 5;
  constexpr uint8_t kHubDepth = 52;
  constexpr uint8_t kHubSlot = 28;
  constexpr uint8_t kHubPort = 39;
  constexpr usb_speed_t kSpeed = USB_SPEED_FULL;
  constexpr bool kMultiTT = false;
  state().speeds[0] = kSpeed;
  state().speeds[1] = kSpeed;
  auto completion_code =
      ScheduleEnumeration(kPort, TestHubInfo(kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  auto enable_slot_task = state().pending_operations.pop_front();
  auto enum_slot_trb = FakeTRB::FromTRB(enable_slot_task->trb);
  ASSERT_EQ(enum_slot_trb->Op, FakeTRB::Op::EnableSlot);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())->set_SlotID(1);
  enable_slot_task->completer->complete_ok(enum_slot_trb.get());
  driver_test().driver()->RunUntilIdle(0);
  auto device_information = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(device_information->Op, FakeTRB::Op::SetDeviceInformation);
  ASSERT_TRUE(
      VerifyHubInfo(device_information->hub_info, kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  ASSERT_EQ(device_information->port, kPort);
  ASSERT_EQ(device_information->slot, 1UL);

  // AddressDevice
  auto address_device = state().pending_operations.pop_front();
  auto address_device_op = FakeTRB::FromTRB(address_device->trb);
  ASSERT_EQ(address_device_op->Op, FakeTRB::Op::AddressDevice);
  ASSERT_EQ(address_device_op->slot, 1UL);
  ASSERT_EQ(address_device_op->port, kPort);
  ASSERT_TRUE(
      VerifyHubInfo(address_device_op->hub_info, kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  reinterpret_cast<CommandCompletionEvent*>(address_device_op.get())
      ->set_CompletionCode(CommandCompletionEvent::UsbTransactionError);
  address_device->completer->complete_ok(address_device_op.get());
  driver_test().driver()->RunUntilIdle(0UL);

  // DisableSlot
  auto disable_op = state().pending_operations.pop_front();
  auto disable_trb = FakeTRB::FromTRB(disable_op->trb);
  ASSERT_EQ(disable_trb->Op, FakeTRB::Op::DisableSlot);
  ASSERT_EQ(disable_trb->slot, 1UL);
  reinterpret_cast<CommandCompletionEvent*>(disable_trb.get())
      ->set_CompletionCode(CommandCompletionEvent::UsbTransactionError);
  disable_op->completer->complete_ok(disable_trb.get());
  driver_test().driver()->RunUntilIdle(0);

  // EnableSlot
  enable_slot_task = state().pending_operations.pop_front();
  enum_slot_trb = FakeTRB::FromTRB(enable_slot_task->trb);
  ASSERT_EQ(enum_slot_trb->Op, FakeTRB::Op::EnableSlot);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())->set_SlotID(2);
  enable_slot_task->completer->complete_ok(enum_slot_trb.get());
  driver_test().driver()->RunUntilIdle(0);

  // Set device information
  device_information = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(device_information->Op, FakeTRB::Op::SetDeviceInformation);
  ASSERT_TRUE(
      VerifyHubInfo(device_information->hub_info, kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  ASSERT_EQ(device_information->port, kPort);
  ASSERT_EQ(device_information->slot, 2UL);
  driver_test().driver()->RunUntilIdle(0);

  // AddressDevice with BSR = 1
  address_device = state().pending_operations.pop_front();
  address_device_op = FakeTRB::FromTRB(address_device->trb);
  ASSERT_EQ(address_device_op->Op, FakeTRB::Op::AddressDevice);
  ASSERT_TRUE(address_device_op->bsr);
  ASSERT_EQ(address_device_op->slot, 2UL);
  ASSERT_EQ(address_device_op->port, kPort);
  ASSERT_TRUE(
      VerifyHubInfo(address_device_op->hub_info, kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));
  reinterpret_cast<CommandCompletionEvent*>(address_device_op.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  address_device->completer->complete_ok(address_device_op.get());
  driver_test().driver()->RunUntilIdle(0);

  // GetMaxPacketSize
  auto get_max_packet_size = state().pending_operations.pop_front();
  auto get_max_packet_size_request = std::move(std::get<Request>(*get_max_packet_size->request));
  ASSERT_EQ(get_max_packet_size_request.request()->header.device_id, 1UL);
  ASSERT_EQ(get_max_packet_size_request.request()->header.ep_address, 0UL);
  ASSERT_EQ(get_max_packet_size_request.request()->header.length, 8UL);
  ASSERT_EQ(get_max_packet_size_request.request()->setup.bm_request_type, kStandardDeviceIn);
  ASSERT_EQ(get_max_packet_size_request.request()->setup.w_value,
            usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice));
  ASSERT_EQ(get_max_packet_size_request.request()->setup.w_index, 0UL);
  ASSERT_EQ(get_max_packet_size_request.request()->setup.b_request,
            fdescriptor::StandardRequest::kGetDescriptor);
  ASSERT_EQ(get_max_packet_size_request.request()->setup.w_length, 8UL);
  ASSERT_TRUE(get_max_packet_size_request.request()->direct);
  usb_device_descriptor_t* descriptor;
  ASSERT_OK(get_max_packet_size_request.Mmap(reinterpret_cast<void**>(&descriptor)));
  descriptor->b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice);
  descriptor->b_max_packet_size0 = 16;
  get_max_packet_size_request.Complete(ZX_OK, 8);
  driver_test().driver()->RunUntilIdle(0);

  // SetMaxPacketSize
  auto set_max_packet_size = state().pending_operations.pop_front();
  auto set_max_packet_size_trb = FakeTRB::FromTRB(set_max_packet_size->trb);
  ASSERT_EQ(set_max_packet_size_trb->Op, FakeTRB::Op::SetMaxPacketSize);
  ASSERT_EQ(set_max_packet_size_trb->slot, 2UL);
  ASSERT_EQ(set_max_packet_size_trb->max_packet_size, 16UL);
  reinterpret_cast<CommandCompletionEvent*>(set_max_packet_size_trb.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  set_max_packet_size->completer->complete_ok(set_max_packet_size_trb.get());
  driver_test().driver()->RunUntilIdle(0);

  // AddressDevice with BSR = 0
  address_device = state().pending_operations.pop_front();
  address_device_op = FakeTRB::FromTRB(address_device->trb);
  ASSERT_EQ(address_device_op->Op, FakeTRB::Op::AddressDevice);
  ASSERT_FALSE(address_device_op->bsr);
  ASSERT_EQ(address_device_op->slot, 2UL);
  reinterpret_cast<CommandCompletionEvent*>(address_device_op.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  address_device->completer->complete_ok(address_device_op.get());
  driver_test().driver()->RunUntilIdle(0);

  // Timeout
  auto timeout = state().pending_operations.pop_front();
  ASSERT_TRUE(FakeTRB::FromTRB(timeout->trb)->deadline.get());
  timeout->completer->complete_ok(address_device_op.get());
  driver_test().driver()->RunUntilIdle(0);

  // GetMaxPacketSize
  get_max_packet_size = state().pending_operations.pop_front();
  get_max_packet_size_request = std::move(std::get<Request>(*get_max_packet_size->request));
  ASSERT_EQ(get_max_packet_size_request.request()->header.device_id, 1UL);
  ASSERT_EQ(get_max_packet_size_request.request()->header.ep_address, 0UL);
  ASSERT_EQ(get_max_packet_size_request.request()->header.length, 8UL);
  ASSERT_EQ(get_max_packet_size_request.request()->setup.bm_request_type, kStandardDeviceIn);
  ASSERT_EQ(get_max_packet_size_request.request()->setup.w_value,
            usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice));
  ASSERT_EQ(get_max_packet_size_request.request()->setup.w_index, 0UL);
  ASSERT_EQ(get_max_packet_size_request.request()->setup.b_request,
            fdescriptor::StandardRequest::kGetDescriptor);
  ASSERT_EQ(get_max_packet_size_request.request()->setup.w_length, 8UL);
  ASSERT_TRUE(get_max_packet_size_request.request()->direct);
  ASSERT_OK(get_max_packet_size_request.Mmap(reinterpret_cast<void**>(&descriptor)));
  descriptor->b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice);
  descriptor->b_max_packet_size0 = 32;
  get_max_packet_size_request.Complete(ZX_OK, 8);
  driver_test().driver()->RunUntilIdle(0);

  // SetMaxPacketSize (full-speed device requires setting this again)
  set_max_packet_size = state().pending_operations.pop_front();
  set_max_packet_size_trb = FakeTRB::FromTRB(set_max_packet_size->trb);
  ASSERT_EQ(set_max_packet_size_trb->Op, FakeTRB::Op::SetMaxPacketSize);
  ASSERT_EQ(set_max_packet_size_trb->slot, 2UL);
  ASSERT_EQ(set_max_packet_size_trb->max_packet_size, 32UL);
  reinterpret_cast<CommandCompletionEvent*>(set_max_packet_size_trb.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  set_max_packet_size->completer->complete_ok(set_max_packet_size_trb.get());
  driver_test().driver()->RunUntilIdle(0);

  // GetDeviceDescriptor
  auto get_descriptor = state().pending_operations.pop_front();
  auto get_descriptor_request = std::move(std::get<Request>(*get_descriptor->request));
  ASSERT_EQ(get_descriptor_request.request()->header.device_id, 1UL);
  ASSERT_EQ(get_descriptor_request.request()->header.ep_address, 0UL);
  ASSERT_EQ(get_descriptor_request.request()->header.length, sizeof(usb_device_descriptor_t));
  ASSERT_EQ(get_descriptor_request.request()->setup.bm_request_type, kStandardDeviceIn);
  ASSERT_EQ(get_descriptor_request.request()->setup.w_value,
            usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice));
  ASSERT_EQ(get_descriptor_request.request()->setup.w_index, 0UL);
  ASSERT_EQ(get_descriptor_request.request()->setup.b_request,
            fdescriptor::StandardRequest::kGetDescriptor);
  ASSERT_EQ(get_descriptor_request.request()->setup.w_length, sizeof(usb_device_descriptor_t));
  ASSERT_TRUE(get_descriptor_request.request()->direct);
  ASSERT_OK(get_descriptor_request.Mmap(reinterpret_cast<void**>(&descriptor)));
  descriptor->b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice);
  descriptor->b_device_class = fidl::ToUnderlying(fdescriptor::UsbClass::kUndefined);
  get_descriptor_request.Complete(ZX_OK, sizeof(usb_device_descriptor_t));
  driver_test().driver()->RunUntilIdle(0);

  // Online Device
  auto online_trb = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(online_trb->Op, FakeTRB::Op::OnlineDevice);
  ASSERT_EQ(online_trb->slot, 2UL);
  ASSERT_EQ(online_trb->port, 5UL);
  ASSERT_EQ(online_trb->speed, USB_SPEED_FULL);
  driver_test().driver()->RunUntilIdle(0);
  ASSERT_EQ(*completion_code, ZX_OK);
  ASSERT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, DisableSlotAfterFailedRetry) {
  constexpr uint8_t kHubDepth = 52;
  constexpr uint8_t kHubSlot = 28;
  constexpr uint8_t kHubPort = 39;
  constexpr usb_speed_t kSpeed = USB_SPEED_FULL;
  constexpr bool kMultiTT = false;
  state().speeds[0] = kSpeed;
  state().speeds[1] = kSpeed;
  auto completion_code =
      ScheduleEnumeration(5, TestHubInfo(kHubDepth, kHubSlot, kHubPort, kSpeed, kMultiTT));

  // Enable slot.
  auto enable_slot_task = state().pending_operations.pop_front();
  auto enum_slot_trb = FakeTRB::FromTRB(enable_slot_task->trb);
  ASSERT_EQ(enum_slot_trb->Op, FakeTRB::Op::EnableSlot);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())->set_SlotID(1);
  enable_slot_task->completer->complete_ok(enum_slot_trb.get());
  driver_test().driver()->RunUntilIdle(0);

  auto device_information = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(device_information->Op, FakeTRB::Op::SetDeviceInformation);
  ASSERT_EQ(device_information->slot, 1UL);

  // AddressDevice. Return USB Transaction Error to force a retry.
  auto address_device = state().pending_operations.pop_front();
  auto address_device_op = FakeTRB::FromTRB(address_device->trb);
  ASSERT_EQ(address_device_op->Op, FakeTRB::Op::AddressDevice);
  reinterpret_cast<CommandCompletionEvent*>(address_device_op.get())
      ->set_CompletionCode(CommandCompletionEvent::UsbTransactionError);
  address_device->completer->complete_ok(address_device_op.get());
  driver_test().driver()->RunUntilIdle(0);

  // DisableSlot
  auto disable_op = state().pending_operations.pop_front();
  auto disable_trb = FakeTRB::FromTRB(disable_op->trb);
  ASSERT_EQ(disable_trb->Op, FakeTRB::Op::DisableSlot);
  ASSERT_EQ(disable_trb->slot, 1UL);
  reinterpret_cast<CommandCompletionEvent*>(disable_trb.get())
      ->set_CompletionCode(CommandCompletionEvent::UsbTransactionError);
  disable_op->completer->complete_ok(disable_trb.get());
  driver_test().driver()->RunUntilIdle(0);

  // EnableSlot
  enable_slot_task = state().pending_operations.pop_front();
  enum_slot_trb = FakeTRB::FromTRB(enable_slot_task->trb);
  ASSERT_EQ(enum_slot_trb->Op, FakeTRB::Op::EnableSlot);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())
      ->set_CompletionCode(CommandCompletionEvent::Success);
  reinterpret_cast<CommandCompletionEvent*>(enum_slot_trb.get())->set_SlotID(2);
  enable_slot_task->completer->complete_ok(enum_slot_trb.get());
  driver_test().driver()->RunUntilIdle(0);

  // Set device information
  device_information = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(device_information->slot, 2UL);
  driver_test().driver()->RunUntilIdle(0);

  // AddressDevice. Return a failure to trigger DisableSlot.
  address_device = state().pending_operations.pop_front();
  address_device_op = FakeTRB::FromTRB(address_device->trb);
  reinterpret_cast<CommandCompletionEvent*>(address_device_op.get())
      ->set_CompletionCode(CommandCompletionEvent::CommandAborted);
  address_device->completer->complete_ok(address_device_op.get());
  driver_test().driver()->RunUntilIdle(0);

  // DisableSlot
  disable_trb = FakeTRB::FromTRB(state().pending_operations.pop_front()->trb);
  ASSERT_EQ(disable_trb->Op, FakeTRB::Op::DisableSlot);
  ASSERT_EQ(disable_trb->slot, 2UL);
  EXPECT_EQ(*completion_code, ZX_ERR_IO);
}

namespace {

TEST_F(EnumerationTests, EnumerateFullSpeedFailsAndDisablesSlotWhenSetMaxPacketSizeFails) {
  state().speeds[0] = USB_SPEED_FULL;
  CompletionStatus completion_code;
  ASSERT_TRUE(
      StartEnumerationAndCompleteAddressDevice(/*port=*/5, /*slot_id=*/1, &completion_code));
  ASSERT_TRUE(CompleteTimeout());
  ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, /*b_max_packet_size0=*/32));

  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::SetMaxPacketSize,
                                     CommandCompletionEvent::ParameterError,
                                     {.expected_max_packet_size = 32, .expected_slot = 1}));

  EXPECT_EQ(*completion_code, ZX_ERR_IO);
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                     {.expected_slot = 1}));
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, EnumerateFullSpeedRejectsInvalidMaxPacketSize0) {
  uint8_t next_slot = 1;
  constexpr uint8_t kBadMps[] = {0, 9, 42};
  for (uint8_t bad_mps : kBadMps) {
    SCOPED_TRACE(static_cast<int>(bad_mps));
    const uint8_t slot_id = next_slot++;
    state().speeds[slot_id - 1] = USB_SPEED_FULL;
    CompletionStatus completion_code;
    ASSERT_TRUE(StartEnumerationAndCompleteAddressDevice(/*port=*/5, slot_id, &completion_code));
    ASSERT_TRUE(CompleteTimeout());
    ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, bad_mps));

    EXPECT_EQ(*completion_code, ZX_ERR_IO);
    ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                       {.expected_slot = slot_id}));
    ASSERT_TRUE(state().pending_operations.is_empty());
  }
}

TEST_F(EnumerationTests, EnumerateReturnsIoNotPresentWhenDisconnectedBeforeTimeout) {
  state().speeds[0] = USB_SPEED_FULL;
  CompletionStatus completion_code;
  ASSERT_TRUE(StartEnumeration(/*port=*/5, /*slot_id=*/1, &completion_code));
  ASSERT_TRUE(DisconnectSlot(/*slot_id=*/1));
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::AddressDevice, CommandCompletionEvent::Success,
                                     {.expected_slot = 1}));
  EXPECT_EQ(*completion_code, ZX_ERR_IO_NOT_PRESENT);
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                     {.expected_slot = 1}));
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, EnumerateReturnsIoNotPresentWhenDisconnectedBeforeDeviceOnline) {
  state().speeds[0] = USB_SPEED_FULL;
  CompletionStatus completion_code;
  ASSERT_TRUE(
      StartEnumerationAndCompleteAddressDevice(/*port=*/5, /*slot_id=*/1, &completion_code));
  ASSERT_TRUE(CompleteTimeout());
  ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, /*b_max_packet_size0=*/64));
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::SetMaxPacketSize, CommandCompletionEvent::Success,
                                     {.expected_max_packet_size = 64, .expected_slot = 1}));
  ASSERT_TRUE(DisconnectSlot(/*slot_id=*/1));
  ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/sizeof(usb_device_descriptor_t),
                                     /*b_max_packet_size0=*/64));
  EXPECT_EQ(*completion_code, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_FALSE(state().inspect_nodes_created[0]);
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                     {.expected_slot = 1}));
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, RetryReturnsIoNotPresentWhenDisconnectedBeforeSpeedCheck) {
  state().speeds[0] = USB_SPEED_FULL;
  state().speeds[1] = USB_SPEED_FULL;
  CompletionStatus completion_code;
  ASSERT_TRUE(
      StartRetryEnumeration(/*port=*/5, /*initial_slot=*/1, /*retry_slot=*/2, &completion_code));

  // Simulate disconnect before UpdateMaxPacketSize() checks GetDeviceSpeed().
  ASSERT_TRUE(DisconnectSlot(/*slot_id=*/2));
  ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, /*b_max_packet_size0=*/64));

  EXPECT_EQ(*completion_code, ZX_ERR_IO_NOT_PRESENT);
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                     {.expected_slot = 2}));
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, RetryFullSpeedFailsAndDisablesSlotWhenSetMaxPacketSizeFails) {
  state().speeds[0] = USB_SPEED_FULL;
  state().speeds[1] = USB_SPEED_FULL;
  CompletionStatus completion_code;
  ASSERT_TRUE(
      StartRetryEnumeration(/*port=*/5, /*initial_slot=*/1, /*retry_slot=*/2, &completion_code));
  ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, /*b_max_packet_size0=*/64));

  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::SetMaxPacketSize,
                                     CommandCompletionEvent::ParameterError,
                                     {.expected_max_packet_size = 64, .expected_slot = 2}));

  EXPECT_EQ(*completion_code, ZX_ERR_IO);
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                     {.expected_slot = 2}));
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, RetryNonFullSpeedSkipsSetMaxPacketSizeCommand) {
  uint8_t next_slot = 1;
  for (const auto& [speed, mps0] : kNonFullSpeedCases) {
    SCOPED_TRACE(speed);
    const uint8_t initial_slot = next_slot++;
    const uint8_t retry_slot = next_slot++;
    state().speeds[initial_slot - 1] = speed;
    state().speeds[retry_slot - 1] = speed;

    CompletionStatus completion_code;
    ASSERT_TRUE(StartRetryEnumeration(/*port=*/5, initial_slot, retry_slot, &completion_code));
    ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, mps0));

    // Low-Speed (fixed 8 bytes), High-Speed (fixed 64 bytes), and SuperSpeed
    // (exponent bMaxPacketSize0=9 for 512 bytes) skip SetMaxPacketSizeCommand
    // and proceed straight to BSR=0 on the existing context.
    ASSERT_TRUE(CompletePendingCommand(
        FakeTRB::Op::AddressDevice, CommandCompletionEvent::Success,
        {.expected_slot = retry_slot, .expected_bsr = false, .expected_existing_context = true}));
    if (speed != USB_SPEED_SUPER) {
      ASSERT_TRUE(CompleteTimeout());
    }
    ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, mps0));
    ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/sizeof(usb_device_descriptor_t), mps0));
    ASSERT_TRUE(VerifyDeviceOnline(retry_slot, /*port=*/5, speed, completion_code));
  }
}

TEST_F(EnumerationTests, EnumerateNonFullSpeedSkipsSetMaxPacketSizeCommand) {
  uint8_t slot = 1;
  for (const auto& [speed, mps0] : kNonFullSpeedCases) {
    SCOPED_TRACE(speed);
    const uint8_t slot_id = slot++;
    state().speeds[slot_id - 1] = speed;

    CompletionStatus completion_code;
    ASSERT_TRUE(StartEnumerationAndCompleteAddressDevice(/*port=*/5, slot_id, &completion_code));
    if (speed != USB_SPEED_SUPER) {
      ASSERT_TRUE(CompleteTimeout());
    }
    ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, mps0));

    // Non-Full-Speed slots skip Evaluate Context and read the full descriptor.
    ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/sizeof(usb_device_descriptor_t), mps0));
    ASSERT_TRUE(VerifyDeviceOnline(slot_id, /*port=*/5, speed, completion_code));
  }
}

TEST_F(EnumerationTests, EnumerateFullSpeedPropagatesRejectedSetMaxPacketSizePromise) {
  state().speeds[0] = USB_SPEED_FULL;
  CompletionStatus completion_code;
  ASSERT_TRUE(
      StartEnumerationAndCompleteAddressDevice(/*port=*/5, /*slot_id=*/1, &completion_code));
  ASSERT_TRUE(CompleteTimeout());
  ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, /*b_max_packet_size0=*/32));
  ASSERT_TRUE(FailPendingCommand(FakeTRB::Op::SetMaxPacketSize, ZX_ERR_IO_NOT_PRESENT,
                                 {.expected_max_packet_size = 32, .expected_slot = 1}));

  EXPECT_EQ(*completion_code, ZX_ERR_IO_NOT_PRESENT);
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                     {.expected_slot = 1}));
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests,
       EnumerateReturnsIoNotPresentWhenDisconnectedBeforeUpdateMaxPacketSizeCheck) {
  state().speeds[0] = USB_SPEED_FULL;
  CompletionStatus completion_code;
  ASSERT_TRUE(
      StartEnumerationAndCompleteAddressDevice(/*port=*/5, /*slot_id=*/1, &completion_code));
  ASSERT_TRUE(CompleteTimeout());

  ASSERT_TRUE(DisconnectSlot(/*slot_id=*/1));
  ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, /*b_max_packet_size0=*/64));

  EXPECT_EQ(*completion_code, ZX_ERR_IO_NOT_PRESENT);
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                     {.expected_slot = 1}));
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, RetryFullSpeedRejectsInvalidMaxPacketSize0) {
  uint8_t next_slot = 1;
  constexpr uint8_t kBadMps[] = {0, 9, 42};
  for (uint8_t bad_mps : kBadMps) {
    SCOPED_TRACE(static_cast<int>(bad_mps));
    const uint8_t initial_slot = next_slot++;
    const uint8_t retry_slot = next_slot++;
    state().speeds[initial_slot - 1] = USB_SPEED_FULL;
    state().speeds[retry_slot - 1] = USB_SPEED_FULL;

    CompletionStatus completion_code;
    ASSERT_TRUE(StartRetryEnumeration(/*port=*/5, initial_slot, retry_slot, &completion_code));
    ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, bad_mps));

    EXPECT_EQ(*completion_code, ZX_ERR_IO);
    ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                       {.expected_slot = retry_slot}));
    ASSERT_TRUE(state().pending_operations.is_empty());
  }
}

TEST_F(EnumerationTests, EnumerateFullSpeedUpdatesMaxPacketSizeAndOnlinesDevice) {
  state().speeds[0] = USB_SPEED_FULL;
  CompletionStatus completion_code;
  ASSERT_TRUE(StartEnumeration(/*port=*/5, /*slot_id=*/1, &completion_code));
  const zx::time before_timeout = zx::clock::get_monotonic();
  ASSERT_TRUE(CompletePendingCommand(
      FakeTRB::Op::AddressDevice, CommandCompletionEvent::Success,
      {.expected_slot = 1, .expected_bsr = false, .expected_existing_context = false}));
  const zx::time after_timeout = zx::clock::get_monotonic();
  ASSERT_TRUE(CompleteTimeout(before_timeout + zx::msec(10), after_timeout + zx::msec(10)));
  ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, /*b_max_packet_size0=*/32));
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::SetMaxPacketSize, CommandCompletionEvent::Success,
                                     {.expected_max_packet_size = 32, .expected_slot = 1}));
  ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/sizeof(usb_device_descriptor_t),
                                     /*b_max_packet_size0=*/32));
  ASSERT_TRUE(VerifyDeviceOnline(/*slot_id=*/1, /*port=*/5, USB_SPEED_FULL, completion_code));
}

TEST_F(EnumerationTests, EnumerateReturnsIoNotPresentWhenDescriptorReadFailsWithIoNotPresent) {
  state().speeds[0] = USB_SPEED_FULL;
  CompletionStatus completion_code;
  ASSERT_TRUE(
      StartEnumerationAndCompleteAddressDevice(/*port=*/5, /*slot_id=*/1, &completion_code));
  ASSERT_TRUE(CompleteTimeout());
  ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, /*b_max_packet_size0=*/0,
                                     ZX_ERR_IO_NOT_PRESENT));

  EXPECT_EQ(*completion_code, ZX_ERR_IO_NOT_PRESENT);
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                     {.expected_slot = 1}));
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests,
       EnumerateReturnsIoNotPresentWhenDisconnectedOnAddressDeviceTransactionError) {
  state().speeds[0] = USB_SPEED_FULL;
  CompletionStatus completion_code;
  ASSERT_TRUE(StartEnumeration(/*port=*/5, /*slot_id=*/1, &completion_code));

  // Simulate a mid-enumeration root-port unplug where PORTSC.PortSpeed clears
  // before the queued PortStatusChangeEvent can call DeviceOffline()/Disconnect().
  state().speeds[0] = USB_SPEED_UNDEFINED;
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::AddressDevice,
                                     CommandCompletionEvent::UsbTransactionError,
                                     {.expected_slot = 1}));

  EXPECT_EQ(*completion_code, ZX_ERR_IO_NOT_PRESENT);
  ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                     {.expected_slot = 1}));
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, ScheduledBadStateTaskShutsDownRunningController) {
  CompletionStatus completion_code;
  ASSERT_TRUE(RunBadStateEnableSlot(&completion_code));

  EXPECT_EQ(*completion_code, ZX_ERR_BAD_STATE);
  EXPECT_FALSE(driver_test().driver()->Running());
  std::unique_ptr<TRBContext> shutdown_op;
  std::unique_ptr<FakeTRB> shutdown_trb;
  ASSERT_TRUE(PopPendingOp(FakeTRB::Op::ShutdownController, &shutdown_op, &shutdown_trb));
  EXPECT_EQ(shutdown_trb->status, ZX_ERR_BAD_STATE);
  EXPECT_TRUE(state().pending_operations.is_empty());

  // Subsequent fatal errors once Running() is false must not queue duplicate shutdowns.
  CompletionStatus second_completion_code;
  ASSERT_TRUE(RunBadStateEnableSlot(&second_completion_code));
  EXPECT_EQ(*second_completion_code, ZX_ERR_BAD_STATE);
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, ScheduledBadStateTaskIgnoredWhenControllerNotRunning) {
  driver_test().driver()->SetRunningForTesting(false);
  CompletionStatus completion_code;
  ASSERT_TRUE(RunBadStateEnableSlot(&completion_code));

  EXPECT_EQ(*completion_code, ZX_ERR_BAD_STATE);
  EXPECT_TRUE(state().pending_operations.is_empty());
}

TEST_F(EnumerationTests, GetDeviceDescriptorErrorsFailAndDisableSlot) {
  struct DescriptorErrorCase {
    const char* label;
    usb_speed_t speed = USB_SPEED_FULL;
    bool fail_full_descriptor = false;
    zx_status_t transfer_status = ZX_OK;
    std::optional<size_t> actual_length = std::nullopt;
    uint8_t descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice);
    zx_status_t expected_status = ZX_ERR_IO;
  };
  constexpr uint8_t kConfigType = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration);
  constexpr DescriptorErrorCase kCases[] = {
      {
          .label = "8-byte GetMaxPacketSize zero-length read",
          .actual_length = 0,
      },
      {
          .label = "8-byte GetMaxPacketSize short read",
          .actual_length = 4,
      },
      {
          .label = "8-byte GetMaxPacketSize oversized read",
          .actual_length = 12,
      },
      {
          .label = "18-byte full device descriptor short read",
          .speed = USB_SPEED_HIGH,
          .fail_full_descriptor = true,
          .actual_length = 8,
      },
      {
          .label = "descriptor transfer error passes through unchanged",
          .transfer_status = ZX_ERR_IO_REFUSED,
          .expected_status = ZX_ERR_IO_REFUSED,
      },
      {
          .label = "8-byte descriptor bad type returns ZX_ERR_IO",
          .descriptor_type = kConfigType,
      },
      {
          .label = "18-byte full device descriptor bad type returns ZX_ERR_IO",
          .speed = USB_SPEED_HIGH,
          .fail_full_descriptor = true,
          .descriptor_type = kConfigType,
      },
  };

  uint8_t next_slot = 1;
  for (const DescriptorErrorCase& tc : kCases) {
    SCOPED_TRACE(tc.label);
    const uint8_t slot_id = next_slot++;
    state().speeds[slot_id - 1] = tc.speed;
    CompletionStatus completion_code;
    ASSERT_TRUE(StartEnumerationAndCompleteAddressDevice(/*port=*/5, slot_id, &completion_code));
    ASSERT_TRUE(CompleteTimeout());
    if (tc.fail_full_descriptor) {
      ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, /*b_max_packet_size0=*/64));
    }
    const uint16_t expected_length = tc.fail_full_descriptor
                                         ? static_cast<uint16_t>(sizeof(usb_device_descriptor_t))
                                         : uint16_t{8};
    const uint8_t mps0 = tc.transfer_status == ZX_OK ? 64 : 0;
    ASSERT_TRUE(CompleteDescriptorRead(expected_length, mps0, tc.transfer_status, tc.actual_length,
                                       tc.descriptor_type));
    EXPECT_EQ(*completion_code, tc.expected_status);
    EXPECT_FALSE(state().inspect_nodes_created[slot_id - 1]);
    ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                       {.expected_slot = slot_id}));
    ASSERT_TRUE(state().pending_operations.is_empty());
  }
}

TEST_F(EnumerationTests, EnumerateLowSpeedRejectsInvalidMaxPacketSize0) {
  uint8_t next_slot = 1;
  constexpr uint8_t kBadLowSpeedMps[] = {0, 4, 16, 64};
  for (uint8_t bad_mps : kBadLowSpeedMps) {
    SCOPED_TRACE(static_cast<int>(bad_mps));
    const uint8_t slot_id = next_slot++;
    state().speeds[slot_id - 1] = USB_SPEED_LOW;
    CompletionStatus completion_code;
    ASSERT_TRUE(StartEnumerationAndCompleteAddressDevice(/*port=*/5, slot_id, &completion_code));
    ASSERT_TRUE(CompleteTimeout());
    ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, bad_mps));

    EXPECT_EQ(*completion_code, ZX_ERR_IO);
    ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                       {.expected_slot = slot_id}));
    ASSERT_TRUE(state().pending_operations.is_empty());
  }
}

TEST_F(EnumerationTests, RetryLowSpeedRejectsInvalidMaxPacketSize0) {
  uint8_t next_slot = 1;
  constexpr uint8_t kBadLowSpeedMps[] = {0, 4, 16, 64};
  for (uint8_t bad_mps : kBadLowSpeedMps) {
    SCOPED_TRACE(static_cast<int>(bad_mps));
    const uint8_t initial_slot = next_slot++;
    const uint8_t retry_slot = next_slot++;
    state().speeds[initial_slot - 1] = USB_SPEED_LOW;
    state().speeds[retry_slot - 1] = USB_SPEED_LOW;
    CompletionStatus completion_code;
    ASSERT_TRUE(StartRetryEnumeration(/*port=*/5, initial_slot, retry_slot, &completion_code));
    ASSERT_TRUE(CompleteDescriptorRead(/*expected_length=*/8, bad_mps));

    EXPECT_EQ(*completion_code, ZX_ERR_IO);
    ASSERT_TRUE(CompletePendingCommand(FakeTRB::Op::DisableSlot, CommandCompletionEvent::Success,
                                       {.expected_slot = retry_slot}));
    ASSERT_TRUE(state().pending_operations.is_empty());
  }
}

}  // namespace

}  // namespace usb_xhci
