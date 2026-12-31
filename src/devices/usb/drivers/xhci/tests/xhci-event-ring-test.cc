// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/xhci/xhci-event-ring.h"

#include <fidl/fuchsia.power.system/cpp/fidl.h>
#include <fidl/fuchsia.power.system/cpp/test_base.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/fake-bti/cpp/fake-bti.h>
#include <lib/driver/fake-mmio-reg/cpp/fake-mmio-reg.h>
#include <lib/fit/defer.h>
#include <lib/fpromise/bridge.h>
#include <lib/fpromise/promise.h>
#include <lib/inspect/cpp/inspector.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/sync/cpp/completion.h>

#include <array>
#include <atomic>
#include <optional>
#include <queue>
#include <thread>
#include <vector>

#include <fake-dma-buffer/fake-dma-buffer.h>
#include <fbl/auto_lock.h>
#include <fbl/ref_ptr.h>
#include <gtest/gtest.h>
#include <usb/usb.h>

#include "src/devices/usb/drivers/xhci/tests/test-env.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_xhci {

constexpr size_t kErstMax = 42;
constexpr size_t kShortTransferLength0 = 97;
constexpr size_t kShortTransferLength1 = 102;
constexpr size_t kFinalTransferLength = 87;
constexpr size_t kShortTransferLength = 800;
constexpr size_t kFakeTrb = 0x3924ff0913;
constexpr size_t kFakeTrbVirt = 0x8411487132;
constexpr zx_paddr_t kFirstFakeCmdTrb = 0x3924ff0930;
constexpr zx_paddr_t kSecondFakeCmdTrb = 0x3924ff0950;
constexpr auto kPortNo = 5;
constexpr auto kSecondPortNo = 6;

enum class CommandType {
  EnumerateDevice,
  ResetEndpoint,
};

struct Command : public fbl::DoublyLinkedListable<std::unique_ptr<Command>> {
  uint8_t port;
  std::optional<HubInfo> hub;
  fpromise::completer<TRB*, zx_status_t> completer;
  CommandType type;
  uint8_t endpoint;
  uint32_t device_id;
  fbl::RefPtr<DeviceState> expected_state;
};

class InterrupterTestPeer {
 public:
  [[nodiscard]] static zx_status_t Flush(Interrupter& interrupter) {
    while (true) {
      std::shared_ptr<libsync::Completion> wait_completion;
      bool retry_after_wait = false;
      zx_status_t status = ZX_OK;
      {
        fbl::AutoLock _(&interrupter.dispatcher_lock_);
        if (auto* starting =
                std::get_if<Interrupter::StartingState>(&interrupter.dispatcher_state_)) {
          wait_completion = starting->completion;
          retry_after_wait = true;
        } else if (auto* stopping =
                       std::get_if<Interrupter::StoppingState>(&interrupter.dispatcher_state_)) {
          wait_completion = stopping->completion;
        } else if (auto* running =
                       std::get_if<Interrupter::RunningState>(&interrupter.dispatcher_state_)) {
          wait_completion = std::make_shared<libsync::Completion>();
          status = async::PostTask(
              running->dispatcher.async_dispatcher(),
              [signal = fit::defer([wait_completion] { wait_completion->Signal(); })] {});
        } else {
          return ZX_OK;
        }
      }
      if (status != ZX_OK) {
        return status;
      }
      wait_completion->Wait();
      if (!retry_after_wait) {
        return ZX_OK;
      }
    }
  }

  static bool StartingStopRequested(Interrupter& interrupter) {
    fbl::AutoLock _(&interrupter.dispatcher_lock_);
    auto* starting = std::get_if<Interrupter::StartingState>(&interrupter.dispatcher_state_);
    return starting != nullptr && starting->stop_requested;
  }

  static bool IsStopping(Interrupter& interrupter) {
    fbl::AutoLock _(&interrupter.dispatcher_lock_);
    return std::holds_alternative<Interrupter::StoppingState>(interrupter.dispatcher_state_);
  }

  static bool HasStoppingWaiter(Interrupter& interrupter) {
    fbl::AutoLock _(&interrupter.dispatcher_lock_);
    auto* stopping = std::get_if<Interrupter::StoppingState>(&interrupter.dispatcher_state_);
    // The Stop() owner holds my_stop_completion and StoppingState holds completion (2 refs);
    // any concurrent Stop() waiter holds an additional reference (> 2).
    return stopping != nullptr && stopping->completion.use_count() > 2;
  }

  // Runs irq_handler_.Cancel() on the interrupter's synchronized dispatcher. Returns
  // ZX_ERR_NOT_FOUND if irq_handler_ was already canceled, or ZX_OK if it was still pending.
  [[nodiscard]] static zx_status_t CancelIrqHandler(Interrupter& interrupter) {
    std::atomic<zx_status_t> cancel_status{ZX_ERR_INTERNAL};
    auto done = std::make_shared<libsync::Completion>();
    zx_status_t post_status = ZX_ERR_BAD_STATE;
    {
      fbl::AutoLock _(&interrupter.dispatcher_lock_);
      if (auto* running = std::get_if<Interrupter::RunningState>(&interrupter.dispatcher_state_)) {
        post_status = async::PostTask(
            running->dispatcher.async_dispatcher(),
            [&interrupter, &cancel_status, signal = fit::defer([done] { done->Signal(); })] {
              cancel_status.store(interrupter.irq_handler_.Cancel(), std::memory_order_release);
            });
      }
    }
    if (post_status != ZX_OK) {
      return post_status;
    }
    done->Wait();
    return cancel_status.load(std::memory_order_acquire);
  }
};

class EventRingTestPeer {
 public:
  static constexpr size_t kMaxAvoidYieldLoops = EventRing::kMaxAvoidYieldLoops;

  static zx_status_t AddSegment(EventRing& ring) {
    fbl::AutoLock l(&ring.segment_mutex_);
    return ring.AddSegment();
  }
  static bool Reevaluate(const EventRing& ring) { return ring.reevaluate_; }
  static fpromise::promise<void, zx_status_t> HandlePortStatusChangeEvent(EventRing& ring,
                                                                          uint8_t port_id) {
    return ring.HandlePortStatusChangeEvent(port_id);
  }
  static fpromise::promise<void, zx_status_t> WaitForPortStatusChange(EventRing& ring,
                                                                      uint8_t port_id) {
    return ring.WaitForPortStatusChange(port_id);
  }
  static void SchedulePortStatusChange(EventRing& ring, uint8_t port_id, bool preempt = false) {
    ring.SchedulePortStatusChange(port_id, preempt);
  }
};

namespace {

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

  std::vector<fidl::ClientEnd<fuchsia_power_system::SuspendBlocker>> TakeSuspendBlockers() {
    std::vector<fidl::ClientEnd<fuchsia_power_system::SuspendBlocker>> out;
    out.swap(suspend_blockers_);
    return out;
  }

 private:
  std::atomic<size_t> connect_count_{0};
  std::atomic<size_t> register_count_{0};
  std::vector<fidl::ClientEnd<fuchsia_power_system::SuspendBlocker>> suspend_blockers_;
  fidl::ServerBindingGroup<fuchsia_power_system::ActivityGovernor> bindings_;
};

class EventRingTestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    return to_driver_vfs.component().AddUnmanagedProtocol<fuchsia_power_system::ActivityGovernor>(
        activity_governor_.CreateHandler(dispatcher));
  }

  FakeActivityGovernor& activity_governor() { return activity_governor_; }

 private:
  FakeActivityGovernor activity_governor_;
};

class EventRingTestConfig final {
 public:
  using DriverType = usb_xhci::UsbXhci;
  using EnvironmentType = EventRingTestEnvironment;
};

}  // namespace

class EventRingHarness : public ::testing::Test {
 public:
  static constexpr uint32_t kFakeRuntimeOffset = 0x2000;

  EventRingHarness() : trb_context_allocator_(-1, true) {}
  void SetUp() override {
    // Globals
    constexpr auto kRuntimeRegisterOffset = 6 * sizeof(uint32_t);
    constexpr auto kErdp = 2062 * sizeof(uint32_t);
    region_.emplace(sizeof(uint32_t), 4096);
    buffer_.emplace(region_->GetMmioBuffer());

    controller_region_.emplace(sizeof(uint32_t), 4);
    (*controller_region_)[0].SetReadCallback([this] {
      auto cmd = USBCMD::Get(0).FromValue(0);
      cmd.set_ENABLE(controller_enabled_ ? 1 : 0);
      return cmd.reg_value();
    });
    (*controller_region_)[sizeof(uint32_t)].SetReadCallback([this] {
      auto sts = USBSTS::Get(0).FromValue(0);
      sts.set_HCHalted(controller_halted_ ? 1 : 0);
      return sts.reg_value();
    });

    // Core registers
    const auto kRtOffset = RuntimeRegisterOffset::Get().FromValue(kFakeRuntimeOffset);
    const auto kErstba1 = ERSTBA::Get(kRtOffset, 1).addr();
    const auto kErdp1 = ERDP::Get(kRtOffset, 1).addr();
    (*region_)[kRuntimeRegisterOffset].SetReadCallback([] { return kFakeRuntimeOffset; });

    BindSplit64Reg(*region_, kErdp, &erdp_reg_state_, [this](uint64_t full) {
      ERDP reg;
      reg.set_reg_value(full);
      erdp_reg_state_.value = reg.Pointer();
      erdp_writes_.push_back(reg);
      last_erdp_ = reg;
      if (erdp_write_hook_) {
        (*erdp_write_hook_)(reg);
      }
    });
    BindSplit64Reg(*region_, kErstba1, &erstba1_reg_state_,
                   [this](uint64_t full) { erstba1_reg_state_.value = full; });
    BindSplit64Reg(*region_, kErdp1, &erdp1_reg_state_,
                   [this](uint64_t full) { erdp1_reg_state_.value = full; });

    // Port/per-slot registers
    (*region_)[PORTSC::Get(0, kPortNo).addr()].SetReadCallback([=]() {
      port_sc_read_count_++;
      if (port_sc_read_hook_) {
        (*port_sc_read_hook_)();
      }
      return port_sc_.reg_value();
    });
    (*region_)[PORTSC::Get(0, kPortNo).addr()].SetWriteCallback([=](uint64_t value) {
      port_sc_write_count_++;
      PORTSC sc;
      sc.set_reg_value(static_cast<uint32_t>(value));
      if (sc.PR()) {
        port_sc_.set_PR(true);
      }
      if (sc.CSC()) {
        port_sc_.set_CSC(false);
      }
      if (sc.PRC()) {
        port_sc_.set_PRC(false);
      }
      if (sc.PLC()) {
        port_sc_.set_PLC(false);
      }
      if (sc.CEC()) {
        port_sc_.set_CEC(false);
      }
      if (sc.WRC()) {
        port_sc_.set_WRC(false);
      }
      if (sc.OCC()) {
        port_sc_.set_OCC(false);
      }
      if (port_sc_write_hook_) {
        (*port_sc_write_hook_)(sc);
      }
    });
    (*region_)[PORTSC::Get(0, kSecondPortNo).addr()].SetReadCallback(
        [=]() { return second_port_sc_.reg_value(); });
    (*region_)[PORTSC::Get(0, kSecondPortNo).addr()].SetWriteCallback([=](uint64_t value) {
      PORTSC sc;
      sc.set_reg_value(static_cast<uint32_t>(value));
      if (sc.CSC()) {
        second_port_sc_.set_CSC(false);
      }
      if (sc.PRC()) {
        second_port_sc_.set_PRC(false);
      }
      if (sc.PLC()) {
        second_port_sc_.set_PLC(false);
      }
      if (sc.CEC()) {
        second_port_sc_.set_CEC(false);
      }
    });
    ASSERT_TRUE(driver_test()
                    .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
                      xhci_config::Config fake_config;
                      fake_config.enable_suspend() = enable_suspend();
                      args.config(fake_config.ToVmo());
                    })
                    .is_ok());
    ASSERT_OK(driver_test().driver()->TestInit(this));
  }

  void TearDown() override { ASSERT_TRUE(driver_test().StopDriver().is_ok()); }

  zx_status_t Interrupt() { return ring_->HandleIRQ(); }

  zx_status_t Ring0Bringup() {
    zx_status_t status = ring_->Ring0Bringup();
    if (!defer_delayed_tasks_) {
      FlushDelayedTasks();
    }
    return status;
  }

  void set_defer_delayed_tasks(bool defer) { defer_delayed_tasks_ = defer; }

  zx_status_t EnqueueDelayedTask(uint16_t target_interrupter, zx::time deadline,
                                 fit::closure task) {
    last_delayed_task_interrupter_ = target_interrupter;
    last_delayed_task_deadline_ = deadline;
    delayed_task_count_++;
    delayed_tasks_.push(std::move(task));
    return ZX_OK;
  }

  bool RunNextDelayedTask() {
    if (delayed_tasks_.empty()) {
      return false;
    }
    fit::closure task = std::move(delayed_tasks_.front());
    delayed_tasks_.pop();
    task();
    return true;
  }

  void FlushDelayedTasks() {
    while (RunNextDelayedTask()) {
    }
  }

  size_t delayed_task_count() const { return delayed_task_count_; }
  size_t pending_delayed_task_count() const { return delayed_tasks_.size(); }
  uint16_t last_delayed_task_interrupter() const { return last_delayed_task_interrupter_; }
  zx::time last_delayed_task_deadline() const { return last_delayed_task_deadline_; }

  void BindPortScReg(uint16_t port_id, PORTSC* state, size_t* reads, size_t* writes,
                     fit::closure on_read = nullptr) {
    ZX_ASSERT(region_.has_value());
    fake_mmio::FakeMmioRegRegion& region = *region_;
    region[PORTSC::Get(0, port_id).addr()].SetReadCallback(
        [state, reads, on_read = std::move(on_read)] mutable {
          if (reads) {
            (*reads)++;
          }
          if (on_read) {
            on_read();
          }
          return state->reg_value();
        });
    region[PORTSC::Get(0, port_id).addr()].SetWriteCallback([state, writes](uint64_t value) {
      if (writes) {
        (*writes)++;
      }
      PORTSC sc;
      sc.set_reg_value(static_cast<uint32_t>(value));
      if (sc.PR()) {
        state->set_PR(true);
      }
      if (sc.CSC()) {
        state->set_CSC(false);
      }
      if (sc.PRC()) {
        state->set_PRC(false);
      }
      if (sc.PLC()) {
        state->set_PLC(false);
      }
      if (sc.CEC()) {
        state->set_CEC(false);
      }
      if (sc.WRC()) {
        state->set_WRC(false);
      }
      if (sc.OCC()) {
        state->set_OCC(false);
      }
    });
  }

  void AddTRB(const TRB& trb) {
    auto ptr = ddk_fake::PhysToVirt<TRB*>(erdp_reg_state_.value);
    *ptr = trb;
    Control::FromTRB(ptr).set_Cycle(1).ToTrb(ptr);
    erdp_reg_state_.value += sizeof(TRB);
  }

  void ConnectDevice() {
    port_sc_.set_CCS(true);
    port_sc_.set_PED(true);
    port_sc_.set_PR(false);
    port_sc_.set_PLS(PORTSC::Polling);
    port_sc_.set_CSC(true);
  }

  void DisconnectDevice() {
    port_sc_.set_CCS(false);
    port_sc_.set_CSC(true);
  }

  void MakeQuantumPort() {
    // Port is enabled and disabled simultaneously
    port_sc_.set_PLS(PORTSC::Disabled);
    port_sc_.set_PED(1);
  }

  void LinkUp() {
    port_sc_.set_PR(false);
    port_sc_.set_PLS(PORTSC::U0);
  }

  bool PortResetPending() { return port_sc_.PR(); }

  void InsertPortStatusChangeEvent(uint8_t port_id = kPortNo) {
    TRB trb;
    trb.ptr = 0;
    Control::FromTRB(&trb).set_Type(Control::PortStatusChangeEvent).ToTrb(&trb);
    auto evt = static_cast<PortStatusChangeEvent*>(&trb);
    evt->set_PortID(port_id);
    auto command_completion = static_cast<CommandCompletionEvent*>(&trb);
    command_completion->set_CompletionCode(CommandCompletionEvent::Success);
    AddTRB(trb);
  }

  static void InsertHostControllerEvents(size_t count, zx_paddr_t cursor) {
    TRB* ptr = ddk_fake::PhysToVirt<TRB*>(cursor);
    for (size_t i = 0; i < count; ++i) {
      CommandCompletionEvent trb{};
      trb.set_Type(Control::HostControllerEvent);
      trb.set_CompletionCode(CommandCompletionEvent::Success);
      Control::FromTRB(&trb).set_Cycle(1).ToTrb(&trb);
      ptr[i] = trb;
    }
  }

  void InsertHostControllerEvents(size_t count) {
    InsertHostControllerEvents(count, erdp_reg_state_.value);
    erdp_reg_state_.value += count * sizeof(TRB);
  }

  TRB* trb() const { return ddk_fake::PhysToVirt<TRB*>(erdp_reg_state_.value); }

  const ERDP& last_erdp() const { return last_erdp_; }

  using TestRequest = usb::CallbackRequest<sizeof(max_align_t)>;
  template <typename Callback>
  zx_status_t AllocateRequest(std::optional<TestRequest>* request, uint32_t device_id,
                              uint64_t data_size, uint8_t endpoint, Callback callback) {
    zx_status_t status =
        TestRequest::Alloc(request, data_size, endpoint,
                           driver_test().driver()->UsbHciGetRequestSize(), std::move(callback));
    if (status != ZX_OK) {
      return status;
    }
    request->value().request()->header.device_id = device_id;
    return ZX_OK;
  }

  std::unique_ptr<TRBContext> AllocateContext() { return trb_context_allocator_.New(); }

  void RequestQueue(usb_request_t* usb_request,
                    const usb_request_complete_callback_t* complete_cb) {
    pending_req_ = Request(usb_request, *complete_cb, sizeof(usb_request_t));
  }

  Request Borrow(TestRequest request) {
    static const usb_protocol_ops_t ops = {
        .request_queue = [](void* ctx, usb_request_t* usb_request,
                            const usb_request_complete_callback_t* complete_cb) {
          auto* harness = static_cast<EventRingHarness*>(ctx);
          harness->RequestQueue(usb_request, complete_cb);
        },
    };
    usb_protocol_t proto = {
        .ops = &ops,
        .ctx = this,
    };
    ddk::UsbProtocolClient client(&proto);
    TestRequest::Queue(std::move(request), client);
    return std::move(*pending_req_);
  }

  zx_status_t InitRing(EventRing* ring) {
    if (!buffer_.has_value()) {
      return ZX_ERR_BAD_STATE;
    }
    fdf::MmioBuffer& buffer = buffer_.value();
    ring_ = ring;
    zx_status_t status =
        command_ring_.TransferRing::Init(zx_system_get_page_size(), driver_test().driver()->bti(),
                                         ring, false, &buffer, driver_test().driver());
    if (status != ZX_OK) {
      return status;
    }
    auto regoffset = RuntimeRegisterOffset::Get().ReadFrom(&buffer);
    status = ring->Init(
        zx_system_get_page_size(), driver_test().driver()->bti(), &buffer, false, kErstMax,
        ERSTSZ::Get(regoffset, 0).ReadFrom(&buffer), ERDP::Get(regoffset, 0).ReadFrom(&buffer),
        IMAN::Get(regoffset, 0).ReadFrom(&buffer), CapLength::Get().ReadFrom(&buffer).Length(),
        HCSPARAMS1::Get().ReadFrom(&buffer), &command_ring_,
        DoorbellOffset::Get().ReadFrom(&buffer), driver_test().driver(),
        HCCPARAMS1::Get().ReadFrom(&buffer), dcbaa_, 0, nullptr);
    if (status != ZX_OK) {
      return status;
    }
    status = ring_->AddSegmentIfNoneLock();
    if (status != ZX_OK) {
      return status;
    }
    ERDP reg;
    reg.set_Pointer(ddk_fake::PhysToVirt<zx_paddr_t*>(ring_->erst())[0]);
    (*region_)[2062 * sizeof(uint32_t)].Write(reg.reg_value());
    erdp_reg_state_.ResetTracking();
    erdp_writes_.clear();
    return ZX_OK;
  }
  void SetShortPacketHandler(
      fit::function<zx_status_t(usb_xhci::TRB*, size_t, usb_xhci::TRB**)> handler) {
    short_packet_handler_ = std::move(handler);
  }

  zx_status_t HandleShortPacket(TRB* short_trb, size_t short_length, TRB** first_trb) {
    if (short_packet_handler_.has_value()) {
      return (*short_packet_handler_)(short_trb, short_length, first_trb);
    }
    if (pending_contexts_.is_empty()) {
      return ZX_ERR_IO;
    }
    return ZX_OK;
  }

  zx_status_t CompleteTRB(TRB* trb, std::unique_ptr<TRBContext>* context) {
    ++complete_trb_count_;
    if (pending_contexts_.is_empty()) {
      return ZX_ERR_CANCELED;
    }
    if (trb != expected_completion_) {
      return ZX_ERR_IO;
    }
    *context = pending_contexts_.pop_front();
    return ZX_OK;
  }

  // Mirrors the TransferRing::CompleteCommandTRB() contract in
  // xhci-transfer-ring.h: pops |pending_contexts_.front()| only on exact head
  // match, returning ZX_ERR_BAD_STATE on non-head match, ZX_ERR_CANCELED when
  // empty, and ZX_ERR_IO otherwise.
  zx_status_t CompleteCommandTRB(TRB* trb, std::unique_ptr<TRBContext>* context) {
    if (context == nullptr) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (pending_contexts_.is_empty()) {
      return ZX_ERR_CANCELED;
    }
    if (trb != nullptr && trb == pending_contexts_.front().trb) {
      *context = pending_contexts_.pop_front();
      return ZX_OK;
    }
    if (trb != nullptr) {
      for (const auto& pending : pending_contexts_) {
        if (pending.trb == trb) {
          return ZX_ERR_BAD_STATE;
        }
      }
    }
    return ZX_ERR_IO;
  }

  TRB* first_fake_cmd_trb() { return fake_cmd_trbs_.data(); }
  TRB* second_fake_cmd_trb() { return &fake_cmd_trbs_[1]; }

  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> TakePendingTRBs() {
    return std::move(pending_contexts_);
  }

  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> TakePendingTRBsUntil(TRB* /*end*/) {
    ++take_pending_trbs_until_count_;
    return {};
  }

  void RecordTakePendingTRBs(bool advance_dequeue) {
    ++take_pending_trbs_count_;
    last_take_pending_advance_dequeue_ = advance_dequeue;
  }

  void RecordPhysToVirt() { ++phys_to_virt_count_; }

  void EnqueuePendingFidlRequest(usb::EndpointType ep_type) {
    usb::FidlRequest req(ep_type);
    req->defer_completion() = false;
    auto ctx = AllocateContext();
    ctx->trb = trb();
    ctx->request.emplace(std::move(req));
    AddContext(std::move(ctx));
  }

  void AddTransferEvent(uint8_t endpoint_id, uint32_t completion_code, zx_paddr_t trb_ptr) {
    TransferEvent evt{};
    evt.ptr = trb_ptr;
    Control::FromTRB(&evt).set_Type(Control::TransferEvent).ToTrb(&evt);
    evt.set_SlotID(1);
    evt.set_EndpointID(endpoint_id);
    evt.set_CompletionCode(completion_code);
    evt.set_TransferLength(0);
    AddTRB(evt);
  }

  size_t complete_trb_count() const { return complete_trb_count_; }
  size_t take_pending_trbs_count() const { return take_pending_trbs_count_; }
  size_t take_pending_trbs_until_count() const { return take_pending_trbs_until_count_; }
  size_t phys_to_virt_count() const { return phys_to_virt_count_; }
  std::optional<bool> last_take_pending_advance_dequeue() const {
    return last_take_pending_advance_dequeue_;
  }

  void SetCompletion(TRB* expected) { expected_completion_ = expected; }

  void AddCommandEvent(uint32_t code, zx_paddr_t ptr) {
    CommandCompletionEvent trb{};
    trb.ptr = ptr;
    Control::FromTRB(&trb).set_Type(Control::CommandCompletionEvent).ToTrb(&trb);
    trb.set_CompletionCode(code);
    AddTRB(trb);
  }

  void QueueCommandForTest(TRB* trb, uint32_t* out_code) {
    ZX_ASSERT(out_code != nullptr);
    fpromise::bridge<TRB*, zx_status_t> bridge;
    event_ring()->ScheduleTask(bridge.consumer.promise().then(
        [out_code](
            fpromise::result<TRB*, zx_status_t>& result) -> fpromise::result<void, zx_status_t> {
          if (result.is_ok()) {
            CommandCompletionEvent evt{};
            static_cast<TRB&>(evt) = *result.value();
            *out_code = evt.CompletionCode();
          }
          return fpromise::ok();
        }));
    auto ctx = AllocateContext();
    ctx->trb = trb;
    ctx->completer = std::move(bridge.completer);
    AddContext(std::move(ctx));
  }

  void ExpectSinglePendingCommandShutdown(zx_paddr_t completion_ptr) {
    uint32_t out_code = 0;
    QueueCommandForTest(first_fake_cmd_trb(), &out_code);
    AddCommandEvent(CommandCompletionEvent::Success, completion_ptr);
    EXPECT_EQ(event_ring()->HandleIRQ(), ZX_ERR_BAD_STATE);
    EXPECT_TRUE(shutdown_called());
    EXPECT_FALSE(driver_test().driver()->Running());
    EXPECT_EQ(out_code, 0u);
    auto pending = TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 1u);
    EXPECT_EQ(pending.front().trb, first_fake_cmd_trb());
  }

  void ExpectOutOfOrderPendingCommandShutdown(bool halted) {
    uint32_t first_code = 0;
    uint32_t second_code = 0;
    QueueCommandForTest(first_fake_cmd_trb(), &first_code);
    QueueCommandForTest(second_fake_cmd_trb(), &second_code);
    SetControllerHalted(halted);
    ASSERT_EQ(driver_test().driver()->IsHaltedOrStopping(), halted);

    AddCommandEvent(CommandCompletionEvent::Success, kSecondFakeCmdTrb);
    EXPECT_EQ(event_ring()->HandleIRQ(), ZX_ERR_BAD_STATE);
    EXPECT_TRUE(shutdown_called());
    EXPECT_FALSE(driver_test().driver()->Running());
    EXPECT_EQ(first_code, 0u);
    EXPECT_EQ(second_code, 0u);
    auto pending = TakePendingTRBs();
    ASSERT_EQ(pending.size_slow(), 2u);
  }

  void AddContext(std::unique_ptr<TRBContext> context) {
    pending_contexts_.push_back(std::move(context));
  }

  void AddCommand(std::unique_ptr<Command> command) { commands_.push_back(std::move(command)); }

  std::unique_ptr<Command> GetCommand() { return commands_.pop_front(); }

  bool HasCommand() { return !commands_.is_empty(); }

  void InitSlot(uint8_t i) {
    // Enable SlotID i for testing with arbitrary port 1.
    auto state = driver_test().driver()->GetDeviceState(i - 1);
    ASSERT_TRUE(state);
    fbl::AutoLock _(&state->transaction_lock());
    state->SetDeviceInformation(i, 1, std::nullopt);
  }

  fdf::MmioBuffer CreateControllerMmio() {
    ZX_ASSERT(controller_region_.has_value());
    return controller_region_->GetMmioBuffer();
  }
  void SetControllerEnabled(bool enabled) { controller_enabled_ = enabled; }
  void SetControllerHalted(bool halted) { controller_halted_ = halted; }
  // Like UsbXhci::Shutdown(), only the first call's status takes effect.
  void RecordShutdown(zx_status_t status) {
    shutdown_count_++;
    if (!shutdown_status_.has_value()) {
      shutdown_status_ = status;
    }
  }
  bool shutdown_called() const { return shutdown_status_.has_value(); }
  size_t shutdown_count() const { return shutdown_count_; }
  std::optional<zx_status_t> shutdown_status() const { return shutdown_status_; }
  void RecordDeviceOffline(uint32_t slot) { offline_slots_.push_back(slot); }
  const std::vector<uint32_t>& offline_slots() const { return offline_slots_; }

  fdf_testing::ForegroundDriverTest<EventRingTestConfig>& driver_test() { return driver_test_; }
  PORTSC& port_sc() { return port_sc_; }
  PORTSC& second_port_sc() { return second_port_sc_; }
  size_t port_sc_write_count() const { return port_sc_write_count_; }
  size_t port_sc_read_count() const { return port_sc_read_count_; }
  void SetPortScWriteHook(fit::function<void(const PORTSC&)> hook) {
    port_sc_write_hook_ = std::move(hook);
  }
  void SetPortScReadHook(fit::function<void()> hook) { port_sc_read_hook_ = std::move(hook); }
  void SetErdpWriteHook(fit::function<void(const ERDP&)> hook) {
    erdp_write_hook_ = std::move(hook);
  }
  void ClearErdpWriteHook() { erdp_write_hook_.reset(); }
  fit::deferred_callback InstallIman0Model(uint32_t* iman0_val, zx_paddr_t expected_tail,
                                           std::vector<uint32_t>* writes = nullptr,
                                           fit::function<void(const ERDP&)> on_erdp = {}) {
    const RuntimeRegisterOffset regoffset = RuntimeRegisterOffset::Get().ReadFrom(mmio_buffer());
    const zx_off_t iman0_addr = IMAN::Get(regoffset, 0).addr();
    mmio_region()[iman0_addr].SetReadCallback([iman0_val] { return *iman0_val; });
    mmio_region()[iman0_addr].SetWriteCallback([iman0_val, writes, regoffset](uint64_t val) {
      const uint32_t raw = static_cast<uint32_t>(val);
      if (writes != nullptr) {
        writes->push_back(raw);
      }
      auto written = IMAN::Get(regoffset, 0).FromValue(raw);
      auto cur = IMAN::Get(regoffset, 0).FromValue(*iman0_val);
      if (written.IP()) {
        cur.set_IP(0);
      }
      cur.set_IE(written.IE());
      *iman0_val = cur.reg_value();
    });
    SetErdpWriteHook(
        [iman0_val, expected_tail, regoffset, on_erdp = std::move(on_erdp)](const ERDP& reg) {
          if (on_erdp) {
            on_erdp(reg);
          }
          // Model xHCI 1.2 §4.17.2: clearing EHB=1 while ERDP < Enqueue sets
          // IMAN.IP=1.
          if (reg.EHB() && reg.Pointer() < expected_tail) {
            *iman0_val = IMAN::Get(regoffset, 0).FromValue(*iman0_val).set_IP(1).reg_value();
          }
        });
    return fit::defer_callback([this, iman0_addr] {
      ClearErdpWriteHook();
      mmio_region()[iman0_addr].SetReadCallback([] { return 0u; });
      mmio_region()[iman0_addr].SetWriteCallback([](uint64_t) {});
    });
  }

  zx_paddr_t AdvanceRingToSegment7Offset(size_t seg7_trbs) {
    auto* erst = ddk_fake::PhysToVirt<ERSTEntry*>(ring_->erst());
    const zx_paddr_t seg0 =
        (static_cast<uint64_t>(erst[0].address_high) << 32u) | erst[0].address_low;
    EXPECT_EQ(erdp_paddr(), seg0);
    for (size_t seg = 0; seg < 7; ++seg) {
      const zx_paddr_t seg_phys =
          (static_cast<uint64_t>(erst[seg].address_high) << 32u) | erst[seg].address_low;
      InsertHostControllerEvents(256, seg_phys);
    }
    const zx_paddr_t seg7_phys =
        (static_cast<uint64_t>(erst[7].address_high) << 32u) | erst[7].address_low;
    InsertHostControllerEvents(seg7_trbs, seg7_phys);
    Interrupt();
    return seg7_phys;
  }
  EventRing* event_ring() { return ring_; }
  size_t erdp_write_count() const { return erdp_reg_state_.write_count; }
  const std::vector<ERDP>& erdp_writes() const { return erdp_writes_; }
  uint64_t erdp_paddr() const { return erdp_reg_state_.value; }
  size_t erdp_hi_before_lo_count() const { return erdp_reg_state_.hi_before_lo_count; }
  bool erdp_hi_pending() const { return erdp_reg_state_.hi_pending; }
  bool erstba1_wrote_hi_before_lo() const { return erstba1_reg_state_.wrote_hi_before_lo; }
  bool erstba1_hi_pending() const { return erstba1_reg_state_.hi_pending; }
  bool erdp1_wrote_hi_before_lo() const { return erdp1_reg_state_.wrote_hi_before_lo; }
  bool erdp1_hi_pending() const { return erdp1_reg_state_.hi_pending; }
  uint64_t erstba1_phys() const { return erstba1_reg_state_.value; }
  uint64_t erdp1_phys() const { return erdp1_reg_state_.value; }
  void Reset64BitWriteTracking() {
    erdp_reg_state_.ResetTracking();
    erdp_writes_.clear();
    erstba1_reg_state_.ResetTracking();
    erdp1_reg_state_.ResetTracking();
  }
  fake_mmio::FakeMmioRegRegion& mmio_region() {
    ZX_ASSERT(region_.has_value());
    return *region_;
  }
  fdf::MmioBuffer* mmio_buffer() {
    ZX_ASSERT(buffer_.has_value());
    return &buffer_.value();
  }
  uint64_t* dcbaa() { return dcbaa_; }

  struct TimeoutResult {
    std::atomic<zx_status_t> status{ZX_ERR_INTERNAL};
    libsync::Completion done;
  };

  static std::shared_ptr<TimeoutResult> ScheduleTimeout(Interrupter& interrupter, EventRing* ring,
                                                        zx::time deadline) {
    auto res = std::make_shared<TimeoutResult>();
    ring->ScheduleTask(interrupter.Timeout(deadline)
                           .then([res](fpromise::result<void, zx_status_t>& r)
                                     -> fpromise::result<void, zx_status_t> {
                             res->status.store(r.is_ok() ? ZX_OK : r.error(),
                                               std::memory_order_release);
                             res->done.Signal();
                             return fpromise::ok();
                           })
                           .box());
    return res;
  }

  zx_status_t RunImmediateTimeout(Interrupter& interrupter, zx::time deadline) {
    auto res = ScheduleTimeout(interrupter, event_ring(), deadline);
    event_ring()->RunUntilIdle();
    EXPECT_TRUE(res->done.signaled());
    return res->status.load(std::memory_order_acquire);
  }

  // Runs |promise| on the event ring executor until idle. Returns its status,
  // or std::nullopt if it is still pending or abandoned.
  std::optional<zx_status_t> RunPromiseUntilIdle(fpromise::promise<void, zx_status_t> promise) {
    using Result = fpromise::result<void, zx_status_t>;
    auto status = std::make_shared<std::optional<zx_status_t>>();
    auto record_status = [status](Result& result) -> Result {
      *status = result.is_ok() ? ZX_OK : result.error();
      return fpromise::ok();
    };
    event_ring()->ScheduleTask(promise.then(std::move(record_status)).box());
    event_ring()->RunUntilIdle();
    return *status;
  }

  size_t ActivityGovernorConnectCount() {
    return driver_test().RunInEnvironmentTypeContext<size_t>(
        [](EventRingTestEnvironment& env) { return env.activity_governor().connect_count(); });
  }

  size_t ActivityGovernorRegisterCount() {
    return driver_test().RunInEnvironmentTypeContext<size_t>(
        [](EventRingTestEnvironment& env) { return env.activity_governor().register_count(); });
  }

  std::vector<fidl::ClientEnd<fuchsia_power_system::SuspendBlocker>> TakeSuspendBlockers() {
    return driver_test()
        .RunInEnvironmentTypeContext<
            std::vector<fidl::ClientEnd<fuchsia_power_system::SuspendBlocker>>>(
            [](EventRingTestEnvironment& env) {
              return env.activity_governor().TakeSuspendBlockers();
            });
  }

  virtual uint8_t MaxPorts() const { return 32; }

 protected:
  virtual bool enable_suspend() const { return false; }

 private:
  fdf_testing::ForegroundDriverTest<EventRingTestConfig> driver_test_;
  std::optional<Request> pending_req_;
  std::optional<fit::function<zx_status_t(usb_xhci::TRB*, size_t, usb_xhci::TRB**)>>
      short_packet_handler_;
  std::optional<fit::function<void(const PORTSC&)>> port_sc_write_hook_;
  std::optional<fit::function<void()>> port_sc_read_hook_;
  std::optional<fit::function<void(const ERDP&)>> erdp_write_hook_;
  size_t port_sc_write_count_ = 0;
  size_t port_sc_read_count_ = 0;
  std::vector<ERDP> erdp_writes_;
  size_t complete_trb_count_ = 0;
  size_t take_pending_trbs_count_ = 0;
  size_t take_pending_trbs_until_count_ = 0;
  size_t phys_to_virt_count_ = 0;
  std::optional<bool> last_take_pending_advance_dequeue_;
  using AllocatorTraits = fbl::InstancedSlabAllocatorTraits<std::unique_ptr<TRBContext>, 4096U>;
  using AllocatorType = fbl::SlabAllocator<AllocatorTraits>;
  AllocatorType trb_context_allocator_;
  TRB* expected_completion_ = nullptr;
  std::array<TRB, 2> fake_cmd_trbs_{};
  fbl::DoublyLinkedList<std::unique_ptr<Command>> commands_;
  fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> pending_contexts_;
  std::optional<fdf::MmioBuffer> buffer_;
  EventRing* ring_;
  PORTSC port_sc_;
  PORTSC second_port_sc_;
  CommandRing command_ring_;
  uint64_t dcbaa_[128];

  Split64Reg erdp_reg_state_;
  Split64Reg erstba1_reg_state_;
  Split64Reg erdp1_reg_state_;
  ERDP last_erdp_;
  std::optional<fake_mmio::FakeMmioRegRegion> region_;
  std::optional<fake_mmio::FakeMmioRegRegion> controller_region_;
  bool controller_enabled_ = true;
  bool controller_halted_ = false;
  std::optional<zx_status_t> shutdown_status_;
  size_t shutdown_count_ = 0;
  std::vector<uint32_t> offline_slots_;
  bool defer_delayed_tasks_ = false;
  size_t delayed_task_count_ = 0;
  uint16_t last_delayed_task_interrupter_ = UINT16_MAX;
  zx::time last_delayed_task_deadline_ = zx::time::infinite_past();
  std::queue<fit::closure> delayed_tasks_;
};

// UsbXhci Methods
bool UsbXhci::Running() const { return running_; }

zx::result<> UsbXhci::Init(std::unique_ptr<dma_buffer::BufferFactory> buffer_factory) {
  buffer_factory_ = std::move(buffer_factory);

  zx::result bti = fake_bti::CreateFakeBti();
  if (bti.is_error()) {
    return bti.take_error();
  }
  bti_ = std::move(bti.value());

  fbl::AllocChecker ac;
  interrupters_ = fbl::MakeArray<Interrupter>(&ac, 2);
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  max_slots_ = 32;
  auto device_states = fbl::MakeArray<fbl::RefPtr<DeviceState>>(&ac, max_slots_);
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  for (size_t i = 0; i < max_slots_; i++) {
    device_states[i] = fbl::MakeRefCounted<DeviceState>(static_cast<uint32_t>(i), this);
    fbl::AutoLock l(&device_states[i]->transaction_lock());
    device_states[i]->GetEndpoint().Init(nullptr, nullptr);
    for (size_t c = 0; c < max_slots_; c++) {
      device_states[i]->InitEndpoint(static_cast<uint8_t>(c), nullptr, nullptr);
    }
  }
  InitDeviceState(std::move(device_states));
  const uint8_t max_ports = GetTestHarness<EventRingHarness>()->MaxPorts();
  {
    fbl::AutoLock l(&port_state_mutex_);
    port_state_ = fbl::MakeArray<PortState>(&ac, max_ports);
    if (!ac.check()) {
      return zx::error(ZX_ERR_NO_MEMORY);
    }
  }
  params_.set_MaxPorts(max_ports);
  cap_length_ = 0;
  mmio_.emplace(GetTestHarness<EventRingHarness>()->CreateControllerMmio());
  zx_status_t status = GetTestHarness<EventRingHarness>()->InitRing(&interrupters_[0].ring());
  if (status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok();
}

// NOLINTNEXTLINE(readability-make-member-function-const)
fpromise::promise<void, zx_status_t> UsbXhci::UsbHciResetEndpointAsync(
    uint32_t device_id, uint8_t ep_address, const fbl::RefPtr<DeviceState>& expected_state) {
  auto harness = GetTestHarness<EventRingHarness>();
  std::unique_ptr<Command> command = std::make_unique<Command>();
  fpromise::bridge<TRB*, zx_status_t> bridge;
  command->type = CommandType::ResetEndpoint;
  command->device_id = device_id;
  command->endpoint = ep_address;
  command->expected_state = expected_state;
  command->completer = std::move(bridge.completer);
  harness->AddCommand(std::move(command));
  return bridge.consumer.promise().discard_value();
}

void UsbXhci::UsbHciRequestQueue(usb_request_t* usb_request,
                                 const usb_request_complete_callback_t* complete_cb) {}

uint64_t UsbXhci::UsbHciGetCurrentFrame() { return 0; }

zx_status_t UsbXhci::UsbHciCancelAll(uint32_t device_id, uint8_t ep_address) {
  return ZX_ERR_NOT_SUPPORTED;
}

fpromise::promise<void, zx_status_t> UsbXhci::Timeout(uint16_t target_interrupter,
                                                      zx::time deadline) {
  return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
}

zx_status_t UsbXhci::PostDelayedTask(uint16_t target_interrupter, zx::time deadline,
                                     fit::closure task) {
  if (target_interrupter >= interrupters_.size()) {
    return ZX_ERR_INVALID_ARGS;
  }
  return GetTestHarness<EventRingHarness>()->EnqueueDelayedTask(target_interrupter, deadline,
                                                                std::move(task));
}

fpromise::promise<void, zx_status_t> UsbXhci::DeviceOffline(uint32_t slot) {
  GetTestHarness<EventRingHarness>()->RecordDeviceOffline(slot);
  return fpromise::make_error_promise<zx_status_t>(ZX_ERR_NOT_SUPPORTED);
}

void UsbXhci::Shutdown(zx_status_t status) {
  running_ = false;
  GetTestHarness<EventRingHarness>()->RecordShutdown(status);
}

// TransferRing Methods
zx_status_t TransferRing::Init(size_t page_size, const zx::bti& bti, EventRing* ring, bool is_32bit,
                               fdf::MmioBuffer* mmio, UsbXhci* hci) {
  fbl::AutoLock _(&mutex_);
  hci_ = hci;
  trbs_ = reinterpret_cast<TRB*>(kFakeTrbVirt);
  SetDequeueTrbLocked(trbs_);
  resynchronize_.store(false, std::memory_order_release);
  stalled_ = false;
  return ZX_OK;
}

zx_status_t TransferRing::HandleShortPacket(TRB* short_trb, size_t short_length, TRB** first_trb) {
  return hci_->GetTestHarness<EventRingHarness>()->HandleShortPacket(short_trb, short_length,
                                                                     first_trb);
}

fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> TransferRing::TakePendingTRBsUntil(TRB* end) {
  return hci_->GetTestHarness<EventRingHarness>()->TakePendingTRBsUntil(end);
}

fbl::DoublyLinkedList<std::unique_ptr<TRBContext>> TransferRing::TakePendingTRBs(
    bool advance_dequeue) {
  {
    fbl::AutoLock _(&mutex_);
    resynchronize_.store(false, std::memory_order_release);
    if (advance_dequeue) {
      SetDequeueTrbLocked(trbs_);
    }
  }
  auto* harness = hci_->GetTestHarness<EventRingHarness>();
  harness->RecordTakePendingTRBs(advance_dequeue);
  return harness->TakePendingTRBs();
}

TRB* TransferRing::PhysToVirt(zx_paddr_t paddr) {
  auto* harness = hci_->GetTestHarness<EventRingHarness>();
  harness->RecordPhysToVirt();
  if (paddr >= kFirstFakeCmdTrb && paddr < kFirstFakeCmdTrb + sizeof(TRB)) {
    auto* base = reinterpret_cast<uint8_t*>(harness->first_fake_cmd_trb());
    return reinterpret_cast<TRB*>(base + (paddr - kFirstFakeCmdTrb));
  }
  if (paddr == kSecondFakeCmdTrb) {
    return harness->second_fake_cmd_trb();
  }
  return (paddr == kFakeTrb) ? reinterpret_cast<TRB*>(kFakeTrbVirt) : nullptr;
}

zx_status_t TransferRing::CompleteTRB(TRB* trb, std::unique_ptr<TRBContext>* context) {
  return hci_->GetTestHarness<EventRingHarness>()->CompleteTRB(trb, context);
}

zx_status_t TransferRing::CompleteCommandTRB(TRB* trb, std::unique_ptr<TRBContext>* context) {
  return hci_->GetTestHarness<EventRingHarness>()->CompleteCommandTRB(trb, context);
}

zx_status_t TransferRing::DeinitIfActive() {
  fbl::AutoLock _(&mutex_);
  if (!trbs_) {
    return ZX_OK;
  }
  trbs_ = nullptr;
  SetDequeueTrbLocked(nullptr);
  resynchronize_.store(false, std::memory_order_release);
  return ZX_OK;
}

fpromise::promise<void, zx_status_t> EnumerateDevice(UsbXhci* hci, uint8_t port,
                                                     std::optional<HubInfo> hub_info) {
  auto harness = hci->GetTestHarness<EventRingHarness>();
  std::unique_ptr<Command> command = std::make_unique<Command>();
  fpromise::bridge<TRB*, zx_status_t> bridge;
  command->type = CommandType::EnumerateDevice;
  command->port = port;
  command->hub = hub_info;
  command->completer = std::move(bridge.completer);
  harness->AddCommand(std::move(command));
  return bridge.consumer.promise().discard_value();
}

TEST_F(EventRingHarness, ShortTransferTest) {
  InitSlot(1);
  TRB* start = trb();
  TRB trb;
  trb.ptr = kFakeTrb;
  Control::FromTRB(&trb).set_Type(Control::TransferEvent).ToTrb(&trb);
  TransferEvent* evt = static_cast<TransferEvent*>(&trb);
  evt->set_SlotID(1);
  evt->set_EndpointID(2);
  evt->set_CompletionCode(CommandCompletionEvent::ShortPacket);
  evt->set_TransferLength(kShortTransferLength0);
  AddTRB(trb);
  evt->set_TransferLength(kShortTransferLength1);
  AddTRB(trb);
  evt->set_CompletionCode(CommandCompletionEvent::Success);
  evt->set_TransferLength(kFinalTransferLength);
  AddTRB(trb);
  size_t index = 0;
  TRB* trb_list[2];
  size_t shorts[2];
  SetShortPacketHandler([&](TRB* short_trb, size_t short_length, usb_xhci::TRB** first_trb) {
    *first_trb = nullptr;
    trb_list[index] = short_trb;
    shorts[index] = short_length;
    index++;
    return ZX_OK;
  });
  auto ctx = AllocateContext();
  size_t transfer_len;
  zx_status_t transfer_status;
  ctx->trb = start;
  std::optional<TestRequest> request;
  AllocateRequest(&request, 1, zx_system_get_page_size() * 3, 5, [&](TestRequest request) {
    transfer_status = request.request()->response.status;
    transfer_len = request.request()->response.actual;
  });
  ctx->short_transfer_len = kShortTransferLength;
  ctx->request = Borrow(std::move(*request));
  AddContext(std::move(ctx));
  SetCompletion(reinterpret_cast<TRB*>(kFakeTrbVirt));
  Interrupt();
  ASSERT_OK(transfer_status);
  ASSERT_EQ(transfer_len, kShortTransferLength);
  ASSERT_EQ(shorts[0], kShortTransferLength0);
  ASSERT_EQ(shorts[1], kShortTransferLength1);
  ASSERT_EQ(trb_list[0], reinterpret_cast<TRB*>(kFakeTrbVirt));
  ASSERT_EQ(trb_list[1], reinterpret_cast<TRB*>(kFakeTrbVirt));
}

TEST_F(EventRingHarness, NormalStall) {
  InitSlot(1);
  TRB* start = trb();
  TRB trb;
  trb.ptr = kFakeTrb;
  Control::FromTRB(&trb).set_Type(Control::TransferEvent).ToTrb(&trb);
  TransferEvent* evt = static_cast<TransferEvent*>(&trb);
  evt->set_SlotID(1);
  evt->set_EndpointID(2);
  evt->set_CompletionCode(CommandCompletionEvent::StallError);
  evt->set_TransferLength(0);
  AddTRB(trb);
  auto ctx = AllocateContext();
  size_t transfer_len;
  zx_status_t transfer_status;
  ctx->trb = start;
  std::optional<TestRequest> request;
  AllocateRequest(&request, 1, zx_system_get_page_size() * 3, 5, [&](TestRequest request) {
    transfer_status = request.request()->response.status;
    transfer_len = request.request()->response.actual;
  });
  ctx->request = Borrow(std::move(*request));
  AddContext(std::move(ctx));

  auto trailing_ctx = AllocateContext();
  size_t trailing_len = 999;
  zx_status_t trailing_status = ZX_OK;
  trailing_ctx->trb = start;
  std::optional<TestRequest> trailing_request;
  ASSERT_OK(
      AllocateRequest(&trailing_request, 1, zx_system_get_page_size(), 5, [&](TestRequest req) {
        trailing_status = req.request()->response.status;
        trailing_len = req.request()->response.actual;
      }));
  ASSERT_TRUE(trailing_request.has_value());
  trailing_ctx->request = Borrow(std::move(*trailing_request));
  AddContext(std::move(trailing_ctx));

  SetCompletion(reinterpret_cast<TRB*>(kFakeTrbVirt));
  Interrupt();
  ASSERT_EQ(transfer_status, ZX_ERR_IO_REFUSED);
  ASSERT_EQ(transfer_len, 0UL);
  ASSERT_EQ(trailing_status, ZX_ERR_IO_REFUSED);
  ASSERT_EQ(trailing_len, 0UL);
  EXPECT_EQ(last_take_pending_advance_dequeue(), std::optional<bool>(true));
}

TEST_F(EventRingHarness, StallWithNullTrbPointerAndEmptyRequestContexts) {
  InitSlot(1);
  TRB* start = trb();

  // 1. StallError with null TRB pointer (erdp_virt_->ptr == 0, xHCI 1.2 Section 4.17.4) drains
  // queued TRBContexts via TakePendingTRBs() and safely ignores empty-request contexts.
  TRB null_ptr_stall{};
  null_ptr_stall.ptr = 0;
  Control::FromTRB(&null_ptr_stall).set_Type(Control::TransferEvent).ToTrb(&null_ptr_stall);
  auto* null_evt = static_cast<TransferEvent*>(&null_ptr_stall);
  null_evt->set_SlotID(1);
  null_evt->set_EndpointID(2);
  null_evt->set_CompletionCode(CommandCompletionEvent::StallError);
  null_evt->set_TransferLength(0);
  AddTRB(null_ptr_stall);

  auto empty_pending_ctx = AllocateContext();
  empty_pending_ctx->trb = start;
  AddContext(std::move(empty_pending_ctx));

  zx_status_t drained_status = ZX_OK;
  size_t drained_len = 999;
  std::optional<TestRequest> drained_req;
  ASSERT_OK(AllocateRequest(&drained_req, 1, zx_system_get_page_size(), 5, [&](TestRequest req) {
    drained_status = req.request()->response.status;
    drained_len = req.request()->response.actual;
  }));
  ASSERT_TRUE(drained_req.has_value());
  auto req_ctx = AllocateContext();
  req_ctx->trb = start;
  req_ctx->request = Borrow(std::move(*drained_req));
  AddContext(std::move(req_ctx));

  Interrupt();
  EXPECT_EQ(drained_status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(drained_len, 0u);
  EXPECT_FALSE(HasCommand());

  // 2. StallError with a non-null TRB pointer and an empty-request head TRBContext does not crash.
  TRB head_stall{};
  head_stall.ptr = kFakeTrb;
  Control::FromTRB(&head_stall).set_Type(Control::TransferEvent).ToTrb(&head_stall);
  auto* head_evt = static_cast<TransferEvent*>(&head_stall);
  head_evt->set_SlotID(1);
  head_evt->set_EndpointID(2);
  head_evt->set_CompletionCode(CommandCompletionEvent::StallError);
  head_evt->set_TransferLength(0);
  AddTRB(head_stall);

  auto empty_head_ctx = AllocateContext();
  empty_head_ctx->trb = start;
  AddContext(std::move(empty_head_ctx));
  SetCompletion(reinterpret_cast<TRB*>(kFakeTrbVirt));

  Interrupt();
  EXPECT_FALSE(HasCommand());
}

TEST_F(EventRingHarness, BadHubStallOnDtDeviceQualifier) {
  InitSlot(1);
  TRB* start = trb();
  TRB trb;
  trb.ptr = kFakeTrb;
  Control::FromTRB(&trb).set_Type(Control::TransferEvent).ToTrb(&trb);
  TransferEvent* evt = static_cast<TransferEvent*>(&trb);
  evt->set_SlotID(1);
  evt->set_EndpointID(2);
  evt->set_CompletionCode(CommandCompletionEvent::StallError);
  evt->set_TransferLength(0);
  AddTRB(trb);
  auto ctx = AllocateContext();
  size_t transfer_len;
  zx_status_t transfer_status;
  ctx->trb = start;
  std::optional<TestRequest> request;
  usb_device_qualifier_descriptor_t descriptor;
  AllocateRequest(&request, 1, sizeof(usb_device_qualifier_descriptor_t), 0,
                  [&](TestRequest request) {
                    transfer_status = request.request()->response.status;
                    transfer_len = request.request()->response.actual;
                    usb_device_qualifier_descriptor_t* result;
                    request.Mmap(reinterpret_cast<void**>(&result));
                    memcpy(&descriptor, result, sizeof(usb_device_qualifier_descriptor_t));
                  });
  request->request()->setup.b_request =
      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
  request->request()->setup.w_index = 0;
  request->request()->setup.w_value =
      usb_descriptor_w_value(fdescriptor::DescriptorType::kDeviceQualifier);
  request->request()->header.length = sizeof(usb_device_qualifier_descriptor_t);

  ctx->request = Borrow(std::move(*request));
  AddContext(std::move(ctx));
  SetCompletion(reinterpret_cast<TRB*>(kFakeTrbVirt));
  Interrupt();
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->type, CommandType::ResetEndpoint);
  ASSERT_EQ(cmd->endpoint, 0UL);
  ASSERT_EQ(cmd->device_id, 1UL);
  EXPECT_EQ(cmd->expected_state.get(), driver_test().driver()->GetDeviceState(0).get());
  cmd->completer.complete_ok(nullptr);
  Interrupt();

  ASSERT_EQ(transfer_status, ZX_OK);
  ASSERT_EQ(transfer_len, sizeof(usb_device_qualifier_descriptor_t));
  ASSERT_EQ(descriptor.b_device_protocol, 0);
}

TEST_F(EventRingHarness, BadHubStallOnDtDeviceQualifierShortLength) {
  InitSlot(1);
  TRB* start = trb();
  TRB trb;
  trb.ptr = kFakeTrb;
  Control::FromTRB(&trb).set_Type(Control::TransferEvent).ToTrb(&trb);
  TransferEvent* evt = static_cast<TransferEvent*>(&trb);
  evt->set_SlotID(1);
  evt->set_EndpointID(2);
  evt->set_CompletionCode(CommandCompletionEvent::StallError);
  evt->set_TransferLength(0);
  AddTRB(trb);
  auto ctx = AllocateContext();
  size_t transfer_len;
  zx_status_t transfer_status;
  ctx->trb = start;
  std::optional<TestRequest> request;
  AllocateRequest(&request, 1, sizeof(usb_device_qualifier_descriptor_t), 0,
                  [&](TestRequest request) {
                    transfer_status = request.request()->response.status;
                    transfer_len = request.request()->response.actual;
                  });
  request->request()->setup.b_request =
      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
  request->request()->setup.w_index = 0;
  request->request()->setup.w_value =
      usb_descriptor_w_value(fdescriptor::DescriptorType::kDeviceQualifier);
  request->request()->header.length =
      8;  // Short length (8 < sizeof(usb_device_qualifier_descriptor_t))

  ctx->request = Borrow(std::move(*request));
  AddContext(std::move(ctx));
  SetCompletion(reinterpret_cast<TRB*>(kFakeTrbVirt));
  Interrupt();

  ASSERT_EQ(transfer_status, ZX_ERR_IO_REFUSED);
  ASSERT_EQ(transfer_len, 0UL);
}

TEST_F(EventRingHarness, USB2DeviceAttach) {
  ConnectDevice();
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(PortResetPending());
  ASSERT_FALSE(HasCommand());
  LinkUp();
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->port, kPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
  ASSERT_FALSE(cmd->hub);
}

TEST_F(EventRingHarness, USB2DeviceAttachBadStateTransition) {
  ConnectDevice();
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(PortResetPending());
  ASSERT_FALSE(HasCommand());
  LinkUp();
  MakeQuantumPort();
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_FALSE(HasCommand());
  LinkUp();
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->port, kPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
  ASSERT_FALSE(cmd->hub);
}

TEST_F(EventRingHarness, Usb3DeviceAttach) {
  ConnectDevice();
  LinkUp();
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->port, kPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
  ASSERT_FALSE(cmd->hub);
}

namespace {

TEST_F(EventRingHarness, Usb2DeviceAttachNonPollingPortSpeed) {
  ConnectDevice();
  // Simulate controller where PLS does not transition through Polling (e.g. RxDetect),
  // but PortSpeed indicates USB 2.0 (speed 3 = High Speed).
  port_sc().set_PLS(PORTSC::RxDetect);
  port_sc().set_PortSpeed(3);
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(PortResetPending());
  ASSERT_FALSE(HasCommand());
  LinkUp();
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->port, kPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
  ASSERT_FALSE(cmd->hub);
}

TEST_F(EventRingHarness, HandleIRQClearsEhbWhenNoTrbsProcessed) {
  // Trigger HandleIRQ without queuing any event TRBs.
  // When processed_trbs == 0, ERDP is written with EHB=1 to clear Event Handler Busy
  // and acknowledge to the controller that the event ring was checked.
  Interrupt();
  EXPECT_TRUE(last_erdp().EHB());
}

TEST_F(EventRingHarness, Ring0BringupFailsWhenNotRunning) {
  driver_test().driver()->SetRunningForTesting(false);
  driver_test().driver()->SignalBringupForTesting();
  EXPECT_STATUS(Ring0Bringup(), ZX_ERR_BAD_STATE);
}

TEST_F(EventRingHarness, DestroyWithPendingPortStatusChangeWait) {
  ConnectDevice();
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(PortResetPending());
  ASSERT_FALSE(HasCommand());
}

TEST_F(EventRingHarness, ClearPendingPortStatusChangesAbortsWait) {
  ConnectDevice();
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(PortResetPending());
  ASSERT_FALSE(HasCommand());
  event_ring()->ClearPendingPortStatusChanges();
  fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
  EXPECT_FALSE(driver_test().driver()->GetPortState(kPortNo).wait_for_port_status_change_);
}

TEST_F(EventRingHarness, PortStatusChangeEventInvalidPortIdIgnored) {
  ConnectDevice();
  // PortID 0 (underflow) and PortID > GetPortCount() (32 in test harness) should be ignored
  // without crashing or scheduling enumeration.
  InsertPortStatusChangeEvent(0);
  InsertPortStatusChangeEvent(33);
  InsertPortStatusChangeEvent(255);
  InsertPortStatusChangeEvent(kPortNo);
  Interrupt();
  EXPECT_TRUE(PortResetPending());
  EXPECT_FALSE(HasCommand());
}

TEST_F(EventRingHarness, TransferEventInvalidSlotIdIgnored) {
  InitSlot(1);
  // SlotID 0 (underflow) and SlotID > max_slots_ (32 in test harness) should be ignored
  // without out-of-bounds access or crashing.
  for (uint8_t invalid_slot_id : {uint8_t{0}, uint8_t{33}, uint8_t{200}, uint8_t{255}}) {
    TRB trb;
    trb.ptr = kFakeTrb;
    Control::FromTRB(&trb).set_Type(Control::TransferEvent).ToTrb(&trb);
    auto* evt = static_cast<TransferEvent*>(&trb);
    evt->set_SlotID(invalid_slot_id);
    evt->set_EndpointID(2);
    evt->set_CompletionCode(CommandCompletionEvent::Success);
    evt->set_TransferLength(kFinalTransferLength);
    AddTRB(trb);
  }
  Interrupt();
  EXPECT_FALSE(HasCommand());
}

TEST_F(EventRingHarness, TransferEventUninitializedEndpointIgnored) {
  auto state = fbl::MakeRefCounted<DeviceState>(0, driver_test().driver());
  {
    fbl::AutoLock _(&state->transaction_lock());
    state->SetDeviceInformation(1, 1, std::nullopt);
    ASSERT_EQ(state->TryGetEndpoint(2), nullptr);
  }
  driver_test().driver()->SetDeviceState(0, state);

  TRB trb;
  trb.ptr = kFakeTrb;
  Control::FromTRB(&trb).set_Type(Control::TransferEvent).ToTrb(&trb);
  auto* evt = static_cast<TransferEvent*>(&trb);
  evt->set_SlotID(1);
  evt->set_EndpointID(4);  // Maps to non-EP0 index 2 (DCI 4).
  evt->set_CompletionCode(CommandCompletionEvent::Success);
  evt->set_TransferLength(kFinalTransferLength);
  AddTRB(trb);
  Interrupt();

  EXPECT_FALSE(HasCommand());
  fbl::AutoLock _(&state->transaction_lock());
  EXPECT_EQ(state->TryGetEndpoint(2), nullptr);
}

TEST_F(EventRingHarness, TransferEventInactiveEndpointIgnored) {
  InitSlot(1);
  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);
  {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_TRUE(state->GetEndpoint().transfer_ring().active());
    ASSERT_TRUE(state->GetEndpoint(0).transfer_ring().active());
    ASSERT_OK(state->GetEndpoint().transfer_ring().DeinitIfActive());
    ASSERT_OK(state->GetEndpoint(0).transfer_ring().DeinitIfActive());
    ASSERT_FALSE(state->GetEndpoint().transfer_ring().active());
    ASSERT_FALSE(state->GetEndpoint(0).transfer_ring().active());
  }

  bool short_packet_called = false;
  SetShortPacketHandler([&](TRB*, size_t, usb_xhci::TRB**) {
    short_packet_called = true;
    return ZX_ERR_BAD_STATE;
  });

  // Deliver ShortPacket and StallError to both inactive EP0 (DCI 1) and an
  // already-constructed but deactivated non-EP0 endpoint (DCI 2).
  for (uint8_t dci : {uint8_t{1}, uint8_t{2}}) {
    for (uint8_t code : {CommandCompletionEvent::ShortPacket, CommandCompletionEvent::StallError}) {
      TRB trb;
      trb.ptr = kFakeTrb;
      Control::FromTRB(&trb).set_Type(Control::TransferEvent).ToTrb(&trb);
      auto* evt = static_cast<TransferEvent*>(&trb);
      evt->set_SlotID(1);
      evt->set_EndpointID(dci);
      evt->set_CompletionCode(code);
      evt->set_TransferLength(kFinalTransferLength);
      AddTRB(trb);
    }
  }
  Interrupt();

  EXPECT_FALSE(short_packet_called);
  EXPECT_FALSE(HasCommand());
  fbl::AutoLock _(&state->transaction_lock());
  EXPECT_FALSE(state->GetEndpoint().transfer_ring().stalled());
  EXPECT_FALSE(state->GetEndpoint(0).transfer_ring().stalled());
}

TEST_F(EventRingHarness, Ring0BringupUsb2PortResetWithEarlyCscEvent) {
  port_sc()
      .set_CCS(true)
      .set_PED(false)
      .set_PR(false)
      .set_PLS(PORTSC::Polling)
      .set_PortSpeed(1)
      .set_CSC(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  ASSERT_TRUE(PortResetPending());
  EXPECT_FALSE(port_sc().CSC());
  EXPECT_EQ(port_sc_write_count(), 1UL);
  ASSERT_FALSE(HasCommand());
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    EXPECT_TRUE(driver_test().driver()->GetPortState(kPortNo).wait_for_port_status_change_);
  }

  // An already-queued CSC=1 PortStatusChangeEvent TRB arrives while the USB 2.0 port reset is
  // still in progress (PED=0, PR=1). Even if the controller transiently reports PLS=U0 while
  // PR=1, it must not enumerate prematurely or drop the port status change wait.
  port_sc().set_PLS(PORTSC::U0);
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_FALSE(HasCommand());
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    EXPECT_TRUE(driver_test().driver()->GetPortState(kPortNo).wait_for_port_status_change_);
  }

  // Complete the USB 2.0 port reset (PR=0, PED=1, PLS=U0, PRC=1).
  port_sc().set_PR(false).set_PED(true).set_PLS(PORTSC::U0).set_PRC(true);
  InsertPortStatusChangeEvent();
  Interrupt();
  EXPECT_FALSE(port_sc().PRC());
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->port, kPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
  ASSERT_FALSE(cmd->hub);
}

TEST_F(EventRingHarness, Ring0BringupUsb2PortResetCompletesViaPollingWithoutEventTrb) {
  port_sc()
      .set_CCS(true)
      .set_PED(false)
      .set_PR(false)
      .set_PLS(PORTSC::Polling)
      .set_PortSpeed(3)
      .set_CSC(true);
  SetPortScWriteHook([this](const PORTSC& written) {
    if (written.PR()) {
      port_sc().set_PR(false).set_PED(true).set_PLS(PORTSC::U0).set_PRC(true);
    }
  });
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  EXPECT_FALSE(port_sc().CSC());
  EXPECT_FALSE(port_sc().PRC());
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->port, kPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
  ASSERT_FALSE(cmd->hub);
}

TEST_F(EventRingHarness, Ring0BringupUsb2PortResetCompletesAfterMultiplePolls) {
  port_sc()
      .set_CCS(true)
      .set_PED(false)
      .set_PR(false)
      .set_PLS(PORTSC::Polling)
      .set_PortSpeed(3)
      .set_CSC(true);
  // The port reset only completes after several PORTSC polls, and the controller never emits a
  // Port Status Change Event TRB for it.
  constexpr size_t kReadsBeforeResetCompletes = 10;
  SetPortScReadHook([this]() {
    if (port_sc_read_count() == kReadsBeforeResetCompletes) {
      port_sc().set_PR(false).set_PED(true).set_PLS(PORTSC::U0).set_PRC(true);
    }
  });
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  EXPECT_GE(port_sc_read_count(), kReadsBeforeResetCompletes);
  EXPECT_FALSE(port_sc().PRC());
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->port, kPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
  ASSERT_FALSE(cmd->hub);
}

TEST_F(EventRingHarness, Ring0BringupUsb2PortStatusChangePollIsBounded) {
  port_sc()
      .set_CCS(true)
      .set_PED(false)
      .set_PR(false)
      .set_PLS(PORTSC::Polling)
      .set_PortSpeed(3)
      .set_CSC(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  // The port reset never completes: polling stops after a bounded number of attempts (the fake
  // Timeout() resolves immediately) while the wait stays armed for a Port Status Change Event TRB.
  ASSERT_TRUE(PortResetPending());
  ASSERT_FALSE(HasCommand());
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    EXPECT_TRUE(driver_test().driver()->GetPortState(kPortNo).wait_for_port_status_change_);
  }
  EXPECT_LT(port_sc_read_count(), 200UL);

  port_sc().set_PR(false).set_PED(true).set_PLS(PORTSC::U0).set_PRC(true);
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->port, kPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
}

TEST_F(EventRingHarness, Ring0BringupUsb2FailedPortResetDoesNotKeepWaiting) {
  port_sc()
      .set_CCS(true)
      .set_PED(false)
      .set_PR(false)
      .set_PLS(PORTSC::Polling)
      .set_PortSpeed(3)
      .set_CSC(true);
  // The port reset completes (PR=0, PRC=1) but the port stays disabled (PED=0).
  SetPortScWriteHook([this](const PORTSC& written) {
    if (written.PR()) {
      port_sc().set_PR(false).set_PED(false).set_PRC(true);
    }
  });
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  EXPECT_FALSE(port_sc().PRC());
  EXPECT_FALSE(HasCommand());
  // No wait may stay armed for a reset that is no longer in progress, otherwise the enumeration
  // queue would be blocked for every port.
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    EXPECT_FALSE(driver_test().driver()->GetPortState(kPortNo).wait_for_port_status_change_);
  }

  // A later port status change on another port is still processed.
  second_port_sc().set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
  InsertPortStatusChangeEvent(kSecondPortNo);
  Interrupt();
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->port, kSecondPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
}

TEST_F(EventRingHarness, Ring0BringupContinuesScanAfterIoNotPresent) {
  // Two SuperSpeed devices already have their links up when Ring0Bringup() runs.
  port_sc().set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
  second_port_sc().set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->port, kPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
  ASSERT_FALSE(HasCommand());

  // The first device is unplugged during enumeration. The scan must still reach the second port.
  cmd->completer.complete_error(ZX_ERR_IO_NOT_PRESENT);
  event_ring()->RunUntilIdle();
  ASSERT_TRUE(HasCommand());
  cmd = GetCommand();
  ASSERT_EQ(cmd->port, kSecondPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
}

TEST_F(EventRingHarness, Ring0BringupStopsScanWhenControllerNotRunning) {
  // Two SuperSpeed devices already have their links up when Ring0Bringup() runs.
  port_sc().set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
  second_port_sc().set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->port, kPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
  ASSERT_FALSE(HasCommand());

  // Controller teardown starts while the first port's enumeration is in flight and aborts the
  // pending command with ZX_ERR_IO_NOT_PRESENT. The scan must stop instead of starting enumeration
  // on later ports.
  driver_test().driver()->SetRunningForTesting(false);
  cmd->completer.complete_error(ZX_ERR_IO_NOT_PRESENT);
  event_ring()->RunUntilIdle();
  EXPECT_FALSE(HasCommand());
}

TEST_F(EventRingHarness, Ring0BringupStopsScanAfterSuccessWhenControllerNotRunning) {
  // Two SuperSpeed devices already have their links up when Ring0Bringup() runs.
  port_sc().set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
  second_port_sc().set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->port, kPortNo);
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
  ASSERT_FALSE(HasCommand());

  // Even if the in-flight port operation completes with ZX_OK just as the controller stops, the
  // scan must halt instead of advancing to later ports.
  driver_test().driver()->SetRunningForTesting(false);
  cmd->completer.complete_ok(nullptr);
  event_ring()->RunUntilIdle();
  EXPECT_FALSE(HasCommand());
}

class StallEventHandler : public fidl::SyncEventHandler<fuchsia_hardware_usb_endpoint::Endpoint> {
 public:
  void OnCompletion(
      fidl::Event<fuchsia_hardware_usb_endpoint::Endpoint::OnCompletion>& event) override {
    completions = std::move(event.completion());
  }

  std::vector<fuchsia_hardware_usb_endpoint::Completion> completions;
};

TEST_F(EventRingHarness, FidlRequestStallCompletesWithIoRefused) {
  InitSlot(1);
  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);

  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  TRB* expected_trb = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_OK(state->GetEndpoint(0).Connect(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                            std::move(endpoints.server), state));
    expected_trb = state->GetEndpoint(0).transfer_ring().PhysToVirt(kFakeTrb);
  }

  TRB* start = trb();
  TRB stall_trb{};
  stall_trb.ptr = kFakeTrb;
  Control::FromTRB(&stall_trb).set_Type(Control::TransferEvent).ToTrb(&stall_trb);
  auto* evt = static_cast<TransferEvent*>(&stall_trb);
  evt->set_SlotID(1);
  evt->set_EndpointID(2);
  evt->set_CompletionCode(CommandCompletionEvent::StallError);
  evt->set_TransferLength(0);
  AddTRB(stall_trb);

  usb::FidlRequest fidl_req(usb::EndpointType::BULK);
  fidl_req->defer_completion() = false;

  auto ctx = AllocateContext();
  ctx->trb = start;
  ctx->request.emplace(std::move(fidl_req));
  AddContext(std::move(ctx));
  SetCompletion(expected_trb);

  Interrupt();

  StallEventHandler handler;
  ASSERT_TRUE(handler.HandleOneEvent(endpoints.client).ok());
  ASSERT_EQ(handler.completions.size(), 1u);
  EXPECT_EQ(handler.completions[0].status(), ZX_ERR_IO_REFUSED);
  EXPECT_EQ(handler.completions[0].transfer_size(), 0u);
  EXPECT_FALSE(HasCommand());
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_TRUE(state->GetEndpoint(0).transfer_ring().stalled());
  }

  endpoints.client.reset();
  driver_test().runtime().RunUntilIdle();
}

TEST_F(EventRingHarness, FidlControlRequestStallCompletesWithIoRefused) {
  InitSlot(1);
  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);

  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  TRB* expected_trb = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_OK(state->GetEndpoint().Init(nullptr, nullptr));
    ASSERT_OK(state->GetEndpoint().Connect(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                           std::move(endpoints.server), state));
    expected_trb = state->GetEndpoint().transfer_ring().PhysToVirt(kFakeTrb);
  }

  TRB* start = trb();
  TRB stall_trb{};
  stall_trb.ptr = kFakeTrb;
  Control::FromTRB(&stall_trb).set_Type(Control::TransferEvent).ToTrb(&stall_trb);
  auto* evt = static_cast<TransferEvent*>(&stall_trb);
  evt->set_SlotID(1);
  evt->set_EndpointID(1);
  evt->set_CompletionCode(CommandCompletionEvent::StallError);
  evt->set_TransferLength(0);
  AddTRB(stall_trb);

  usb::FidlRequest fidl_req(usb::EndpointType::CONTROL);
  fidl_req->defer_completion() = false;
  fidl_req->information()->control()->setup(
      fdescriptor::UsbSetup()
          .bm_request_type(kStandardDeviceIn)
          .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
          .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDeviceQualifier))
          .w_index(0)
          .w_length(sizeof(usb_device_qualifier_descriptor_t)));

  auto ctx = AllocateContext();
  ctx->trb = start;
  ctx->request.emplace(std::move(fidl_req));
  AddContext(std::move(ctx));
  SetCompletion(expected_trb);

  Interrupt();

  StallEventHandler handler;
  ASSERT_TRUE(handler.HandleOneEvent(endpoints.client).ok());
  ASSERT_EQ(handler.completions.size(), 1u);
  EXPECT_EQ(handler.completions[0].status(), ZX_ERR_IO_REFUSED);
  EXPECT_EQ(handler.completions[0].transfer_size(), 0u);
  EXPECT_FALSE(HasCommand());
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_TRUE(state->GetEndpoint().transfer_ring().stalled());
  }

  endpoints.client.reset();
  driver_test().runtime().RunUntilIdle();
}

TEST_F(EventRingHarness, ControlCompletionClampsActualLengthToWLength) {
  InitSlot(1);
  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);

  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  TRB* expected_trb = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_OK(state->GetEndpoint().Init(nullptr, nullptr));
    ASSERT_OK(state->GetEndpoint().Connect(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                           std::move(endpoints.server), state));
    expected_trb = state->GetEndpoint().transfer_ring().PhysToVirt(kFakeTrb);
  }
  SetCompletion(expected_trb);

  auto enqueue_ep0_event = [&](uint32_t completion_code, uint32_t transfer_length) {
    TRB event_trb{};
    event_trb.ptr = kFakeTrb;
    Control::FromTRB(&event_trb).set_Type(Control::TransferEvent).ToTrb(&event_trb);
    auto* evt = static_cast<TransferEvent*>(&event_trb);
    evt->set_SlotID(1);
    evt->set_EndpointID(1);
    evt->set_CompletionCode(completion_code);
    evt->set_TransferLength(transfer_length);
    AddTRB(event_trb);
  };

  // 1. Banjo normal completion with req.length() > w_length reports w_length.
  {
    SCOPED_TRACE("Banjo oversized buffer with non-zero w_length");
    enqueue_ep0_event(CommandCompletionEvent::Success, 0);
    zx_status_t status = ZX_ERR_INTERNAL;
    size_t actual = 999;
    std::optional<TestRequest> request;
    ASSERT_OK(AllocateRequest(&request, 1, 256, 0, [&](TestRequest req) {
      status = req.request()->response.status;
      actual = req.request()->response.actual;
    }));
    request->request()->setup.w_length = 64;
    auto ctx = AllocateContext();
    ctx->trb = trb();
    ctx->request = Borrow(std::move(*request));
    AddContext(std::move(ctx));
    Interrupt();
    EXPECT_OK(status);
    EXPECT_EQ(actual, 64u);
  }

  // 2. Banjo normal completion with w_length == 0 and req.length() > 0 reports 0.
  {
    SCOPED_TRACE("Banjo oversized buffer with zero w_length");
    enqueue_ep0_event(CommandCompletionEvent::Success, 0);
    zx_status_t status = ZX_ERR_INTERNAL;
    size_t actual = 999;
    std::optional<TestRequest> request;
    ASSERT_OK(AllocateRequest(&request, 1, 256, 0, [&](TestRequest req) {
      status = req.request()->response.status;
      actual = req.request()->response.actual;
    }));
    request->request()->setup.w_length = 0;
    auto ctx = AllocateContext();
    ctx->trb = trb();
    ctx->request = Borrow(std::move(*request));
    AddContext(std::move(ctx));
    Interrupt();
    EXPECT_OK(status);
    EXPECT_EQ(actual, 0u);
  }

  // 3. Banjo short packet on an oversized buffer reports exact short_transfer_len (< w_length).
  {
    SCOPED_TRACE("Banjo short packet with oversized buffer");
    constexpr uint32_t kWLength = 64;
    constexpr uint32_t kResidual = 40;
    enqueue_ep0_event(CommandCompletionEvent::ShortPacket, kResidual);
    enqueue_ep0_event(CommandCompletionEvent::Success, 0);
    zx_status_t status = ZX_ERR_INTERNAL;
    size_t actual = 999;
    std::optional<TestRequest> request;
    ASSERT_OK(AllocateRequest(&request, 1, 256, 0, [&](TestRequest req) {
      status = req.request()->response.status;
      actual = req.request()->response.actual;
    }));
    request->request()->setup.w_length = kWLength;
    auto ctx = AllocateContext();
    TRBContext* raw_ctx = ctx.get();
    ctx->trb = trb();
    ctx->request = Borrow(std::move(*request));
    AddContext(std::move(ctx));
    size_t recorded_residual = 0;
    SetShortPacketHandler([&](TRB* /*short_trb*/, size_t short_length, TRB** last_trb) {
      recorded_residual = short_length;
      raw_ctx->short_transfer_len = kWLength - short_length;
      *last_trb = nullptr;  // Defer completion until the Status stage Success event.
      return ZX_OK;
    });
    Interrupt();
    EXPECT_EQ(recorded_residual, kResidual);
    EXPECT_OK(status);
    EXPECT_EQ(actual, kWLength - kResidual);
    SetShortPacketHandler([](TRB*, size_t, TRB**) { return ZX_ERR_INTERNAL; });
  }

  // 4. Banjo short packet whose recorded short_transfer_len exceeds w_length still clamps to
  // w_length.
  {
    SCOPED_TRACE("Banjo short packet clamped to w_length");
    enqueue_ep0_event(CommandCompletionEvent::Success, 0);
    zx_status_t status = ZX_ERR_INTERNAL;
    size_t actual = 999;
    std::optional<TestRequest> request;
    ASSERT_OK(AllocateRequest(&request, 1, 256, 0, [&](TestRequest req) {
      status = req.request()->response.status;
      actual = req.request()->response.actual;
    }));
    request->request()->setup.w_length = 64;
    auto ctx = AllocateContext();
    ctx->trb = trb();
    ctx->short_transfer_len = 80;
    ctx->request = Borrow(std::move(*request));
    AddContext(std::move(ctx));
    Interrupt();
    EXPECT_OK(status);
    EXPECT_EQ(actual, 64u);
  }

  class AsyncCompletionHandler
      : public fidl::AsyncEventHandler<fuchsia_hardware_usb_endpoint::Endpoint> {
   public:
    void OnCompletion(
        fidl::Event<fuchsia_hardware_usb_endpoint::Endpoint::OnCompletion>& event) override {
      for (auto& c : event.completion()) {
        completions.push_back(std::move(c));
      }
    }

    std::vector<fuchsia_hardware_usb_endpoint::Completion> completions;
  };

  ASSERT_FALSE(driver_test().driver()->HasCoherentCache());
  AsyncCompletionHandler event_handler;
  fidl::Client<fuchsia_hardware_usb_endpoint::Endpoint> fidl_client(
      std::move(endpoints.client), fdf::Dispatcher::GetCurrent()->async_dispatcher(),
      &event_handler);
  {
    std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> vmo_info;
    vmo_info.emplace_back(
        std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(1).size(zx_system_get_page_size())));
    bool registered = false;
    fidl_client->RegisterVmos({std::move(vmo_info)})
        .ThenExactlyOnce(
            [&](fidl::Result<fuchsia_hardware_usb_endpoint::Endpoint::RegisterVmos>& result) {
              ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
              ASSERT_EQ(result->vmos().size(), 1u);
              EXPECT_EQ(result->vmos()[0].id(), 1u);
              registered = true;
            });
    driver_test().runtime().RunUntilIdle();
    ASSERT_TRUE(registered);
  }
  {
    fbl::AutoLock _(&state->transaction_lock());
    auto mapped = state->GetEndpoint().GetMapped(1);
    ASSERT_OK(mapped.status_value());
    EXPECT_NE(mapped->addr, 0u);
  }

  // 5. FIDL normal completion with req.length() > w_length reports w_length on non-coherent cache.
  {
    SCOPED_TRACE("FIDL oversized buffer with non-zero w_length");
    event_handler.completions.clear();
    enqueue_ep0_event(CommandCompletionEvent::Success, 0);
    usb::FidlRequest fidl_req(usb::EndpointType::CONTROL);
    fidl_req->defer_completion() = false;
    fidl_req->information()->control()->setup(
        fdescriptor::UsbSetup()
            .bm_request_type(kStandardDeviceIn)
            .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
            .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
            .w_length(64));
    fidl_req->data().emplace().emplace_back().offset(0).size(256).vmo_id(1);
    auto ctx = AllocateContext();
    ctx->trb = trb();
    ctx->request.emplace(std::move(fidl_req));
    AddContext(std::move(ctx));
    Interrupt();
    driver_test().runtime().RunUntilIdle();

    ASSERT_EQ(event_handler.completions.size(), 1u);
    EXPECT_EQ(event_handler.completions[0].status(), ZX_OK);
    EXPECT_EQ(event_handler.completions[0].transfer_size(), 64u);
  }

  // 6. FIDL normal completion with w_length == 0 and req.length() > 0 reports 0 (and skips cache
  // flush on non-coherent paths because length == 0).
  {
    SCOPED_TRACE("FIDL oversized buffer with zero w_length");
    event_handler.completions.clear();
    enqueue_ep0_event(CommandCompletionEvent::Success, 0);
    usb::FidlRequest fidl_req(usb::EndpointType::CONTROL);
    fidl_req->defer_completion() = false;
    fidl_req->information()->control()->setup(
        fdescriptor::UsbSetup()
            .bm_request_type(kStandardDeviceOut)
            .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration))
            .w_value(1)
            .w_length(0));
    fidl_req->data().emplace().emplace_back().offset(0).size(256).vmo_id(1);
    auto ctx = AllocateContext();
    ctx->trb = trb();
    ctx->request.emplace(std::move(fidl_req));
    AddContext(std::move(ctx));
    Interrupt();
    driver_test().runtime().RunUntilIdle();

    ASSERT_EQ(event_handler.completions.size(), 1u);
    EXPECT_EQ(event_handler.completions[0].status(), ZX_OK);
    EXPECT_EQ(event_handler.completions[0].transfer_size(), 0u);
  }

  // 7. FIDL short packet on an oversized buffer reports exact short_transfer_len (< w_length) on
  // non-coherent cache.
  {
    SCOPED_TRACE("FIDL short packet with oversized buffer");
    constexpr uint32_t kWLength = 64;
    constexpr uint32_t kResidual = 40;
    event_handler.completions.clear();
    enqueue_ep0_event(CommandCompletionEvent::ShortPacket, kResidual);
    enqueue_ep0_event(CommandCompletionEvent::Success, 0);
    usb::FidlRequest fidl_req(usb::EndpointType::CONTROL);
    fidl_req->defer_completion() = false;
    fidl_req->information()->control()->setup(
        fdescriptor::UsbSetup()
            .bm_request_type(kStandardDeviceIn)
            .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
            .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
            .w_length(kWLength));
    fidl_req->data().emplace().emplace_back().offset(0).size(256).vmo_id(1);
    auto ctx = AllocateContext();
    TRBContext* raw_ctx = ctx.get();
    ctx->trb = trb();
    ctx->request.emplace(std::move(fidl_req));
    AddContext(std::move(ctx));
    size_t recorded_residual = 0;
    auto restore_short_handler = fit::defer(
        [&] { SetShortPacketHandler([](TRB*, size_t, TRB**) { return ZX_ERR_INTERNAL; }); });
    SetShortPacketHandler([&](TRB* /*short_trb*/, size_t short_length, TRB** last_trb) {
      recorded_residual = short_length;
      raw_ctx->short_transfer_len = kWLength - short_length;
      *last_trb = nullptr;  // Defer completion until the Status stage Success event.
      return ZX_OK;
    });
    Interrupt();
    driver_test().runtime().RunUntilIdle();

    EXPECT_EQ(recorded_residual, kResidual);
    ASSERT_EQ(event_handler.completions.size(), 1u);
    EXPECT_EQ(event_handler.completions[0].status(), ZX_OK);
    EXPECT_EQ(event_handler.completions[0].transfer_size(), kWLength - kResidual);
  }

  // 8. FIDL short packet whose recorded short_transfer_len exceeds w_length clamps to w_length on
  // non-coherent cache.
  {
    SCOPED_TRACE("FIDL short packet clamped to w_length");
    event_handler.completions.clear();
    enqueue_ep0_event(CommandCompletionEvent::Success, 0);
    usb::FidlRequest fidl_req(usb::EndpointType::CONTROL);
    fidl_req->defer_completion() = false;
    fidl_req->information()->control()->setup(
        fdescriptor::UsbSetup()
            .bm_request_type(kStandardDeviceIn)
            .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
            .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
            .w_length(64));
    fidl_req->data().emplace().emplace_back().offset(0).size(256).vmo_id(1);
    auto ctx = AllocateContext();
    ctx->trb = trb();
    ctx->short_transfer_len = 80;
    ctx->request.emplace(std::move(fidl_req));
    AddContext(std::move(ctx));
    Interrupt();
    driver_test().runtime().RunUntilIdle();

    ASSERT_EQ(event_handler.completions.size(), 1u);
    EXPECT_EQ(event_handler.completions[0].status(), ZX_OK);
    EXPECT_EQ(event_handler.completions[0].transfer_size(), 64u);
  }

  fidl_client = {};
  driver_test().runtime().RunUntilIdle();
}

TEST_F(EventRingHarness, MissedServiceErrorOnAlreadyDrainedRingDoesNotCrash) {
  InitSlot(1);
  ASSERT_FALSE(driver_test().driver()->IsHaltedOrStopping());

  // Ring has no pending contexts (already drained by AbortPendingCommands / DrainPendingOnce).
  TRB missed_trb{};
  Control::FromTRB(&missed_trb).set_Type(Control::TransferEvent).ToTrb(&missed_trb);
  auto* evt = static_cast<TransferEvent*>(&missed_trb);
  evt->set_SlotID(1);
  evt->set_EndpointID(2);
  evt->set_CompletionCode(CommandCompletionEvent::MissedServiceError);
  AddTRB(missed_trb);

  Interrupt();
  EXPECT_FALSE(shutdown_called());
  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);
  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_FALSE(state->GetEndpoint(0).transfer_ring().resynchronize());
  }
}

TEST_F(EventRingHarness, ShortPacketOnAlreadyDrainedRingWhenHaltedOrDisconnectingDoesNotCrash) {
  InitSlot(1);
  InitSlot(2);
  auto state1 = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state1);
  {
    fbl::AutoLock _(&state1->transaction_lock());
    state1->Disconnect();
  }

  // Case 1: Controller is running (!IsHaltedOrStopping()), slot 1 is disconnecting, ring is empty.
  ASSERT_FALSE(driver_test().driver()->IsHaltedOrStopping());
  TRB short_trb{};
  short_trb.ptr = kFakeTrb;
  Control::FromTRB(&short_trb).set_Type(Control::TransferEvent).ToTrb(&short_trb);
  auto* short_evt = static_cast<TransferEvent*>(&short_trb);
  short_evt->set_SlotID(1);
  short_evt->set_EndpointID(2);
  short_evt->set_CompletionCode(CommandCompletionEvent::ShortPacket);
  short_evt->set_TransferLength(4);
  AddTRB(short_trb);

  TRB success_trb{};
  success_trb.ptr = kFakeTrb;
  Control::FromTRB(&success_trb).set_Type(Control::TransferEvent).ToTrb(&success_trb);
  auto* success_evt = static_cast<TransferEvent*>(&success_trb);
  success_evt->set_SlotID(1);
  success_evt->set_EndpointID(2);
  success_evt->set_CompletionCode(CommandCompletionEvent::Success);
  AddTRB(success_trb);

  Interrupt();
  EXPECT_FALSE(shutdown_called());

  // Case 2: Controller halted (USBSTS.HCH = 1) while running_ == true and slot 2 is NOT
  // disconnecting (modeling concurrent AbortPendingCommands() while an interrupter drains
  // already-queued Transfer Events and Command Completion Events).
  SetControllerHalted(true);
  ASSERT_TRUE(driver_test().driver()->Running());
  ASSERT_TRUE(driver_test().driver()->IsHaltedOrStopping());

  short_evt->set_SlotID(2);
  AddTRB(short_trb);

  TRB cmd_trb{};
  cmd_trb.ptr = kFakeTrb;
  Control::FromTRB(&cmd_trb).set_Type(Control::CommandCompletionEvent).ToTrb(&cmd_trb);
  auto* cmd_evt = static_cast<CommandCompletionEvent*>(&cmd_trb);
  cmd_evt->set_CompletionCode(CommandCompletionEvent::Success);
  AddTRB(cmd_trb);

  Interrupt();
  EXPECT_FALSE(shutdown_called());
}

TEST_F(EventRingHarness, ScheduleTaskIgnoresBadStateWhenNotRunning) {
  driver_test().driver()->SetRunningForTesting(false);
  event_ring()->ScheduleTask(fpromise::make_error_promise<zx_status_t>(ZX_ERR_BAD_STATE));
  event_ring()->RunUntilIdle();
  EXPECT_FALSE(shutdown_called());

  driver_test().driver()->SetRunningForTesting(true);
  event_ring()->ScheduleTask(fpromise::make_error_promise<zx_status_t>(ZX_ERR_BAD_STATE));
  event_ring()->RunUntilIdle();
  EXPECT_TRUE(shutdown_called());
}

TEST_F(EventRingHarness, Ring0BringupClearsPortLinkChangeWithoutCsc) {
  port_sc().set_CCS(false).set_CSC(false).set_PP(true).set_PLS(PORTSC::RxDetect).set_PLC(true);
  std::optional<PORTSC> written_sc;
  SetPortScWriteHook([&](const PORTSC& written) { written_sc = written; });

  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());

  ASSERT_TRUE(written_sc.has_value());
  EXPECT_EQ(port_sc_write_count(), 1UL);
  EXPECT_TRUE(written_sc->PLC());
  EXPECT_FALSE(written_sc->CEC());
  EXPECT_FALSE(written_sc->CSC());
  EXPECT_TRUE(written_sc->PP());
  EXPECT_FALSE(written_sc->PED());
  EXPECT_FALSE(written_sc->LWS());
  EXPECT_FALSE(written_sc->PR());
  EXPECT_FALSE(port_sc().PLC());
  EXPECT_FALSE(HasCommand());
}

TEST_F(EventRingHarness, Ring0BringupClearsPortConfigErrorChangeWithoutCsc) {
  port_sc().set_CCS(false).set_CSC(false).set_PP(true).set_PLS(PORTSC::RxDetect).set_CEC(true);
  std::optional<PORTSC> written_sc;
  SetPortScWriteHook([&](const PORTSC& written) { written_sc = written; });

  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());

  ASSERT_TRUE(written_sc.has_value());
  EXPECT_EQ(port_sc_write_count(), 1UL);
  EXPECT_TRUE(written_sc->CEC());
  EXPECT_FALSE(written_sc->PLC());
  EXPECT_FALSE(written_sc->CSC());
  EXPECT_TRUE(written_sc->PP());
  EXPECT_FALSE(written_sc->PED());
  EXPECT_FALSE(written_sc->LWS());
  EXPECT_FALSE(written_sc->PR());
  EXPECT_FALSE(port_sc().CEC());
  EXPECT_FALSE(HasCommand());
}

TEST_F(EventRingHarness, HandlePortStatusChangeEventClearsPlcAndCecWithoutCsc) {
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  ASSERT_EQ(port_sc_write_count(), 0UL);

  port_sc()
      .set_CCS(false)
      .set_CSC(false)
      .set_PP(true)
      .set_PLS(PORTSC::RxDetect)
      .set_PLC(true)
      .set_CEC(true);
  InsertPortStatusChangeEvent();
  Interrupt();

  EXPECT_EQ(port_sc_write_count(), 1UL);
  EXPECT_FALSE(port_sc().PLC());
  EXPECT_FALSE(port_sc().CEC());
  EXPECT_FALSE(HasCommand());
}

TEST_F(EventRingHarness, HandlePortStatusChangeEventClearsPlcAndCecOnEnabledPortWithoutDisabling) {
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());

  // Bring the port to an already-enumerated, connected, enabled U0 state.
  ConnectDevice();
  port_sc().set_PP(true);
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(PortResetPending());
  ASSERT_FALSE(HasCommand());

  LinkUp();
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  ASSERT_EQ(cmd->type, CommandType::EnumerateDevice);
  cmd->completer.complete_ok(nullptr);
  event_ring()->RunUntilIdle();
  ASSERT_FALSE(HasCommand());
  const size_t writes_before = port_sc_write_count();

  // Trigger PLC and CEC without CSC while CCS=1, PED=1, PLS=U0.
  port_sc()
      .set_CCS(true)
      .set_PED(true)
      .set_PP(true)
      .set_PLS(PORTSC::U0)
      .set_CSC(false)
      .set_PLC(true)
      .set_CEC(true);
  std::optional<PORTSC> written_sc;
  SetPortScWriteHook([&](const PORTSC& written) { written_sc = written; });

  InsertPortStatusChangeEvent();
  Interrupt();

  ASSERT_TRUE(written_sc.has_value());
  EXPECT_EQ(port_sc_write_count(), writes_before + 1UL);
  EXPECT_TRUE(written_sc->PLC());
  EXPECT_TRUE(written_sc->CEC());
  EXPECT_FALSE(written_sc->CSC());
  EXPECT_TRUE(written_sc->PP());
  // PED is RW1CS; writing 1 would disable the active port.
  EXPECT_FALSE(written_sc->PED());
  EXPECT_FALSE(written_sc->LWS());
  EXPECT_FALSE(written_sc->PR());
  EXPECT_FALSE(port_sc().PLC());
  EXPECT_FALSE(port_sc().CEC());
  EXPECT_TRUE(port_sc().PED());
  EXPECT_FALSE(HasCommand());
}

TEST_F(EventRingHarness, Usb2AttachClearsCscPlcAndCecInSingleWrite) {
  port_sc()
      .set_CCS(true)
      .set_PED(false)
      .set_PR(false)
      .set_PP(true)
      .set_PLS(PORTSC::Polling)
      .set_PortSpeed(3)
      .set_CSC(true)
      .set_PLC(true)
      .set_CEC(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());

  EXPECT_TRUE(PortResetPending());
  EXPECT_EQ(port_sc_write_count(), 1UL);
  EXPECT_FALSE(port_sc().CSC());
  EXPECT_FALSE(port_sc().PLC());
  EXPECT_FALSE(port_sc().CEC());
  EXPECT_FALSE(HasCommand());
}

TEST_F(EventRingHarness, InterrupterTimeoutAndConcurrentStop) {
  Interrupter& interrupter = driver_test().driver()->interrupter(1);
  const RuntimeRegisterOffset regoffset = RuntimeRegisterOffset::Get().ReadFrom(mmio_buffer());
  ASSERT_OK(interrupter.Init(1, zx_system_get_page_size(), mmio_buffer(), regoffset, kErstMax,
                             DoorbellOffset::Get().ReadFrom(mmio_buffer()), driver_test().driver(),
                             HCCPARAMS1::Get().ReadFrom(mmio_buffer()), dcbaa()));
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupter.GetIrq()));
  auto stop_interrupter = fit::defer([&interrupter] { interrupter.Stop(); });

  // Stop() before Start() is a safe no-op, and Timeout() before Start() rejects cleanly.
  interrupter.Stop();
  EXPECT_STATUS(RunImmediateTimeout(interrupter, zx::time::infinite()), ZX_ERR_IO_NOT_PRESENT);

  ASSERT_OK(interrupter.Start(regoffset, mmio_buffer()->View(0)));
  // Starting an already active interrupter is idempotent.
  ASSERT_OK(interrupter.Start(regoffset, mmio_buffer()->View(0)));

  // An expired Timeout() while active resolves with fpromise::ok() and drives interrupter(1)'s
  // event ring via hci_->RunUntilIdle(1) without manual RunUntilIdle().
  auto fired = ScheduleTimeout(interrupter, &interrupter.ring(), zx::time::infinite_past());
  // Enqueue a follow-up immediate Timeout() after ScheduleTask() returns so hci_->RunUntilIdle(1)
  // is guaranteed to run after the continuation is queued even if the first callback fired early.
  interrupter.ring().ScheduleTask(interrupter.Timeout(zx::time::infinite_past()));
  fired->done.Wait();
  EXPECT_OK(fired->status.load(std::memory_order_acquire));
  ASSERT_OK(InterrupterTestPeer::Flush(interrupter));
  // With enable_suspend() == false, StartIrqThread() must not connect to ActivityGovernor.
  EXPECT_EQ(ActivityGovernorConnectCount(), 0u);
  EXPECT_EQ(ActivityGovernorRegisterCount(), 0u);

  auto pending = ScheduleTimeout(interrupter, event_ring(), zx::time::infinite());
  event_ring()->RunUntilIdle();
  EXPECT_FALSE(pending->done.signaled());

  // Block interrupter's dispatcher inside a ring task triggered by an immediate Timeout() so a
  // second Stop() thread deterministically enters Stop() while the first Stop() is waiting on
  // teardown, exercising the StoppingState waiter path.
  auto task_entered = std::make_shared<libsync::Completion>();
  auto release_task = std::make_shared<libsync::Completion>();
  libsync::Completion t1_done;
  libsync::Completion t2_done;
  std::thread t1;
  std::thread t2;
  auto cleanup = fit::defer([&] {
    release_task->Signal();
    if (t2.joinable()) {
      t2.join();
    }
    if (t1.joinable()) {
      t1.join();
    }
    interrupter.Stop();
  });

  interrupter.ring().ScheduleTask(
      fpromise::make_promise([task_entered, release_task] -> fpromise::result<void, zx_status_t> {
        task_entered->Signal();
        release_task->Wait();
        return fpromise::ok();
      }));
  interrupter.ring().ScheduleTask(interrupter.Timeout(zx::time::infinite_past()));
  task_entered->Wait();
  // Queue an already-due timeout while the dispatcher is blocked so it executes after Stop()
  // clears active_ and exercises the early-return teardown branch in Interrupter::Timeout().
  auto raced = ScheduleTimeout(interrupter, event_ring(), zx::time::infinite_past());

  t1 = std::thread([&interrupter, &t1_done] {
    interrupter.Stop();
    t1_done.Signal();
  });
  while (!InterrupterTestPeer::IsStopping(interrupter) && !t1_done.signaled()) {
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }
  ASSERT_TRUE(InterrupterTestPeer::IsStopping(interrupter));
  ASSERT_FALSE(t1_done.signaled());
  ASSERT_FALSE(interrupter.active());

  t2 = std::thread([&interrupter, &t2_done] {
    interrupter.Stop();
    t2_done.Signal();
  });
  while (!InterrupterTestPeer::HasStoppingWaiter(interrupter) && !t2_done.signaled()) {
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }
  ASSERT_TRUE(InterrupterTestPeer::HasStoppingWaiter(interrupter));
  EXPECT_FALSE(t1_done.signaled());
  EXPECT_FALSE(t2_done.signaled());
  // Timeout() called while paused in StoppingState must reject immediately.
  EXPECT_STATUS(RunImmediateTimeout(interrupter, zx::time::infinite()), ZX_ERR_IO_NOT_PRESENT);

  release_task->Signal();
  t1_done.Wait();
  t2_done.Wait();
  t1.join();
  t2.join();

  // Shutting down the interrupter while a delayed timeout is pending cancels the task, and an
  // already-due timeout that runs after Stop() clears active_ returns early; both must resolve
  // with ZX_ERR_IO_NOT_PRESENT rather than abandoning continuations.
  event_ring()->RunUntilIdle();
  ASSERT_TRUE(pending->done.signaled());
  EXPECT_STATUS(pending->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);
  ASSERT_TRUE(raced->done.signaled());
  EXPECT_STATUS(raced->status.load(std::memory_order_acquire), ZX_ERR_IO_NOT_PRESENT);

  // Flush succeeds and Timeout() rejects cleanly after Stop().
  EXPECT_OK(InterrupterTestPeer::Flush(interrupter));
  EXPECT_STATUS(RunImmediateTimeout(interrupter, zx::time::infinite()), ZX_ERR_IO_NOT_PRESENT);

  // Stopping immediately after Start() without first flushing StartIrqThread() must tear down
  // cleanly, reject Timeout(), and leave the interrupter restartable.
  ASSERT_OK(interrupter.Start(regoffset, mmio_buffer()->View(0)));
  interrupter.Stop();
  EXPECT_FALSE(interrupter.active());
  EXPECT_OK(InterrupterTestPeer::Flush(interrupter));
  EXPECT_STATUS(RunImmediateTimeout(interrupter, zx::time::infinite()), ZX_ERR_IO_NOT_PRESENT);

  // Restarting after Stop() creates a fresh shutdown completion and stops cleanly again.
  ASSERT_OK(interrupter.Start(regoffset, mmio_buffer()->View(0)));
  ASSERT_OK(InterrupterTestPeer::Flush(interrupter));
  EXPECT_TRUE(interrupter.active());
  interrupter.Stop();
}

class EventRingSuspendHarness : public EventRingHarness {
 protected:
  bool enable_suspend() const override { return true; }
};

TEST_F(EventRingSuspendHarness, InterrupterStartFailureAndIrqBeginFailureResetActiveAndIman) {
  Interrupter& interrupter = driver_test().driver()->interrupter(1);
  Interrupter interrupter0;
  const RuntimeRegisterOffset regoffset = RuntimeRegisterOffset::Get().ReadFrom(mmio_buffer());
  std::atomic<uint32_t> iman0_val{0};
  std::atomic<uint32_t> iman1_val{0};
  const zx_off_t iman0_addr = IMAN::Get(regoffset, 0).addr();
  const zx_off_t iman1_addr = IMAN::Get(regoffset, 1).addr();
  mmio_region()[iman0_addr].SetReadCallback(
      [&iman0_val] { return iman0_val.load(std::memory_order_acquire); });
  mmio_region()[iman0_addr].SetWriteCallback([&iman0_val](uint64_t val) {
    iman0_val.store(static_cast<uint32_t>(val), std::memory_order_release);
  });
  mmio_region()[iman1_addr].SetReadCallback(
      [&iman1_val] { return iman1_val.load(std::memory_order_acquire); });
  mmio_region()[iman1_addr].SetWriteCallback([&iman1_val](uint64_t val) {
    iman1_val.store(static_cast<uint32_t>(val), std::memory_order_release);
  });
  auto clear_callbacks = fit::defer([this, &interrupter, &interrupter0, iman0_addr, iman1_addr] {
    interrupter0.Stop();
    interrupter.Stop();
    driver_test().driver()->SetRunningForTesting(true);
    mmio_region()[iman0_addr].SetReadCallback([] { return 0u; });
    mmio_region()[iman0_addr].SetWriteCallback([](uint64_t) {});
    mmio_region()[iman1_addr].SetReadCallback([] { return 0u; });
    mmio_region()[iman1_addr].SetWriteCallback([](uint64_t) {});
  });

  // Start() before Init() allocates an event ring segment fails cleanly with IMAN.IE disabled and
  // without connecting to ActivityGovernor.
  EXPECT_STATUS(interrupter.Start(regoffset, mmio_buffer()->View(0)), ZX_ERR_BAD_STATE);
  EXPECT_FALSE(interrupter.active());
  EXPECT_EQ(IMAN::Get(regoffset, 1).FromValue(iman1_val.load(std::memory_order_acquire)).IE(), 0u);
  EXPECT_EQ(ActivityGovernorConnectCount(), 0u);

  ASSERT_OK(interrupter.Init(1, zx_system_get_page_size(), mmio_buffer(), regoffset, kErstMax,
                             DoorbellOffset::Get().ReadFrom(mmio_buffer()), driver_test().driver(),
                             HCCPARAMS1::Get().ReadFrom(mmio_buffer()), dcbaa()));

  // Leave the interrupter without a valid IRQ handle so StartIrqThread() fails asynchronously
  // with ZX_ERR_BAD_HANDLE and Start()'s error path clears IMAN.IE and active_ without connecting
  // to ActivityGovernor.
  interrupter.GetIrq().reset();

  ASSERT_OK(interrupter.Start(regoffset, mmio_buffer()->View(0)));
  ASSERT_OK(InterrupterTestPeer::Flush(interrupter));
  EXPECT_FALSE(interrupter.active());
  EXPECT_EQ(IMAN::Get(regoffset, 1).FromValue(iman1_val.load(std::memory_order_acquire)).IE(), 0u);
  EXPECT_EQ(ActivityGovernorConnectCount(), 0u);
  EXPECT_EQ(ActivityGovernorRegisterCount(), 0u);
  // Subsequent Start() and Timeout() must reject while the failed dispatcher is still in
  // RunningState with active_ false.
  EXPECT_STATUS(interrupter.Start(regoffset, mmio_buffer()->View(0)), ZX_ERR_BAD_STATE);
  EXPECT_STATUS(RunImmediateTimeout(interrupter, zx::time::infinite()), ZX_ERR_IO_NOT_PRESENT);

  interrupter.Stop();

  // Exercise Ring0Bringup() failure rollback on interrupter 0: irq_handler_.Begin() succeeds,
  // Ring0Bringup() fails because running_ is false, and Start()'s error path must cancel
  // irq_handler_, clear IMAN.IE and active_, and avoid connecting to ActivityGovernor.
  ASSERT_OK(interrupter0.Init(0, zx_system_get_page_size(), mmio_buffer(), regoffset, kErstMax,
                              DoorbellOffset::Get().ReadFrom(mmio_buffer()), driver_test().driver(),
                              HCCPARAMS1::Get().ReadFrom(mmio_buffer()), dcbaa()));
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupter0.GetIrq()));
  driver_test().driver()->SignalBringupForTesting();
  driver_test().driver()->SetRunningForTesting(false);
  ASSERT_OK(interrupter0.Start(regoffset, mmio_buffer()->View(0)));
  ASSERT_OK(InterrupterTestPeer::Flush(interrupter0));
  EXPECT_FALSE(interrupter0.active());
  EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val.load(std::memory_order_acquire)).IE(), 0u);
  EXPECT_EQ(ActivityGovernorConnectCount(), 0u);
  EXPECT_EQ(ActivityGovernorRegisterCount(), 0u);
  EXPECT_STATUS(RunImmediateTimeout(interrupter0, zx::time::infinite()), ZX_ERR_IO_NOT_PRESENT);
  // Verify deterministically on the synchronized dispatcher that irq_handler_ was already canceled
  // before returning, so triggering the virtual IRQ cannot fire into an unemplaced wake_lease_.
  EXPECT_STATUS(InterrupterTestPeer::CancelIrqHandler(interrupter0), ZX_ERR_NOT_FOUND);
  ASSERT_OK(interrupter0.GetIrq().trigger(0, zx::clock::get_boot()));
  ASSERT_OK(InterrupterTestPeer::Flush(interrupter0));
  interrupter0.Stop();
  driver_test().driver()->SetRunningForTesting(true);

  // After Stop() tears down the failed dispatcher, Start() succeeds with a valid interrupt,
  // connects to ActivityGovernor, registers a live SuspendBlocker, and tears it down on Stop().
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupter.GetIrq()));
  ASSERT_OK(interrupter.Start(regoffset, mmio_buffer()->View(0)));
  ASSERT_OK(InterrupterTestPeer::Flush(interrupter));
  EXPECT_TRUE(interrupter.active());
  EXPECT_EQ(IMAN::Get(regoffset, 1).FromValue(iman1_val.load(std::memory_order_acquire)).IE(), 1u);
  EXPECT_EQ(ActivityGovernorConnectCount(), 1u);
  EXPECT_EQ(ActivityGovernorRegisterCount(), 1u);
  auto blockers = TakeSuspendBlockers();
  ASSERT_EQ(blockers.size(), 1u);

  interrupter.Stop();
  zx_signals_t observed = 0;
  EXPECT_OK(
      blockers[0].channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), &observed));
  EXPECT_TRUE((observed & ZX_CHANNEL_PEER_CLOSED) != 0);
}

TEST_F(EventRingSuspendHarness, InterrupterMultiInterrupterAndRestartConnectActivityGovernor) {
  Interrupter& interrupter1 = driver_test().driver()->interrupter(1);
  Interrupter interrupter2;
  const RuntimeRegisterOffset regoffset = RuntimeRegisterOffset::Get().ReadFrom(mmio_buffer());
  auto stop_all = fit::defer([&interrupter1, &interrupter2] {
    interrupter2.Stop();
    interrupter1.Stop();
  });

  ASSERT_OK(interrupter1.Init(1, zx_system_get_page_size(), mmio_buffer(), regoffset, kErstMax,
                              DoorbellOffset::Get().ReadFrom(mmio_buffer()), driver_test().driver(),
                              HCCPARAMS1::Get().ReadFrom(mmio_buffer()), dcbaa()));
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupter1.GetIrq()));
  ASSERT_OK(interrupter2.Init(2, zx_system_get_page_size(), mmio_buffer(), regoffset, kErstMax,
                              DoorbellOffset::Get().ReadFrom(mmio_buffer()), driver_test().driver(),
                              HCCPARAMS1::Get().ReadFrom(mmio_buffer()), dcbaa()));
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupter2.GetIrq()));

  ASSERT_OK(interrupter1.Start(regoffset, mmio_buffer()->View(0)));
  ASSERT_OK(interrupter2.Start(regoffset, mmio_buffer()->View(0)));
  ASSERT_OK(InterrupterTestPeer::Flush(interrupter1));
  ASSERT_OK(InterrupterTestPeer::Flush(interrupter2));
  EXPECT_EQ(ActivityGovernorConnectCount(), 2u);
  EXPECT_EQ(ActivityGovernorRegisterCount(), 2u);

  // Stopping and restarting an interrupter connects a fresh ActivityGovernor client.
  interrupter1.Stop();
  ASSERT_OK(interrupter1.Start(regoffset, mmio_buffer()->View(0)));
  ASSERT_OK(InterrupterTestPeer::Flush(interrupter1));
  EXPECT_EQ(ActivityGovernorConnectCount(), 3u);
  EXPECT_EQ(ActivityGovernorRegisterCount(), 3u);
  auto blockers = TakeSuspendBlockers();
  ASSERT_EQ(blockers.size(), 3u);

  interrupter2.Stop();
  interrupter1.Stop();
  for (const auto& blocker : blockers) {
    zx_signals_t observed = 0;
    EXPECT_OK(
        blocker.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), &observed));
    EXPECT_TRUE((observed & ZX_CHANNEL_PEER_CLOSED) != 0);
  }
}

TEST_F(EventRingHarness, InterrupterConcurrentStartAndStopDuringStartingState) {
  Interrupter& interrupter = driver_test().driver()->interrupter(1);
  const RuntimeRegisterOffset regoffset = RuntimeRegisterOffset::Get().ReadFrom(mmio_buffer());
  ASSERT_OK(interrupter.Init(1, zx_system_get_page_size(), mmio_buffer(), regoffset, kErstMax,
                             DoorbellOffset::Get().ReadFrom(mmio_buffer()), driver_test().driver(),
                             HCCPARAMS1::Get().ReadFrom(mmio_buffer()), dcbaa()));
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupter.GetIrq()));

  // Run Start() on a driver-runtime background dispatcher rather than a plain std::thread so
  // fdf::SynchronizedDispatcher::Create() sees a valid driver-runtime thread context.
  fdf::UnownedSynchronizedDispatcher start_dispatcher =
      driver_test().runtime().StartBackgroundDispatcher();

  std::atomic<uint32_t> iman_val{0};
  const zx_off_t iman_addr = IMAN::Get(regoffset, 1).addr();
  const zx_off_t erdp_addr = ERDP::Get(regoffset, 1).addr();
  libsync::Completion entered_starting;
  libsync::Completion release_starting;
  std::atomic<zx_status_t> start_status{ZX_ERR_INTERNAL};
  bool start_posted = false;
  libsync::Completion start_done;
  libsync::Completion stop_done;
  std::thread stop_thread;

  auto cleanup = fit::defer([&] {
    release_starting.Signal();
    if (stop_thread.joinable()) {
      stop_thread.join();
    }
    if (start_posted) {
      start_done.Wait();
    }
    interrupter.Stop();
    driver_test().runtime().ShutdownBackgroundDispatcher(start_dispatcher->get(), [] {});
    mmio_region()[erdp_addr].SetReadCallback([] { return 0u; });
    mmio_region()[iman_addr].SetReadCallback([] { return 0u; });
    mmio_region()[iman_addr].SetWriteCallback([](uint64_t) {});
  });

  mmio_region()[iman_addr].SetReadCallback(
      [&iman_val] { return iman_val.load(std::memory_order_acquire); });
  mmio_region()[iman_addr].SetWriteCallback([&iman_val](uint64_t val) {
    iman_val.store(static_cast<uint32_t>(val), std::memory_order_release);
  });
  mmio_region()[erdp_addr].SetReadCallback([&entered_starting, &release_starting] {
    entered_starting.Signal();
    release_starting.Wait();
    return 0u;
  });

  ASSERT_OK(async::PostTask(start_dispatcher->async_dispatcher(), [this, &interrupter, regoffset,
                                                                   &start_status, &start_done] {
    start_status.store(interrupter.Start(regoffset, mmio_buffer()->View(0)),
                       std::memory_order_release);
    start_done.Signal();
  }));
  start_posted = true;
  entered_starting.Wait();

  // While paused in StartingState, concurrent Start() fails and Timeout() rejects immediately.
  EXPECT_STATUS(interrupter.Start(regoffset, mmio_buffer()->View(0)), ZX_ERR_BAD_STATE);
  EXPECT_STATUS(RunImmediateTimeout(interrupter, zx::time::infinite()), ZX_ERR_IO_NOT_PRESENT);

  // A concurrent Stop() records stop_requested and waits until Start() aborts and tears down its
  // unused dispatcher.
  stop_thread = std::thread([&interrupter, &stop_done] {
    interrupter.Stop();
    stop_done.Signal();
  });
  while (!InterrupterTestPeer::StartingStopRequested(interrupter) && !stop_done.signaled()) {
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }
  ASSERT_TRUE(InterrupterTestPeer::StartingStopRequested(interrupter));
  EXPECT_FALSE(stop_done.signaled());

  release_starting.Signal();
  start_done.Wait();
  stop_done.Wait();
  stop_thread.join();

  EXPECT_STATUS(start_status.load(std::memory_order_acquire), ZX_ERR_BAD_STATE);
  EXPECT_FALSE(interrupter.active());
  EXPECT_EQ(IMAN::Get(regoffset, 1).FromValue(iman_val.load(std::memory_order_acquire)).IE(), 0u);

  // After the aborted Start() + Stop() serialize back to std::monostate, a subsequent Start()
  // succeeds cleanly.
  mmio_region()[erdp_addr].SetReadCallback([] { return 0u; });
  ASSERT_OK(interrupter.Start(regoffset, mmio_buffer()->View(0)));
  ASSERT_OK(InterrupterTestPeer::Flush(interrupter));
  EXPECT_TRUE(interrupter.active());
  EXPECT_EQ(IMAN::Get(regoffset, 1).FromValue(iman_val.load(std::memory_order_acquire)).IE(), 1u);
  interrupter.Stop();
}

TEST_F(EventRingHarness, WritesErdpHiBeforeLoOnNonCoherentController) {
  Interrupt();
  EXPECT_TRUE(last_erdp().EHB());
  const size_t writes_after_empty_irq = erdp_write_count();
  EXPECT_GT(writes_after_empty_irq, 0u);
  EXPECT_EQ(erdp_hi_before_lo_count(), writes_after_empty_irq);
  EXPECT_FALSE(erdp_hi_pending());

  ConnectDevice();
  InsertPortStatusChangeEvent();
  Interrupt();
  EXPECT_TRUE(last_erdp().EHB());
  EXPECT_GT(erdp_write_count(), writes_after_empty_irq);
  EXPECT_EQ(erdp_hi_before_lo_count(), erdp_write_count());
  EXPECT_FALSE(erdp_hi_pending());
  EXPECT_EQ(last_erdp().Pointer(), event_ring()->erdp_phys());

  const auto rt_offset = RuntimeRegisterOffset::Get().FromValue(kFakeRuntimeOffset);
  Interrupter interrupter;
  ASSERT_OK(interrupter.Init(1, zx_system_get_page_size(), mmio_buffer(), rt_offset, kErstMax,
                             DoorbellOffset::Get().FromValue(0), driver_test().driver(),
                             HCCPARAMS1::Get().FromValue(0), dcbaa()));
  ASSERT_OK(interrupter.ring().AddSegmentIfNoneLock());
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupter.GetIrq()));
  ASSERT_OK(interrupter.Start(rt_offset, mmio_buffer()->View(0)));
  EXPECT_TRUE(erdp1_wrote_hi_before_lo());
  EXPECT_FALSE(erdp1_hi_pending());
  EXPECT_TRUE(erstba1_wrote_hi_before_lo());
  EXPECT_FALSE(erstba1_hi_pending());
  EXPECT_EQ(erdp1_phys(), interrupter.ring().erdp_phys());
  EXPECT_EQ(erstba1_phys(), interrupter.ring().erst());
  interrupter.Stop();

  // Coherent controllers retain single 64-bit Qword MMIO writes on EventRing and Interrupter paths.
  auto restore_coherency = fit::defer(
      [this] { driver_test().driver()->SetHasCoherentCacheForTesting(/*coherent=*/false); });
  driver_test().driver()->SetHasCoherentCacheForTesting(/*coherent=*/true);
  Reset64BitWriteTracking();

  ConnectDevice();
  InsertPortStatusChangeEvent();
  Interrupt();
  EXPECT_TRUE(last_erdp().EHB());
  EXPECT_GT(erdp_write_count(), 0u);
  EXPECT_EQ(erdp_hi_before_lo_count(), 0u);
  EXPECT_FALSE(erdp_hi_pending());
  EXPECT_EQ(last_erdp().Pointer(), event_ring()->erdp_phys());

  Interrupter coherent_interrupter;
  ASSERT_OK(coherent_interrupter.Init(1, zx_system_get_page_size(), mmio_buffer(), rt_offset,
                                      kErstMax, DoorbellOffset::Get().FromValue(0),
                                      driver_test().driver(), HCCPARAMS1::Get().FromValue(0),
                                      dcbaa()));
  ASSERT_OK(coherent_interrupter.ring().AddSegmentIfNoneLock());
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL,
                                  &coherent_interrupter.GetIrq()));
  ASSERT_OK(coherent_interrupter.Start(rt_offset, mmio_buffer()->View(0)));
  EXPECT_FALSE(erdp1_wrote_hi_before_lo());
  EXPECT_FALSE(erdp1_hi_pending());
  EXPECT_FALSE(erstba1_wrote_hi_before_lo());
  EXPECT_FALSE(erstba1_hi_pending());
  EXPECT_EQ(erdp1_phys(), coherent_interrupter.ring().erdp_phys());
  EXPECT_EQ(erstba1_phys(), coherent_interrupter.ring().erst());
  coherent_interrupter.Stop();
}

TEST_F(EventRingHarness, UpdatesErdpOncePerBatchAndAfterRunningExecutor) {
  const size_t initial_writes = erdp_write_count();
  const uint64_t base_5 = erdp_paddr();
  InsertHostControllerEvents(5);
  size_t writes_seen_by_task = 999;
  event_ring()->ScheduleTask(fpromise::make_promise([&] -> fpromise::result<void, zx_status_t> {
    writes_seen_by_task = erdp_write_count();
    return fpromise::ok();
  }));
  Interrupt();
  ASSERT_EQ(erdp_write_count() - initial_writes, 1u);
  EXPECT_EQ(writes_seen_by_task, initial_writes);
  EXPECT_EQ(erdp_writes()[initial_writes].Pointer(), base_5 + (5 * sizeof(TRB)));
  EXPECT_TRUE(erdp_writes()[initial_writes].EHB());

  // Exact 128-TRB batch updates ERDP once after draining the ring with EHB cleared (staying
  // under the 256-TRB 4 KiB single-segment capacity), and runs queued tasks before that write.
  const size_t before_exact_batch = erdp_write_count();
  const uint64_t base_128 = erdp_paddr();
  InsertHostControllerEvents(128);
  size_t writes_seen_by_exact_batch_task = 999;
  event_ring()->ScheduleTask(fpromise::make_promise([&] -> fpromise::result<void, zx_status_t> {
    writes_seen_by_exact_batch_task = erdp_write_count();
    return fpromise::ok();
  }));
  Interrupt();
  ASSERT_EQ(erdp_write_count() - before_exact_batch, 1u);
  EXPECT_EQ(writes_seen_by_exact_batch_task, before_exact_batch);
  EXPECT_EQ(erdp_writes()[before_exact_batch].Pointer(), base_128 + (128 * sizeof(TRB)));
  EXPECT_TRUE(erdp_writes()[before_exact_batch].EHB());
}

TEST_F(EventRingHarness, UpdatesErdpForBatchAndTrailingRemainder) {
  // 130-TRB burst updates ERDP once mid-burst at 128 TRBs (preserving EHB=0 while more TRBs
  // remain) and once for the 2-TRB trailing remainder (clearing EHB=1), running queued tasks
  // before the 128-TRB MMIO write.
  const size_t before_large_batch = erdp_write_count();
  const uint64_t base_130 = erdp_paddr();
  InsertHostControllerEvents(130);
  size_t writes_seen_by_early_task = 999;
  event_ring()->ScheduleTask(fpromise::make_promise([&] -> fpromise::result<void, zx_status_t> {
    writes_seen_by_early_task = erdp_write_count();
    return fpromise::ok();
  }));
  Interrupt();
  ASSERT_EQ(erdp_write_count() - before_large_batch, 2u);
  EXPECT_EQ(writes_seen_by_early_task, before_large_batch);
  EXPECT_EQ(erdp_writes()[before_large_batch].Pointer(), base_130 + (128 * sizeof(TRB)));
  EXPECT_FALSE(erdp_writes()[before_large_batch].EHB());
  EXPECT_EQ(erdp_writes()[before_large_batch + 1].Pointer(), base_130 + (130 * sizeof(TRB)));
  EXPECT_TRUE(erdp_writes()[before_large_batch + 1].EHB());
}

TEST_F(EventRingHarness, UpdatesErdpBatchCounterResetsAcrossAvoidYieldPasses) {
  // Verify avoid_yield resets batch_trbs across loop passes: Pass 1 drains 5 TRBs and its
  // executor_ task inserts 130 TRBs before Pass 1's trailing InvalidatePageCache/CurrentErdp
  // check, triggering a second loop pass that still batches at 128 TRBs (at offset 133,
  // staying within the 256-TRB 4 KiB single-segment capacity).
  const size_t before_avoid_yield = erdp_write_count();
  const uint64_t base_yield = erdp_paddr();
  InsertHostControllerEvents(5);
  size_t writes_seen_by_pass1_task = 999;
  event_ring()->ScheduleTask(fpromise::make_promise([&] -> fpromise::result<void, zx_status_t> {
    writes_seen_by_pass1_task = erdp_write_count();
    InsertHostControllerEvents(130);
    return fpromise::ok();
  }));
  Interrupt();
  ASSERT_EQ(erdp_write_count() - before_avoid_yield, 3u);
  EXPECT_EQ(writes_seen_by_pass1_task, before_avoid_yield);
  EXPECT_EQ(erdp_writes()[before_avoid_yield].Pointer(), base_yield + (5 * sizeof(TRB)));
  EXPECT_TRUE(erdp_writes()[before_avoid_yield].EHB());
  EXPECT_EQ(erdp_writes()[before_avoid_yield + 1].Pointer(), base_yield + (133 * sizeof(TRB)));
  EXPECT_FALSE(erdp_writes()[before_avoid_yield + 1].EHB());
  EXPECT_EQ(erdp_writes()[before_avoid_yield + 2].Pointer(), base_yield + (135 * sizeof(TRB)));
  EXPECT_TRUE(erdp_writes()[before_avoid_yield + 2].EHB());
}

TEST_F(EventRingHarness, UpdatesErdpAtMultipleBatchBoundariesAcrossSegments) {
  // 260-TRB burst spans a full 256-TRB 4 KiB segment plus 4 TRBs on segment 1, verifying ERDP is
  // updated at 128 (DESI=0, EHB=0), 256 (after advancing to segment 1: DESI=1, EHB=0), and 260
  // TRBs (DESI=1, EHB=1) in a single IRQ.
  const size_t before_multi_batch = erdp_write_count();
  auto* erst = ddk_fake::PhysToVirt<ERSTEntry*>(event_ring()->erst());
  const uint64_t seg0 = (static_cast<uint64_t>(erst[0].address_high) << 32u) | erst[0].address_low;
  const uint64_t seg1 = (static_cast<uint64_t>(erst[1].address_high) << 32u) | erst[1].address_low;
  ASSERT_EQ(erdp_paddr(), seg0);
  InsertHostControllerEvents(256, seg0);
  InsertHostControllerEvents(4, seg1);
  Interrupt();
  ASSERT_EQ(erdp_write_count() - before_multi_batch, 3u);
  EXPECT_EQ(erdp_writes()[before_multi_batch].Pointer(), seg0 + (128 * sizeof(TRB)));
  EXPECT_EQ(erdp_writes()[before_multi_batch].DESI(), 0u);
  EXPECT_FALSE(erdp_writes()[before_multi_batch].EHB());
  EXPECT_EQ(erdp_writes()[before_multi_batch + 1].Pointer(), seg1);
  EXPECT_EQ(erdp_writes()[before_multi_batch + 1].DESI(), 1u);
  EXPECT_FALSE(erdp_writes()[before_multi_batch + 1].EHB());
  EXPECT_EQ(erdp_writes()[before_multi_batch + 2].Pointer(), seg1 + (4 * sizeof(TRB)));
  EXPECT_EQ(erdp_writes()[before_multi_batch + 2].DESI(), 1u);
  EXPECT_TRUE(erdp_writes()[before_multi_batch + 2].EHB());
}

TEST_F(EventRingHarness, HandleIrqDrainsNewlyProducedTrbsOnCoherentHost) {
  // Verify coherent hosts re-check CurrentErdp() after UpdateErdpReg() clears
  // EHB and drains TRBs produced during executor_.run_until_idle().
  auto restore_coherency = fit::defer(
      [this] { driver_test().driver()->SetHasCoherentCacheForTesting(/*coherent=*/false); });
  driver_test().driver()->SetHasCoherentCacheForTesting(/*coherent=*/true);
  Reset64BitWriteTracking();

  const uint64_t initial_erdp = erdp_paddr();
  InsertHostControllerEvents(1);

  size_t task_runs = 0;
  event_ring()->ScheduleTask(fpromise::make_promise([&] -> fpromise::result<void, zx_status_t> {
    ++task_runs;
    ConnectDevice();
    InsertPortStatusChangeEvent();
    return fpromise::ok();
  }));

  Interrupt();
  EXPECT_EQ(task_runs, 1u);
  EXPECT_TRUE(PortResetPending());
  ASSERT_EQ(erdp_write_count(), 2u);
  EXPECT_EQ(erdp_writes()[0].Pointer(), initial_erdp + sizeof(TRB));
  EXPECT_TRUE(erdp_writes()[0].EHB());
  EXPECT_EQ(erdp_writes()[1].Pointer(), initial_erdp + (2 * sizeof(TRB)));
  EXPECT_TRUE(erdp_writes()[1].EHB());
}

TEST_F(EventRingHarness, HandleIrqClearsEhbOnceOnEmptyRing) {
  // Verify an empty-ring IRQ clears ERDP.EHB=1 in a single ERDP write via
  // UpdateErdpReg() and acknowledges IMAN.IP before restoring IMAN.IE=1.
  const RuntimeRegisterOffset regoffset = RuntimeRegisterOffset::Get().ReadFrom(mmio_buffer());
  const zx_paddr_t initial_erdp = erdp_paddr();
  uint32_t iman0_val = IMAN::Get(regoffset, 0).FromValue(0).set_IP(1).set_IE(1).reg_value();
  std::vector<uint32_t> iman0_writes;
  auto clear_callbacks = InstallIman0Model(&iman0_val, initial_erdp, &iman0_writes);
  Reset64BitWriteTracking();

  Interrupt();
  ASSERT_EQ(erdp_write_count(), 1u);
  EXPECT_EQ(erdp_writes()[0].Pointer(), initial_erdp);
  EXPECT_TRUE(erdp_writes()[0].EHB());
  ASSERT_EQ(iman0_writes.size(), 2u);
  EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_writes[0]).IP(), 1u);
  EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_writes[0]).IE(), 0u);
  EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_writes[1]).IP(), 0u);
  EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_writes[1]).IE(), 1u);
  EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val).IP(), 0u);
  EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val).IE(), 1u);
}

TEST_F(EventRingHarness, HandleIrqClearsImanIpAcrossAvoidYieldPasses) {
  // Verify each avoid_yield pass clears IMAN.IP (RW1C) with IMAN.IE masked
  // when clearing ERDP.EHB=1 with unread TRBs re-latches IMAN.IP=1, on both
  // coherent and non-coherent hosts.
  const RuntimeRegisterOffset regoffset = RuntimeRegisterOffset::Get().ReadFrom(mmio_buffer());
  auto restore_coherency = fit::defer(
      [this] { driver_test().driver()->SetHasCoherentCacheForTesting(/*coherent=*/false); });

  for (bool coherent : {false, true}) {
    SCOPED_TRACE(coherent ? "coherent" : "non-coherent");
    driver_test().driver()->SetHasCoherentCacheForTesting(coherent);
    const zx_paddr_t cursor = event_ring()->erdp_phys();
    const zx_paddr_t expected_tail = cursor + (2 * sizeof(TRB));
    uint32_t iman0_val = IMAN::Get(regoffset, 0).FromValue(0).set_IP(1).reg_value();
    std::vector<uint32_t> iman0_writes;
    auto clear_callbacks = InstallIman0Model(&iman0_val, expected_tail, &iman0_writes);

    InsertHostControllerEvents(1, cursor);
    event_ring()->ScheduleTask(fpromise::make_promise([&] -> fpromise::result<void, zx_status_t> {
      InsertHostControllerEvents(1, cursor + sizeof(TRB));
      return fpromise::ok();
    }));

    Interrupt();
    EXPECT_EQ(event_ring()->erdp_phys(), expected_tail);
    ASSERT_EQ(iman0_writes.size(), 3u);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_writes[0]).IP(), 1u);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_writes[0]).IE(), 0u);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_writes[1]).IP(), 1u);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_writes[1]).IE(), 0u);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_writes[2]).IP(), 0u);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_writes[2]).IE(), 1u);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val).IP(), 0u);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val).IE(), 1u);
  }
}

TEST_F(EventRingHarness, HandleIrqStopsDrainLoopWhenControllerHaltedOrDisabled) {
  // Verify HCHalted and !USBCMD.ENABLE stop avoid_yield re-draining while
  // still restoring IMAN.IE=1 when Running() remains true.
  const RuntimeRegisterOffset regoffset = RuntimeRegisterOffset::Get().ReadFrom(mmio_buffer());
  auto restore_state = fit::defer([this] {
    SetControllerHalted(false);
    SetControllerEnabled(true);
  });

  enum class StopMode : uint8_t { kHalted, kDisabled };
  for (StopMode mode : {StopMode::kHalted, StopMode::kDisabled}) {
    SetControllerHalted(false);
    SetControllerEnabled(true);
    Reset64BitWriteTracking();

    const zx_paddr_t cursor = event_ring()->erdp_phys();
    const zx_paddr_t expected_erdp = cursor + sizeof(TRB);
    uint32_t iman0_val = IMAN::Get(regoffset, 0).FromValue(0).set_IE(1).reg_value();
    auto clear_callbacks = InstallIman0Model(&iman0_val, expected_erdp + sizeof(TRB));
    SCOPED_TRACE(mode == StopMode::kHalted ? "kHalted" : "kDisabled");

    InsertHostControllerEvents(1, cursor);
    event_ring()->ScheduleTask(fpromise::make_promise([&] -> fpromise::result<void, zx_status_t> {
      if (mode == StopMode::kHalted) {
        SetControllerHalted(true);
      } else {
        SetControllerEnabled(false);
      }
      InsertHostControllerEvents(1, expected_erdp);
      return fpromise::ok();
    }));

    Interrupt();
    EXPECT_EQ(erdp_write_count(), 1u);
    EXPECT_EQ(event_ring()->erdp_phys(), expected_erdp);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val).IP(), 1u);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val).IE(), 1u);

    // Drain the queued TRB before the next sub-case.
    SetControllerHalted(false);
    SetControllerEnabled(true);
    Interrupt();
    ASSERT_EQ(erdp_write_count(), 2u);
    ASSERT_EQ(event_ring()->erdp_phys(), expected_erdp + sizeof(TRB));
  }
}

TEST_F(EventRingHarness, HandleIrqKeepsImanIeMaskedWhenNotRunning) {
  // Verify !Running() (Stop()/Shutdown()) both stops avoid_yield re-draining
  // and keeps IMAN.IE=0 masked on exit.
  const RuntimeRegisterOffset regoffset = RuntimeRegisterOffset::Get().ReadFrom(mmio_buffer());
  auto restore_running = fit::defer([this] { driver_test().driver()->SetRunningForTesting(true); });

  const zx_paddr_t cursor = event_ring()->erdp_phys();
  const zx_paddr_t expected_erdp = cursor + sizeof(TRB);
  uint32_t iman0_val = IMAN::Get(regoffset, 0).FromValue(0).set_IE(1).reg_value();
  auto clear_callbacks = InstallIman0Model(&iman0_val, expected_erdp + sizeof(TRB));
  Reset64BitWriteTracking();

  InsertHostControllerEvents(1, cursor);
  event_ring()->ScheduleTask(fpromise::make_promise([&] -> fpromise::result<void, zx_status_t> {
    driver_test().driver()->SetRunningForTesting(false);
    InsertHostControllerEvents(1, expected_erdp);
    return fpromise::ok();
  }));

  Interrupt();
  EXPECT_EQ(erdp_write_count(), 1u);
  EXPECT_EQ(event_ring()->erdp_phys(), expected_erdp);
  EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val).IP(), 1u);
  EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val).IE(), 0u);
}

TEST_F(EventRingHarness, HandleIrqClearsEhbWhenBatchBoundaryHitsReevaluate) {
  // Verify UpdateErdpReg() still flushes executor_ and clears ERDP.EHB=1 when
  // a 128-TRB batch update leaves last_phys == erdp_phys_ on the 129th TRB
  // hitting AdvanceErdp() -> reevaluate_ = true.
  const zx_paddr_t seg7_phys = AdvanceRingToSegment7Offset(127);

  ASSERT_OK(EventRingTestPeer::AddSegment(*event_ring()));
  Reset64BitWriteTracking();
  const zx_paddr_t seg7_cursor = seg7_phys + (127 * sizeof(TRB));
  const zx_paddr_t trb255_phys = seg7_phys + (255 * sizeof(TRB));
  InsertHostControllerEvents(129, seg7_cursor);

  bool post_batch_task_ran = false;
  bool post_batch_task_ran_before_second_write = false;
  auto clear_hook = fit::defer([this] { ClearErdpWriteHook(); });
  SetErdpWriteHook([&](const ERDP& reg) {
    if (!reg.EHB()) {
      // Schedule work after write 1's run_until_idle(); only the reevaluate_
      // UpdateErdpReg() flush can run this before write 2 clears EHB.
      event_ring()->ScheduleTask(fpromise::make_promise([&] -> fpromise::result<void, zx_status_t> {
        post_batch_task_ran = true;
        return fpromise::ok();
      }));
    } else {
      post_batch_task_ran_before_second_write = post_batch_task_ran;
    }
  });

  Interrupt();
  EXPECT_TRUE(EventRingTestPeer::Reevaluate(*event_ring()));
  EXPECT_TRUE(post_batch_task_ran_before_second_write);
  ASSERT_EQ(erdp_write_count(), 2u);
  EXPECT_EQ(erdp_writes()[0].Pointer(), trb255_phys);
  EXPECT_FALSE(erdp_writes()[0].EHB());
  EXPECT_EQ(erdp_writes()[1].Pointer(), trb255_phys);
  EXPECT_TRUE(erdp_writes()[1].EHB());
}

TEST_F(EventRingHarness, HandleIrqClearsEhbWhenAvoidYieldHitsReevaluate) {
  // Verify UpdateErdpReg() flushes executor_ and clears ERDP.EHB=1 on pass >= 2
  // when avoid_yield drains a single TRB that sets reevaluate_ = true without
  // advancing erdp_phys_ beyond the prior pass's last_phys.
  const zx_paddr_t seg7_phys = AdvanceRingToSegment7Offset(254);

  ASSERT_OK(EventRingTestPeer::AddSegment(*event_ring()));
  Reset64BitWriteTracking();
  const zx_paddr_t trb254_phys = seg7_phys + (254 * sizeof(TRB));
  const zx_paddr_t trb255_phys = seg7_phys + (255 * sizeof(TRB));
  InsertHostControllerEvents(1, trb254_phys);

  bool pass1_task_ran = false;
  bool pass1_task_ran_before_second_write = false;
  auto clear_hook = fit::defer([this] { ClearErdpWriteHook(); });
  SetErdpWriteHook([&](const ERDP&) {
    if (erdp_write_count() == 1u) {
      // Produce trb255 and queue work after pass 0's run_until_idle(); pass 1
      // must flush executor_ before writing EHB=1 despite equal ERDP.
      InsertHostControllerEvents(1, trb255_phys);
      event_ring()->ScheduleTask(fpromise::make_promise([&] -> fpromise::result<void, zx_status_t> {
        pass1_task_ran = true;
        return fpromise::ok();
      }));
    } else if (erdp_write_count() == 2u) {
      pass1_task_ran_before_second_write = pass1_task_ran;
    }
  });

  Interrupt();
  EXPECT_TRUE(EventRingTestPeer::Reevaluate(*event_ring()));
  EXPECT_TRUE(pass1_task_ran_before_second_write);
  ASSERT_EQ(erdp_write_count(), 2u);
  EXPECT_EQ(erdp_writes()[0].Pointer(), trb255_phys);
  EXPECT_TRUE(erdp_writes()[0].EHB());
  EXPECT_EQ(erdp_writes()[1].Pointer(), trb255_phys);
  EXPECT_TRUE(erdp_writes()[1].EHB());
}

TEST_F(EventRingHarness, HandleIrqUpdatesAvoidYieldLoopsInspectProperty) {
  // Verify "Avoid yield loops" starts at 0, stays 0 on a single-pass IRQ, and
  // increments once when avoid_yield runs a second pass. Use interrupter 1 so
  // EventRing::Init() leaves ring_'s interrupter 0 MMIO tracking intact.
  inspect::Inspector inspector;
  inspect::Node node = inspector.GetRoot().CreateChild("interrupter");
  EventRing ring;
  fdf::MmioBuffer* buffer = mmio_buffer();
  const auto regoffset = RuntimeRegisterOffset::Get().ReadFrom(buffer);
  ASSERT_OK(ring.Init(
      zx_system_get_page_size(), driver_test().driver()->bti(), buffer, false, kErstMax,
      ERSTSZ::Get(regoffset, 1).ReadFrom(buffer), ERDP::Get(regoffset, 1).ReadFrom(buffer),
      IMAN::Get(regoffset, 1).ReadFrom(buffer), CapLength::Get().ReadFrom(buffer).Length(),
      HCSPARAMS1::Get().ReadFrom(buffer), nullptr, DoorbellOffset::Get().ReadFrom(buffer),
      driver_test().driver(), HCCPARAMS1::Get().ReadFrom(buffer), dcbaa(), 1, &node));
  ASSERT_OK(ring.AddSegmentIfNoneLock());

  auto expect_avoid_yield_loops = [&](uint64_t expected) {
    auto res = inspect::ReadFromVmo(inspector.DuplicateVmo());
    ASSERT_TRUE(res.is_ok());
    const auto* interrupter = res.value().GetByPath({"interrupter"});
    ASSERT_NE(interrupter, nullptr);
    const auto* prop =
        interrupter->node().get_property<inspect::UintPropertyValue>("Avoid yield loops");
    ASSERT_NE(prop, nullptr);
    EXPECT_EQ(prop->value(), expected);
  };

  expect_avoid_yield_loops(0u);
  EXPECT_OK(ring.HandleIRQ());
  expect_avoid_yield_loops(0u);

  const zx_paddr_t cursor = ring.erdp_phys();
  InsertHostControllerEvents(1, cursor);
  ring.ScheduleTask(fpromise::make_promise([&] -> fpromise::result<void, zx_status_t> {
    InsertHostControllerEvents(1, cursor + sizeof(TRB));
    return fpromise::ok();
  }));
  EXPECT_OK(ring.HandleIRQ());
  expect_avoid_yield_loops(1u);
}

TEST_F(EventRingHarness, HandleIrqCapsAvoidYieldPassesAtMaxAndYieldsWithImanIp) {
  // Verify HandleIRQ() caps extra avoid_yield passes at kMaxAvoidYieldLoops,
  // exits with IMAN.IP=1 / IMAN.IE=1 without starving other dispatcher tasks,
  // and drains remaining Event TRBs on the next Interrupt() for both hosts.
  const RuntimeRegisterOffset regoffset = RuntimeRegisterOffset::Get().ReadFrom(mmio_buffer());
  constexpr size_t kMaxExtraPasses = EventRingTestPeer::kMaxAvoidYieldLoops;
  static_assert(kMaxExtraPasses > 0u);
  constexpr size_t kTotalWaves = kMaxExtraPasses + 2;
  auto restore_coherency = fit::defer(
      [this] { driver_test().driver()->SetHasCoherentCacheForTesting(/*coherent=*/false); });

  for (bool coherent : {false, true}) {
    SCOPED_TRACE(coherent ? "coherent" : "non-coherent");
    driver_test().driver()->SetHasCoherentCacheForTesting(coherent);
    const zx_paddr_t initial_erdp = event_ring()->erdp_phys();
    const zx_paddr_t expected_tail = initial_erdp + (kTotalWaves * sizeof(TRB));
    uint32_t iman0_val = IMAN::Get(regoffset, 0).FromValue(0).set_IP(1).reg_value();
    size_t waves_inserted = 0;

    auto clear_callbacks =
        InstallIman0Model(&iman0_val, expected_tail, nullptr, [&](const ERDP& reg) {
          if (reg.EHB() && waves_inserted < kTotalWaves) {
            InsertHostControllerEvents(1, initial_erdp + (waves_inserted * sizeof(TRB)));
            ++waves_inserted;
          }
        });

    InsertHostControllerEvents(1, initial_erdp);
    waves_inserted = 1;
    Reset64BitWriteTracking();

    Interrupt();
    ASSERT_EQ(erdp_write_count(), kMaxExtraPasses + 1);
    EXPECT_EQ(erdp_writes().back().Pointer(), initial_erdp + ((kMaxExtraPasses + 1) * sizeof(TRB)));
    EXPECT_TRUE(erdp_writes().back().EHB());
    EXPECT_EQ(event_ring()->erdp_phys(), initial_erdp + ((kMaxExtraPasses + 1) * sizeof(TRB)));
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val).IP(), 1u);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val).IE(), 1u);

    Interrupt();
    ASSERT_EQ(erdp_write_count(), kTotalWaves);
    EXPECT_EQ(event_ring()->erdp_phys(), expected_tail);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val).IP(), 0u);
    EXPECT_EQ(IMAN::Get(regoffset, 0).FromValue(iman0_val).IE(), 1u);
  }
}

TEST_F(EventRingHarness, IgnoresMappedStaleAndNullCommandEventsWhenRunningAndEmpty) {
  // On an empty running command ring, a late completion for a mapped command
  // TRB, a zero ptr, or CommandRingStopped (xHCI 1.2 §4.6.1.1 / §6.4.2.2) is
  // ignored without shutting down the controller.
  AddCommandEvent(CommandCompletionEvent::Success, kFirstFakeCmdTrb);
  AddCommandEvent(CommandCompletionEvent::Success, 0);
  AddCommandEvent(CommandCompletionEvent::CommandRingStopped, 0);
  AddCommandEvent(CommandCompletionEvent::CommandRingStopped, kFirstFakeCmdTrb);
  AddCommandEvent(CommandCompletionEvent::CommandRingStopped, 0xdeadbeef00);
  EXPECT_OK(event_ring()->HandleIRQ());
  EXPECT_FALSE(shutdown_called());
  EXPECT_TRUE(driver_test().driver()->Running());
}

TEST_F(EventRingHarness, ShutsDownOnUnmappedCommandPointerWhenRunningAndEmpty) {
  AddCommandEvent(CommandCompletionEvent::Success, 0xdeadbeef00);
  EXPECT_EQ(event_ring()->HandleIRQ(), ZX_ERR_BAD_STATE);
  EXPECT_TRUE(shutdown_called());
  EXPECT_FALSE(driver_test().driver()->Running());
}

TEST_F(EventRingHarness, ShutsDownOnMisalignedCommandPointerWhenRunningAndEmpty) {
  // Bits [3:0] of Command TRB Pointer are RsvdZ (xHCI 1.2 §6.4.2.2 Table 6-38);
  // treat an unaligned in-page offset as invalid and shut down.
  AddCommandEvent(CommandCompletionEvent::Success, kFirstFakeCmdTrb + 4);
  EXPECT_EQ(event_ring()->HandleIRQ(), ZX_ERR_BAD_STATE);
  EXPECT_TRUE(shutdown_called());
  EXPECT_FALSE(driver_test().driver()->Running());
}

TEST_F(EventRingHarness, CommandRingStoppedLeavesPendingCommandIntact) {
  uint32_t first_completion_code = 0;
  QueueCommandForTest(first_fake_cmd_trb(), &first_completion_code);

  // CommandRingStopped carries CRDP rather than a completed TRB (xHCI 1.2
  // §4.6.1.1) and must leave |first_fake_cmd_trb()| pending regardless of ptr.
  AddCommandEvent(CommandCompletionEvent::CommandRingStopped, 0);
  AddCommandEvent(CommandCompletionEvent::CommandRingStopped, kFirstFakeCmdTrb);
  EXPECT_OK(event_ring()->HandleIRQ());
  EXPECT_FALSE(shutdown_called());
  EXPECT_TRUE(driver_test().driver()->Running());
  EXPECT_EQ(first_completion_code, 0u);

  AddCommandEvent(CommandCompletionEvent::Success, kFirstFakeCmdTrb);
  EXPECT_OK(event_ring()->HandleIRQ());
  EXPECT_FALSE(shutdown_called());
  EXPECT_TRUE(driver_test().driver()->Running());
  EXPECT_EQ(first_completion_code, CommandCompletionEvent::Success);
  EXPECT_TRUE(TakePendingTRBs().is_empty());
}

TEST_F(EventRingHarness, CommandAbortedRetiresAbortedCommandAndPreservesNextCommand) {
  // Abort of cmd1 followed by CommandRingStopped pointing to cmd2's CRDP
  // (xHCI 1.2 §4.6.1.2) retires cmd1 while leaving cmd2 intact.
  uint32_t aborted_completion_code = 0;
  uint32_t second_completion_code = 0;
  QueueCommandForTest(first_fake_cmd_trb(), &aborted_completion_code);
  QueueCommandForTest(second_fake_cmd_trb(), &second_completion_code);

  AddCommandEvent(CommandCompletionEvent::CommandAborted, kFirstFakeCmdTrb);
  AddCommandEvent(CommandCompletionEvent::CommandRingStopped, kSecondFakeCmdTrb);
  EXPECT_OK(event_ring()->HandleIRQ());
  EXPECT_FALSE(shutdown_called());
  EXPECT_TRUE(driver_test().driver()->Running());
  EXPECT_EQ(aborted_completion_code, CommandCompletionEvent::CommandAborted);
  EXPECT_EQ(second_completion_code, 0u);

  AddCommandEvent(CommandCompletionEvent::Success, kSecondFakeCmdTrb);
  EXPECT_OK(event_ring()->HandleIRQ());
  EXPECT_FALSE(shutdown_called());
  EXPECT_TRUE(driver_test().driver()->Running());
  EXPECT_EQ(second_completion_code, CommandCompletionEvent::Success);
  EXPECT_TRUE(TakePendingTRBs().is_empty());
}

TEST_F(EventRingHarness, ShutsDownOnMismatchedMappedCommandPointerWhilePendingAndRunning) {
  // While running (!IsHaltedOrStopping()), ignoring a mapped non-pending TRB
  // would leave the active command wedged in RunSynchronously().
  ExpectSinglePendingCommandShutdown(kSecondFakeCmdTrb);
}

TEST_F(EventRingHarness, ShutsDownOnOutOfOrderPendingCommandCompletion) {
  // Completion referencing a later queued command while head is pending
  // indicates command ring desynchronization and must shut down.
  ExpectOutOfOrderPendingCommandShutdown(/*halted=*/false);
}

TEST_F(EventRingHarness, ShutsDownOnOutOfOrderPendingCommandCompletionWhenHalted) {
  ExpectOutOfOrderPendingCommandShutdown(/*halted=*/true);
}

TEST_F(EventRingHarness, ShutsDownOnNullCommandPointerWhilePending) {
  // Null TRB pointer on a non-stopped event while running cannot identify the
  // pending command and must shut down rather than wedging callers.
  ExpectSinglePendingCommandShutdown(0);
}

TEST_F(EventRingHarness, ShutsDownOnUnmappedCommandPointerWhilePending) {
  // Unmapped non-zero TRB pointer while running indicates DMA/event corruption
  // and must shut down rather than leaving the head wedged.
  ExpectSinglePendingCommandShutdown(0xdeadbeef00);
}

TEST_F(EventRingHarness, IgnoresDrainedCommandCompletionsWhenControllerHalted) {
  uint32_t out_code = 0;
  QueueCommandForTest(first_fake_cmd_trb(), &out_code);
  SetControllerHalted(true);
  ASSERT_TRUE(driver_test().driver()->IsHaltedOrStopping());

  // Mirror AbortPendingCommands() / DrainPendingOnce() draining command_ring_
  // concurrently with HandleIRQ().
  auto drained = TakePendingTRBs();
  ASSERT_EQ(drained.size_slow(), 1u);
  for (auto& ctx : drained) {
    ASSERT_TRUE(ctx.completer.has_value());
    if (ctx.completer.has_value()) {
      ctx.completer.value().complete_error(ZX_ERR_IO_NOT_PRESENT);
    }
  }

  AddCommandEvent(CommandCompletionEvent::CommandAborted, kFirstFakeCmdTrb);
  AddCommandEvent(CommandCompletionEvent::Success, 0xdeadbeef00);
  AddCommandEvent(CommandCompletionEvent::Success, 0);
  AddCommandEvent(CommandCompletionEvent::CommandRingStopped, kFirstFakeCmdTrb);
  EXPECT_OK(event_ring()->HandleIRQ());
  EXPECT_FALSE(shutdown_called());
  EXPECT_TRUE(driver_test().driver()->Running());
  EXPECT_EQ(out_code, 0u);
}

TEST_F(EventRingHarness, IgnoresMismatchedCommandPointersWhenControllerHalted) {
  uint32_t out_code = 0;
  QueueCommandForTest(first_fake_cmd_trb(), &out_code);
  SetControllerHalted(true);
  ASSERT_TRUE(driver_test().driver()->IsHaltedOrStopping());

  AddCommandEvent(CommandCompletionEvent::Success, 0);
  AddCommandEvent(CommandCompletionEvent::Success, 0xdeadbeef00);
  AddCommandEvent(CommandCompletionEvent::Success, kSecondFakeCmdTrb);
  EXPECT_OK(event_ring()->HandleIRQ());
  EXPECT_FALSE(shutdown_called());
  EXPECT_TRUE(driver_test().driver()->Running());
  EXPECT_EQ(out_code, 0u);
  auto pending = TakePendingTRBs();
  ASSERT_EQ(pending.size_slow(), 1u);
  EXPECT_EQ(pending.front().trb, first_fake_cmd_trb());
}

TEST_F(EventRingHarness, IgnoresDrainedAndMismatchedCommandEventsWhenStopping) {
  uint32_t out_code = 0;
  QueueCommandForTest(first_fake_cmd_trb(), &out_code);
  driver_test().driver()->SetRunningForTesting(false);
  ASSERT_FALSE(driver_test().driver()->Running());
  ASSERT_TRUE(driver_test().driver()->IsHaltedOrStopping());

  AddCommandEvent(CommandCompletionEvent::Success, 0);
  AddCommandEvent(CommandCompletionEvent::Success, 0xdeadbeef00);
  AddCommandEvent(CommandCompletionEvent::Success, kSecondFakeCmdTrb);
  EXPECT_OK(event_ring()->HandleIRQ());
  EXPECT_FALSE(shutdown_called());
  EXPECT_EQ(out_code, 0u);

  auto drained = TakePendingTRBs();
  ASSERT_EQ(drained.size_slow(), 1u);
  for (auto& ctx : drained) {
    ASSERT_TRUE(ctx.completer.has_value());
    if (ctx.completer.has_value()) {
      ctx.completer.value().complete_error(ZX_ERR_IO_NOT_PRESENT);
    }
  }
  AddCommandEvent(CommandCompletionEvent::CommandAborted, kFirstFakeCmdTrb);
  AddCommandEvent(CommandCompletionEvent::Success, 0xdeadbeef00);
  EXPECT_OK(event_ring()->HandleIRQ());
  EXPECT_FALSE(shutdown_called());
  EXPECT_EQ(out_code, 0u);
}

TEST_F(EventRingHarness, Ring0BringupPollsUnconnectedPortForLateAttachWithoutEventTrb) {
  const zx::time before = zx::clock::get_monotonic();
  SetPortScReadHook([this] {
    if (port_sc_read_count() == 5) {
      port_sc().set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
    }
  });
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  EXPECT_EQ(last_delayed_task_interrupter(), 0u);
  EXPECT_GE(last_delayed_task_deadline(), before + zx::msec(100));
  EXPECT_GE(port_sc_read_count(), 5UL);
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  EXPECT_EQ(cmd->port, kPortNo);
  EXPECT_EQ(cmd->type, CommandType::EnumerateDevice);
  EXPECT_FALSE(cmd->hub);
}

TEST_F(EventRingHarness, Ring0BringupPollsMultiPortUsb2AndUsb3LateAttachWithoutEventTrb) {
  bool observed_usb2_reset_write = false;
  SetPortScWriteHook([&](const PORTSC& sc) {
    if (sc.PR()) {
      observed_usb2_reset_write = true;
    }
  });
  bool transition_reset_complete = false;
  SetPortScReadHook([this, &transition_reset_complete] {
    // Wait until SchedulePortStatusChangePoll executes at least one poll while PR=1 (read 5)
    // before transitioning the USB 2.0 reset to completion (read 6).
    if (!transition_reset_complete && port_sc_read_count() == 6) {
      transition_reset_complete = true;
      port_sc().set_PR(false).set_PRC(true).set_PED(true).set_PLS(PORTSC::U0).set_PortSpeed(3);
    }
  });

  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  ASSERT_EQ(pending_delayed_task_count(), 1u);

  // Attach both a USB 2.0 port (Polling/High-Speed, PED=false) and a USB 3.0 port (U0, PED=true)
  // before the initial-connect poll fires, without inserting any Port Status Change Event TRBs.
  port_sc().set_CCS(true).set_PED(false).set_PR(false).set_PLS(PORTSC::Polling).set_PortSpeed(3);
  second_port_sc().set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);

  // Poll 0 batches both ports (num_ports_to_schedule == 2): kPortNo starts Usb2DeviceAttach ->
  // WaitForPortStatusChange -> SchedulePortStatusChangePoll -> 10ms Timeout -> LinkUp while
  // kSecondPortNo remains queued in enumeration_queue_ until kPortNo completes.
  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_TRUE(observed_usb2_reset_write);
  EXPECT_TRUE(transition_reset_complete);
  EXPECT_GE(port_sc_read_count(), 7u);
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    const PortState& usb2_state = driver_test().driver()->GetPortState(kPortNo);
    EXPECT_TRUE(usb2_state.is_connected);
    EXPECT_FALSE(usb2_state.is_USB3);
    EXPECT_TRUE(usb2_state.link_active);
  }
  ASSERT_TRUE(HasCommand());
  auto usb2_cmd = GetCommand();
  EXPECT_EQ(usb2_cmd->port, kPortNo);
  EXPECT_EQ(usb2_cmd->type, CommandType::EnumerateDevice);
  EXPECT_FALSE(usb2_cmd->hub);
  EXPECT_FALSE(HasCommand());

  // Completing kPortNo enumeration drains kSecondPortNo from enumeration_queue_ and enumerates it.
  usb2_cmd->completer.complete_ok(nullptr);
  event_ring()->RunUntilIdle();
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    const PortState& usb3_state = driver_test().driver()->GetPortState(kSecondPortNo);
    EXPECT_TRUE(usb3_state.is_connected);
    EXPECT_TRUE(usb3_state.is_USB3);
    EXPECT_TRUE(usb3_state.link_active);
  }
  ASSERT_TRUE(HasCommand());
  auto usb3_cmd = GetCommand();
  EXPECT_EQ(usb3_cmd->port, kSecondPortNo);
  EXPECT_EQ(usb3_cmd->type, CommandType::EnumerateDevice);
  EXPECT_FALSE(usb3_cmd->hub);
  usb3_cmd->completer.complete_ok(nullptr);
  event_ring()->RunUntilIdle();
}

TEST_F(EventRingHarness, Ring0BringupContinuesPollingAfterUnconnectedChangeBitGlitch) {
  bool observed_csc_cleared = false;
  bool observed_plc_cleared = false;
  bool observed_cec_cleared = false;
  bool observed_prc_cleared = false;
  bool observed_wrc_cleared = false;
  bool observed_occ_cleared = false;
  SetPortScReadHook([&] {
    if (port_sc_read_count() == 2) {
      port_sc().set_CSC(true).set_CCS(false);
    } else if (port_sc_read_count() == 4) {
      observed_csc_cleared = !port_sc().CSC() && port_sc_write_count() == 1u;
      port_sc().set_PLC(true).set_CCS(false);
    } else if (port_sc_read_count() == 6) {
      observed_plc_cleared = !port_sc().PLC() && port_sc_write_count() == 2u;
      port_sc().set_CEC(true).set_CCS(false);
    } else if (port_sc_read_count() == 8) {
      observed_cec_cleared = !port_sc().CEC() && port_sc_write_count() == 3u;
      port_sc().set_PRC(true).set_CCS(false);
    } else if (port_sc_read_count() == 10) {
      observed_prc_cleared = !port_sc().PRC() && port_sc_write_count() == 4u;
      port_sc().set_WRC(true).set_CCS(false);
    } else if (port_sc_read_count() == 12) {
      observed_wrc_cleared = !port_sc().WRC() && port_sc_write_count() == 5u;
      port_sc().set_OCC(true).set_CCS(false);
    } else if (port_sc_read_count() == 14) {
      observed_occ_cleared = !port_sc().OCC() && port_sc_write_count() == 6u;
      port_sc().set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
    }
  });
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  EXPECT_TRUE(observed_csc_cleared);
  EXPECT_TRUE(observed_plc_cleared);
  EXPECT_TRUE(observed_cec_cleared);
  EXPECT_TRUE(observed_prc_cleared);
  EXPECT_TRUE(observed_wrc_cleared);
  EXPECT_TRUE(observed_occ_cleared);
  EXPECT_GE(port_sc_read_count(), 14UL);
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  EXPECT_EQ(cmd->port, kPortNo);
  EXPECT_EQ(cmd->type, CommandType::EnumerateDevice);
  EXPECT_FALSE(cmd->hub);
}

TEST_F(EventRingHarness, Ring0BringupInitialConnectPollIsBoundedWhenEmpty) {
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  EXPECT_EQ(port_sc_read_count(), 51UL);
  EXPECT_EQ(delayed_task_count(), 50u);
  EXPECT_FALSE(HasCommand());
}

TEST_F(EventRingHarness, Ring0BringupInitialConnectPollDefersDuringEnumerationAndStopsWhenHalted) {
  constexpr uint16_t kThirdPortNo = 7;
  PORTSC port7_sc;
  size_t port7_reads = 0;
  BindPortScReg(kThirdPortNo, &port7_sc, &port7_reads, nullptr);

  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  ASSERT_EQ(pending_delayed_task_count(), 1u);

  // Trigger an active kPortNo enumeration paused in WaitForPortStatusChange().
  ConnectDevice();
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_FALSE(HasCommand());

  // kSecondPortNo attaches without an event TRB while kPortNo enumeration is active.
  second_port_sc().set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
  const size_t reads_before_deferred_poll = port_sc_read_count();
  const size_t port7_reads_before_deferred_poll = port7_reads;
  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_EQ(port_sc_read_count(), reads_before_deferred_poll);
  EXPECT_EQ(port7_reads, port7_reads_before_deferred_poll);
  EXPECT_FALSE(HasCommand());
  ASSERT_EQ(pending_delayed_task_count(), 1u);

  // Complete kPortNo's reset and enumeration so enumerating_ returns to false.
  port_sc().set_PR(false).set_PRC(true).set_PED(true).set_PLS(PORTSC::U0).set_PortSpeed(4);
  InsertPortStatusChangeEvent();
  Interrupt();
  ASSERT_TRUE(HasCommand());
  auto first_cmd = GetCommand();
  EXPECT_EQ(first_cmd->port, kPortNo);
  first_cmd->completer.complete_ok(nullptr);
  event_ring()->RunUntilIdle();

  // Now the next deferred poll scans kSecondPortNo and enumerates it.
  ASSERT_TRUE(RunNextDelayedTask());
  ASSERT_TRUE(HasCommand());
  auto second_cmd = GetCommand();
  EXPECT_EQ(second_cmd->port, kSecondPortNo);
  second_cmd->completer.complete_ok(nullptr);
  event_ring()->RunUntilIdle();

  // Connected ports (kPortNo) are skipped on subsequent polls while unconnected kThirdPortNo polls.
  ASSERT_EQ(pending_delayed_task_count(), 1u);
  const size_t connected_port_reads_before = port_sc_read_count();
  const size_t port7_reads_before = port7_reads;
  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_EQ(port_sc_read_count(), connected_port_reads_before);
  EXPECT_EQ(port7_reads, port7_reads_before + 1u);
  EXPECT_FALSE(HasCommand());

  // Once the controller stops running, a queued poll callback neither reads PORTSC nor reschedules.
  ASSERT_EQ(pending_delayed_task_count(), 1u);
  port7_sc.set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
  const size_t port7_reads_before_stop = port7_reads;
  driver_test().driver()->Shutdown(ZX_ERR_IO_NOT_PRESENT);
  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_EQ(port7_reads, port7_reads_before_stop);
  EXPECT_FALSE(HasCommand());
  EXPECT_EQ(pending_delayed_task_count(), 0u);
}

TEST_F(EventRingHarness, HandlesSurpriseRemovalInInitialConnectPoll) {
  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  ASSERT_EQ(pending_delayed_task_count(), 1u);

  // kPortNo looks ready while later kSecondPortNo reads 0xFFFFFFFF:
  // ScheduleInitialConnectPoll must abort before scheduling kPortNo onto executor_, so even
  // ClearPendingPortStatusChanges() during teardown executes zero PORTSC writes or commands.
  port_sc().set_CCS(true).set_CSC(true);
  second_port_sc().set_reg_value(UINT32_MAX);
  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_TRUE(shutdown_called());
  EXPECT_FALSE(driver_test().driver()->Running());
  EXPECT_EQ(port_sc_write_count(), 0u);
  EXPECT_FALSE(HasCommand());
  EXPECT_EQ(pending_delayed_task_count(), 0u);
  event_ring()->ClearPendingPortStatusChanges();
  EXPECT_EQ(port_sc_write_count(), 0u);
  EXPECT_FALSE(HasCommand());
}

TEST_F(EventRingHarness, StopsPollWithoutReschedulingWhenPortErrorShutsDownController) {
  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  ASSERT_EQ(pending_delayed_task_count(), 1u);

  // kPortNo reports CCS=0 and PEC=1 -> ScheduleInitialConnectPoll must still dispatch PEC, and
  // HandlePortStatusChangeEvent returns ZX_ERR_BAD_STATE, shutting down the controller while other
  // ports remain CCS=0; the trailing ScheduleInitialConnectPoll(attempt + 1) must observe
  // !Running() and not enqueue a task.
  port_sc().set_PEC(true);
  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_TRUE(shutdown_called());
  EXPECT_FALSE(driver_test().driver()->Running());
  EXPECT_TRUE(port_sc().PEC());
  EXPECT_EQ(pending_delayed_task_count(), 0u);
}

TEST_F(EventRingHarness, Ring0BringupInitialConnectPollBusyRescheduleIsBounded) {
  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  ASSERT_EQ(pending_delayed_task_count(), 1u);

  // Hold enumerating_ == true via an in-progress port reset wait and pump all 50 delayed tasks.
  ConnectDevice();
  InsertPortStatusChangeEvent();
  Interrupt();

  for (size_t i = 0; i < 50; i++) {
    ASSERT_TRUE(RunNextDelayedTask());
  }
  EXPECT_EQ(delayed_task_count(), 50u);
  EXPECT_EQ(pending_delayed_task_count(), 0u);
}

TEST_F(EventRingHarness, InitialConnectPollSkipsConnectedPortEvenWhenLinkInactive) {
  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  ASSERT_EQ(pending_delayed_task_count(), 1u);

  // USB 2.0 connect followed by a failed reset (PR=0, PED=0, CCS=1) leaves is_connected == true,
  // link_active == false, and wait_for_port_status_change_ == nullptr.
  port_sc().set_CCS(true).set_CSC(true).set_PortSpeed(3);
  InsertPortStatusChangeEvent();
  Interrupt();
  port_sc().set_PR(false).set_PED(false).set_CCS(true).set_PLS(PORTSC::Disabled);
  InsertPortStatusChangeEvent();
  Interrupt();
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    ASSERT_TRUE(driver_test().driver()->GetPortState(kPortNo).is_connected);
    ASSERT_FALSE(driver_test().driver()->GetPortState(kPortNo).link_active);
    ASSERT_FALSE(driver_test().driver()->GetPortState(kPortNo).wait_for_port_status_change_);
  }

  const size_t reads_before = port_sc_read_count();
  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_EQ(port_sc_read_count(), reads_before);
}

TEST_F(EventRingHarness, InterrupterStopCancelsPendingPostDelayedTask) {
  Interrupter& interrupter = driver_test().driver()->interrupter(1);
  const RuntimeRegisterOffset regoffset = RuntimeRegisterOffset::Get().ReadFrom(mmio_buffer());
  ASSERT_OK(interrupter.Init(1, zx_system_get_page_size(), mmio_buffer(), regoffset, kErstMax,
                             DoorbellOffset::Get().ReadFrom(mmio_buffer()), driver_test().driver(),
                             HCCPARAMS1::Get().ReadFrom(mmio_buffer()), dcbaa()));
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupter.GetIrq()));
  libsync::Completion fired_done;
  libsync::Completion restarted_done;
  std::atomic<bool> invoked = false;
  auto stop_interrupter = fit::defer([&interrupter] { interrupter.Stop(); });
  ASSERT_OK(interrupter.Start(regoffset, mmio_buffer()->View(0)));
  ASSERT_OK(InterrupterTestPeer::Flush(interrupter));

  EXPECT_OK(interrupter.PostDelayedTask(zx::time::infinite_past(),
                                        [&fired_done] { fired_done.Signal(); }));
  ASSERT_OK(fired_done.Wait(zx::sec(10)));

  auto sentinel = std::make_shared<int>(0);
  std::weak_ptr<void> weak_sentinel = sentinel;
  EXPECT_OK(interrupter.PostDelayedTask(
      zx::time::infinite(), [&invoked, sentinel = std::move(sentinel)] { invoked.store(true); }));
  EXPECT_FALSE(weak_sentinel.expired());
  interrupter.Stop();
  EXPECT_TRUE(weak_sentinel.expired());
  EXPECT_FALSE(invoked.load());
  EXPECT_EQ(interrupter.PostDelayedTask(zx::time::infinite(), [&invoked] { invoked.store(true); }),
            ZX_ERR_IO_NOT_PRESENT);

  // Stopping cancels queued tasks cleanly without preventing a subsequent
  // Start()/PostDelayedTask().
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupter.GetIrq()));
  ASSERT_OK(interrupter.Start(regoffset, mmio_buffer()->View(0)));
  ASSERT_OK(InterrupterTestPeer::Flush(interrupter));
  ASSERT_OK(interrupter.PostDelayedTask(zx::time::infinite_past(),
                                        [&restarted_done] { restarted_done.Signal(); }));
  ASSERT_OK(restarted_done.Wait(zx::sec(10)));
}

class SinglePortEventRingHarness : public EventRingHarness {
 public:
  uint8_t MaxPorts() const override { return 1; }
};

TEST_F(SinglePortEventRingHarness, InitialConnectPollNotScheduledWhenAllPortsConnectedAtBringup) {
  PORTSC port1_sc;
  port1_sc.set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
  size_t port1_reads = 0;
  BindPortScReg(1, &port1_sc, &port1_reads, nullptr);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  EXPECT_EQ(delayed_task_count(), 0u);
  EXPECT_EQ(port1_reads, 1u);
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  EXPECT_EQ(cmd->port, 1u);
}

TEST_F(SinglePortEventRingHarness, InitialConnectPollStopsEarlyWhenAllPortsConnect) {
  PORTSC port1_sc;
  size_t port1_reads = 0;
  BindPortScReg(1, &port1_sc, &port1_reads, nullptr, [&] {
    if (port1_reads == 2) {
      port1_sc.set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
    }
  });
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  // Read 1: Ring0Bringup initial scan; Read 2: Poll 0 detects CCS=1; Read 3:
  // HandlePortStatusChangeEvent.
  EXPECT_EQ(port1_reads, 3u);
  EXPECT_EQ(delayed_task_count(), 1u);
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  EXPECT_EQ(cmd->port, 1u);
}

TEST_F(SinglePortEventRingHarness, InitialConnectPollContinuesIfPortBouncesUnconnected) {
  PORTSC port1_sc;
  size_t port1_reads = 0;
  BindPortScReg(1, &port1_sc, &port1_reads, nullptr, [&] {
    if (port1_reads == 2 || port1_reads == 5) {
      // Read 2: transient CCS=1 seen by ScheduleInitialConnectPoll(); read 5: stable attach.
      port1_sc.set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
    } else if (port1_reads == 3 || port1_reads == 4) {
      // Read 3 (HandlePortStatusChangeEvent) sees bounce back to disconnected; read 4 (next poll)
      // still disconnected.
      port1_sc.set_CCS(false).set_PED(false);
    }
  });
  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  EXPECT_EQ(port1_reads, 1u);
  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_EQ(port1_reads, 3u);
  EXPECT_FALSE(HasCommand());
  ASSERT_EQ(pending_delayed_task_count(), 1u);

  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_EQ(port1_reads, 4u);
  EXPECT_FALSE(HasCommand());
  ASSERT_EQ(pending_delayed_task_count(), 1u);

  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_EQ(port1_reads, 6u);
  EXPECT_EQ(pending_delayed_task_count(), 0u);
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  EXPECT_EQ(cmd->port, 1u);
}

class MaxPortsEventRingHarness : public EventRingHarness {
 public:
  uint8_t MaxPorts() const override { return 255; }
};

TEST_F(MaxPortsEventRingHarness, HandlesMaxPorts255BringupPollAndClearPendingChanges) {
  PORTSC port255_sc;
  size_t port255_reads = 0;
  BindPortScReg(255, &port255_sc, &port255_reads, nullptr, [&] {
    if (port255_reads == 3) {
      port255_sc.set_CCS(true).set_PED(true).set_PR(false).set_PLS(PORTSC::U0).set_PortSpeed(4);
    }
  });
  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  // Read 1 verifies Ring0Bringup's 1..MaxPorts initial scan visits port 255 without wrapping
  // uint8_t.
  EXPECT_EQ(port255_reads, 1u);
  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_EQ(port255_reads, 2u);
  ASSERT_FALSE(HasCommand());
  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_EQ(port255_reads, 4u);
  ASSERT_TRUE(HasCommand());
  auto cmd = GetCommand();
  EXPECT_EQ(cmd->port, 255u);
  EXPECT_EQ(cmd->type, CommandType::EnumerateDevice);

  // Also verify ClearPendingPortStatusChanges() iterates 1..255 cleanly without uint8_t wraparound.
  bool aborted_port255 = false;
  fpromise::bridge<TRB*, zx_status_t> wait_bridge;
  event_ring()->ScheduleTask(wait_bridge.consumer.promise().discard_value().or_else(
      [&aborted_port255](const zx_status_t& status) -> fpromise::result<void, zx_status_t> {
        aborted_port255 = (status == ZX_ERR_IO_NOT_PRESENT);
        return fpromise::ok();
      }));
  auto wait_ctx = driver_test().driver()->GetCommandRing()->AllocateContext();
  ASSERT_NE(wait_ctx, nullptr);
  wait_ctx->completer = std::move(wait_bridge.completer);
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    driver_test().driver()->GetPortState(255).wait_for_port_status_change_ = std::move(wait_ctx);
  }
  event_ring()->ClearPendingPortStatusChanges();
  EXPECT_TRUE(aborted_port255);
}

TEST_F(SinglePortEventRingHarness, InitialConnectPollReturnsEarlyWhenNoPollablePortsRemain) {
  PORTSC port1_sc;
  size_t port1_reads = 0;
  BindPortScReg(1, &port1_sc, &port1_reads, nullptr);
  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  EXPECT_EQ(port1_reads, 1u);
  ASSERT_EQ(pending_delayed_task_count(), 1u);

  // Port 1 connects via interrupt before the queued poll callback executes, leaving zero
  // pollable ports when the callback wakes.
  port1_sc.set_CCS(true).set_CSC(true).set_PED(true).set_PLS(PORTSC::U0).set_PortSpeed(4);
  InsertPortStatusChangeEvent(1);
  Interrupt();
  const size_t reads_before_poll = port1_reads;

  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_EQ(port1_reads, reads_before_poll);
  EXPECT_EQ(pending_delayed_task_count(), 0u);
}

TEST_F(EventRingHarness, TransferEventCompletionScopeBlocksWaitForTransferCompletions) {
  InitSlot(1);
  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);
  struct TransferCompletionState {
    Endpoint* ep = nullptr;
    libsync::Completion start_wait;
    libsync::Completion wait_done;
    bool callback_ran = false;
    bool aborted = false;
    zx_status_t transfer_status = ZX_ERR_INTERNAL;
  } completion_state;
  {
    fbl::AutoLock _(&state->transaction_lock());
    completion_state.ep = &state->GetEndpoint(0);
  }

  TRB* start = trb();
  TRB trb{};
  trb.ptr = kFakeTrb;
  Control::FromTRB(&trb).set_Type(Control::TransferEvent).ToTrb(&trb);
  auto* evt = static_cast<TransferEvent*>(&trb);
  evt->set_SlotID(1);
  evt->set_EndpointID(2);
  evt->set_CompletionCode(CommandCompletionEvent::Success);
  evt->set_TransferLength(kFinalTransferLength);
  AddTRB(trb);

  std::thread waiter([&completion_state] {
    completion_state.start_wait.Wait();
    completion_state.ep->WaitForTransferCompletions();
    completion_state.wait_done.Signal();
  });
  auto join_waiter = fit::defer([&completion_state, &waiter] {
    completion_state.start_wait.Signal();
    if (waiter.joinable()) {
      waiter.join();
    }
  });

  auto ctx = AllocateContext();
  ctx->trb = start;
  std::optional<TestRequest> request;
  ASSERT_OK(AllocateRequest(&request, 1, zx_system_get_page_size(), 0,
                            [&completion_state](TestRequest req) {
                              if (completion_state.aborted) {
                                return;
                              }
                              completion_state.callback_ran = true;
                              completion_state.transfer_status = req.request()->response.status;
                              completion_state.start_wait.Signal();
                              // HandleTransferInterrupt() holds completion
                              // scope across RequestComplete(); this waits
                              // until the waiter registers on active > 0, and
                              // wait_done stays unset until this returns.
                              completion_state.ep->WaitForTransferCompletionWaiterForTesting();
                              EXPECT_FALSE(completion_state.wait_done.signaled());
                            }));
  ASSERT_TRUE(request.has_value());
  ctx->request = Borrow(std::move(*request));
  AddContext(std::move(ctx));
  auto drain_if_uncompleted = fit::defer([&] {
    if (!completion_state.callback_ran) {
      completion_state.aborted = true;
      for (auto& pending : TakePendingTRBs()) {
        if (pending.request.has_value()) {
          completion_state.ep->RequestComplete(ZX_ERR_CANCELED, 0, std::move(*pending.request));
        }
      }
    }
  });
  SetCompletion(reinterpret_cast<TRB*>(kFakeTrbVirt));

  Interrupt();

  ASSERT_TRUE(completion_state.callback_ran);
  EXPECT_OK(completion_state.transfer_status);
  completion_state.wait_done.Wait();
  join_waiter.call();
}

void ExpectSingleCompletion(const fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint>& client,
                            zx_status_t expected_status) {
  StallEventHandler handler;
  ASSERT_TRUE(handler.HandleOneEvent(client).ok());
  ASSERT_EQ(handler.completions.size(), 1u);
  ASSERT_TRUE(handler.completions[0].status().has_value());
  EXPECT_STATUS(*handler.completions[0].status(), expected_status);
}

void ExpectNoCompletion(const fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint>& client) {
  zx_signals_t observed = 0;
  EXPECT_EQ(client.channel().wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(), &observed),
            ZX_ERR_TIMED_OUT);
}

bool RingResynchronize(const fbl::RefPtr<DeviceState>& state, uint8_t ep_idx) {
  fbl::AutoLock _(&state->transaction_lock());
  return state->GetEndpoint(ep_idx).transfer_ring().resynchronize();
}

TEST_F(EventRingHarness, NonIsochronousStoppedPreservesPendingTrbsAndHandlesIdle) {
  InitSlot(1);
  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);

  auto ep0_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto bulk_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto intr_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  TRB* fake_trb = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_TRUE(state->GetEndpoint().transfer_ring().active());
    ASSERT_OK(state->GetEndpoint().Connect(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                           std::move(ep0_endpoints.server), state));
    ASSERT_OK(state->GetEndpoint(0).Connect(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                            std::move(bulk_endpoints.server), state));
    ASSERT_OK(state->GetEndpoint(1).Connect(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                            std::move(intr_endpoints.server), state));
    ASSERT_FALSE(state->GetEndpoint().transfer_ring().IsIsochronous());
    ASSERT_FALSE(state->GetEndpoint(0).transfer_ring().IsIsochronous());
    ASSERT_FALSE(state->GetEndpoint(1).transfer_ring().IsIsochronous());
    fake_trb = state->GetEndpoint(0).transfer_ring().PhysToVirt(kFakeTrb);
    state->GetEndpoint(0).transfer_ring().set_resynchronize(true);
  }

  struct EndpointCase {
    const char* name;
    uint8_t endpoint_id;
    usb::EndpointType ep_type;
    const fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint>* client;
  };
  const EndpointCase endpoints[] = {
      {"ep0", 1, usb::EndpointType::CONTROL, &ep0_endpoints.client},
      {"bulk", 2, usb::EndpointType::BULK, &bulk_endpoints.client},
      {"interrupt", 3, usb::EndpointType::INTERRUPT, &intr_endpoints.client},
  };
  const uint32_t codes[] = {
      CommandCompletionEvent::Stopped,
      CommandCompletionEvent::StoppedLengthInvalid,
      CommandCompletionEvent::StoppedShortPacket,
  };

  SetCompletion(fake_trb);
  const size_t initial_phys_to_virt = phys_to_virt_count();
  for (const EndpointCase& ep_case : endpoints) {
    for (uint32_t code : codes) {
      for (zx_paddr_t trb_ptr : {kFakeTrb, zx_paddr_t{0}}) {
        for (bool enqueue_pending : {false, true}) {
          SCOPED_TRACE(testing::Message() << ep_case.name << " code=" << code << " ptr=" << trb_ptr
                                          << " pending=" << enqueue_pending);
          if (enqueue_pending) {
            EnqueuePendingFidlRequest(ep_case.ep_type);
          }
          AddTransferEvent(ep_case.endpoint_id, code, trb_ptr);
          Interrupt();
          ExpectNoCompletion(*ep_case.client);
          EXPECT_EQ(phys_to_virt_count(), initial_phys_to_virt);
          EXPECT_EQ(complete_trb_count(), 0u);
          EXPECT_EQ(take_pending_trbs_count(), 0u);
          EXPECT_EQ(take_pending_trbs_until_count(), 0u);
          if (enqueue_pending) {
            EXPECT_EQ(TakePendingTRBs().size_slow(), 1u);
          }
        }
      }
    }
  }

  {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_TRUE(state->GetEndpoint(0).transfer_ring().resynchronize());
    EXPECT_TRUE(state->GetEndpoint(0).transfer_ring().TakePendingTRBs().is_empty());
    EXPECT_FALSE(state->GetEndpoint(0).transfer_ring().resynchronize());
  }
  EXPECT_FALSE(shutdown_called());

  ep0_endpoints.client.reset();
  bulk_endpoints.client.reset();
  intr_endpoints.client.reset();
  driver_test().runtime().RunUntilIdle();
}

TEST_F(EventRingHarness, MissedServiceErrorSetsResynchronizeBeforeRequestComplete) {
  InitSlot(1);
  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);
  Endpoint* ep = nullptr;
  TransferRing* ring = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    ep = &state->GetEndpoint(0);
    ring = &ep->transfer_ring();
    ring->SetIsochronous();
  }

  enum class CallbackState { kPending, kCompleted, kAborted };
  CallbackState callback_state = CallbackState::kPending;
  std::optional<TestRequest> request;
  // resynchronize_ is armed before releasing transaction_lock() and calling
  // RequestComplete(), so draining inside the callback clears it without being
  // overwritten on return.
  ASSERT_OK(AllocateRequest(&request, /*device_id=*/1, /*data_size=*/64, /*endpoint=*/1,
                            [&callback_state, &state](TestRequest req) {
                              if (callback_state == CallbackState::kAborted) {
                                return;
                              }
                              callback_state = CallbackState::kCompleted;
                              EXPECT_STATUS(req.request()->response.status,
                                            ZX_ERR_IO_MISSED_DEADLINE);
                              fbl::AutoLock _(&state->transaction_lock());
                              TransferRing& ep_ring = state->GetEndpoint(0).transfer_ring();
                              EXPECT_TRUE(ep_ring.resynchronize());
                              EXPECT_TRUE(ep_ring.TakePendingTRBs().is_empty());
                              EXPECT_FALSE(ep_ring.resynchronize());
                            }));
  ASSERT_TRUE(request.has_value());
  auto ctx = AllocateContext();
  ctx->trb = trb();
  ctx->request = Borrow(std::move(*request));
  AddContext(std::move(ctx));
  auto drain_if_uncompleted = fit::defer([&] {
    if (callback_state == CallbackState::kPending) {
      callback_state = CallbackState::kAborted;
      for (auto& pending : TakePendingTRBs()) {
        if (pending.request.has_value()) {
          ep->RequestComplete(ZX_ERR_CANCELED, 0, std::move(*pending.request));
        }
      }
    }
  });

  SetCompletion(nullptr);
  AddTransferEvent(/*endpoint_id=*/2, CommandCompletionEvent::MissedServiceError, 0);
  Interrupt();

  EXPECT_EQ(callback_state, CallbackState::kCompleted);
  EXPECT_FALSE(shutdown_called());
  EXPECT_FALSE(ring->resynchronize());
}

TEST_F(EventRingHarness, MissedServiceErrorResynchronizeIsIsolatedPerRing) {
  InitSlot(1);
  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);

  auto isoch_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto bulk_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto isoch2_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  TRB* fake_trb = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    state->GetEndpoint(0).transfer_ring().SetIsochronous();
    state->GetEndpoint(2).transfer_ring().SetIsochronous();
    ASSERT_OK(state->GetEndpoint(0).Connect(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                            std::move(isoch_endpoints.server), state));
    ASSERT_OK(state->GetEndpoint(1).Connect(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                            std::move(bulk_endpoints.server), state));
    ASSERT_OK(state->GetEndpoint(2).Connect(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                            std::move(isoch2_endpoints.server), state));
    fake_trb = state->GetEndpoint(0).transfer_ring().PhysToVirt(kFakeTrb);
  }

  EnqueuePendingFidlRequest(usb::EndpointType::ISOCHRONOUS);
  SetCompletion(nullptr);
  AddTransferEvent(/*endpoint_id=*/2, CommandCompletionEvent::MissedServiceError, 0);
  Interrupt();
  ASSERT_NO_FATAL_FAILURE(
      ExpectSingleCompletion(isoch_endpoints.client, ZX_ERR_IO_MISSED_DEADLINE));
  EXPECT_TRUE(RingResynchronize(state, 0));
  EXPECT_FALSE(RingResynchronize(state, 1));
  EXPECT_FALSE(RingResynchronize(state, 2));
  EXPECT_EQ(TakePendingTRBs().size_slow(), 0u);

  // Bulk DCI 3 Success must neither inherit nor clear DCI 2's resynchronize_.
  EnqueuePendingFidlRequest(usb::EndpointType::BULK);
  SetCompletion(fake_trb);
  AddTransferEvent(/*endpoint_id=*/3, CommandCompletionEvent::Success, kFakeTrb);
  Interrupt();
  ASSERT_NO_FATAL_FAILURE(ExpectSingleCompletion(bulk_endpoints.client, ZX_OK));
  EXPECT_EQ(take_pending_trbs_until_count(), 0u);
  EXPECT_TRUE(RingResynchronize(state, 0));
  EXPECT_EQ(TakePendingTRBs().size_slow(), 0u);

  // Isoch DCI 4 Stopped must leave its TD and DCI 2's resynchronize_ intact.
  const size_t before_stopped_phys_to_virt = phys_to_virt_count();
  EnqueuePendingFidlRequest(usb::EndpointType::ISOCHRONOUS);
  AddTransferEvent(/*endpoint_id=*/4, CommandCompletionEvent::Stopped, kFakeTrb);
  Interrupt();
  ExpectNoCompletion(isoch2_endpoints.client);
  EXPECT_EQ(phys_to_virt_count(), before_stopped_phys_to_virt);
  EXPECT_EQ(take_pending_trbs_until_count(), 0u);
  EXPECT_TRUE(RingResynchronize(state, 0));
  EXPECT_EQ(TakePendingTRBs().size_slow(), 1u);

  // DCI 2 Success resynchronizes once; a follow-up Success does not.
  EnqueuePendingFidlRequest(usb::EndpointType::ISOCHRONOUS);
  AddTransferEvent(/*endpoint_id=*/2, CommandCompletionEvent::Success, kFakeTrb);
  Interrupt();
  ASSERT_NO_FATAL_FAILURE(ExpectSingleCompletion(isoch_endpoints.client, ZX_OK));
  EXPECT_EQ(take_pending_trbs_until_count(), 1u);
  EXPECT_FALSE(RingResynchronize(state, 0));

  EnqueuePendingFidlRequest(usb::EndpointType::ISOCHRONOUS);
  AddTransferEvent(/*endpoint_id=*/2, CommandCompletionEvent::Success, kFakeTrb);
  Interrupt();
  ASSERT_NO_FATAL_FAILURE(ExpectSingleCompletion(isoch_endpoints.client, ZX_OK));
  EXPECT_EQ(take_pending_trbs_until_count(), 1u);
  EXPECT_FALSE(RingResynchronize(state, 0));
  EXPECT_FALSE(shutdown_called());

  isoch_endpoints.client.reset();
  bulk_endpoints.client.reset();
  isoch2_endpoints.client.reset();
  driver_test().runtime().RunUntilIdle();
}

TEST_F(EventRingHarness, IsochronousStoppedPreservesPendingTrbsAndResynchronize) {
  InitSlot(1);
  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);

  auto isoch_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto isoch2_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  TRB* fake_trb = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    state->GetEndpoint(0).transfer_ring().SetIsochronous();
    state->GetEndpoint(2).transfer_ring().SetIsochronous();
    ASSERT_OK(state->GetEndpoint(0).Connect(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                            std::move(isoch_endpoints.server), state));
    ASSERT_OK(state->GetEndpoint(2).Connect(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                            std::move(isoch2_endpoints.server), state));
    fake_trb = state->GetEndpoint(0).transfer_ring().PhysToVirt(kFakeTrb);
  }
  struct IsochTarget {
    uint8_t dci;
    uint8_t ep_idx;
    const fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint>* client;
  };
  const IsochTarget targets[] = {
      {2, 0, &isoch_endpoints.client},
      {4, 2, &isoch2_endpoints.client},
  };
  struct StoppedCase {
    const char* name;
    uint32_t code;
    zx_paddr_t trb_ptr;
  };
  size_t expected_resyncs = 0;
  for (const StoppedCase& c : {
           StoppedCase{"stopped", CommandCompletionEvent::Stopped, kFakeTrb},
           StoppedCase{"stopped_length_invalid_null_ptr",
                       CommandCompletionEvent::StoppedLengthInvalid, 0},
           StoppedCase{"stopped_length_invalid_non_null_ptr",
                       CommandCompletionEvent::StoppedLengthInvalid, kFakeTrb},
           StoppedCase{"stopped_short_packet", CommandCompletionEvent::StoppedShortPacket,
                       kFakeTrb},
       }) {
    SCOPED_TRACE(c.name);
    for (const IsochTarget& t : targets) {
      EnqueuePendingFidlRequest(usb::EndpointType::ISOCHRONOUS);
      SetCompletion(nullptr);
      AddTransferEvent(t.dci, CommandCompletionEvent::MissedServiceError, 0);
      Interrupt();
      ASSERT_NO_FATAL_FAILURE(ExpectSingleCompletion(*t.client, ZX_ERR_IO_MISSED_DEADLINE));
      EXPECT_TRUE(RingResynchronize(state, t.ep_idx));
    }
    EXPECT_EQ(TakePendingTRBs().size_slow(), 0u);

    // Stopped* leaves pending TDs and resynchronize_ intact without calling
    // PhysToVirt(), TakePendingTRBsUntil(), or OnCompletion().
    const size_t before_phys_to_virt = phys_to_virt_count();
    EnqueuePendingFidlRequest(usb::EndpointType::ISOCHRONOUS);
    SetCompletion(fake_trb);
    AddTransferEvent(/*endpoint_id=*/2, c.code, c.trb_ptr);
    Interrupt();
    ExpectNoCompletion(isoch_endpoints.client);
    EXPECT_EQ(phys_to_virt_count(), before_phys_to_virt);
    EXPECT_EQ(take_pending_trbs_until_count(), expected_resyncs);
    EXPECT_TRUE(RingResynchronize(state, 0));
    EXPECT_TRUE(RingResynchronize(state, 2));

    // Draining DCI 2 (as UsbHciCancelAllAsync() does) clears only DCI 2's
    // resynchronize_ and returns the unpopped TD from the shared fake queue.
    {
      fbl::AutoLock _(&state->transaction_lock());
      EXPECT_EQ(state->GetEndpoint(0).transfer_ring().TakePendingTRBs().size_slow(), 1u);
    }
    EXPECT_FALSE(RingResynchronize(state, 0));
    EXPECT_TRUE(RingResynchronize(state, 2));

    // DCI 4 Success still resynchronizes once and clears DCI 4.
    EnqueuePendingFidlRequest(usb::EndpointType::ISOCHRONOUS);
    AddTransferEvent(/*endpoint_id=*/4, CommandCompletionEvent::Success, kFakeTrb);
    Interrupt();
    ASSERT_NO_FATAL_FAILURE(ExpectSingleCompletion(isoch2_endpoints.client, ZX_OK));
    ++expected_resyncs;
    EXPECT_EQ(take_pending_trbs_until_count(), expected_resyncs);
    EXPECT_FALSE(RingResynchronize(state, 2));
  }

  // If CancelAll does not drain (e.g., canceled promise or ring-token
  // mismatch), a later Success on DCI 2 still sees resynchronize_ and
  // resynchronizes once.
  EnqueuePendingFidlRequest(usb::EndpointType::ISOCHRONOUS);
  SetCompletion(nullptr);
  AddTransferEvent(/*endpoint_id=*/2, CommandCompletionEvent::MissedServiceError, 0);
  Interrupt();
  ASSERT_NO_FATAL_FAILURE(
      ExpectSingleCompletion(isoch_endpoints.client, ZX_ERR_IO_MISSED_DEADLINE));
  SetCompletion(fake_trb);
  AddTransferEvent(/*endpoint_id=*/2, CommandCompletionEvent::Stopped, kFakeTrb);
  Interrupt();
  EXPECT_TRUE(RingResynchronize(state, 0));
  EnqueuePendingFidlRequest(usb::EndpointType::ISOCHRONOUS);
  AddTransferEvent(/*endpoint_id=*/2, CommandCompletionEvent::Success, kFakeTrb);
  Interrupt();
  ASSERT_NO_FATAL_FAILURE(ExpectSingleCompletion(isoch_endpoints.client, ZX_OK));
  ++expected_resyncs;
  EXPECT_EQ(take_pending_trbs_until_count(), expected_resyncs);
  EXPECT_FALSE(RingResynchronize(state, 0));
  EXPECT_FALSE(shutdown_called());

  isoch_endpoints.client.reset();
  isoch2_endpoints.client.reset();
  driver_test().runtime().RunUntilIdle();
}

TEST_F(EventRingHarness, LostTrbDrainsWithoutAdvancingDequeuePointer) {
  InitSlot(1);
  auto state = driver_test().driver()->GetDeviceState(0);
  ASSERT_TRUE(state);

  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_OK(state->GetEndpoint(0).Connect(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                            std::move(endpoints.server), state));
  }

  EnqueuePendingFidlRequest(usb::EndpointType::BULK);
  EnqueuePendingFidlRequest(usb::EndpointType::BULK);

  // Trigger CompleteTRB() -> ZX_ERR_IO ("Lost a TRB!") and verify
  // TakePendingTRBs(false) is used.
  SetCompletion(nullptr);
  AddTransferEvent(/*endpoint_id=*/2, CommandCompletionEvent::Success, kFakeTrb);
  Interrupt();

  EXPECT_EQ(last_take_pending_advance_dequeue(), std::optional<bool>(false));
  for (size_t i = 0; i < 2; ++i) {
    ASSERT_NO_FATAL_FAILURE(ExpectSingleCompletion(endpoints.client, ZX_ERR_IO));
  }

  endpoints.client.reset();
  driver_test().runtime().RunUntilIdle();
}

TEST_F(SinglePortEventRingHarness, PortStatusChangeEventShutsDownOnSurpriseRemoval) {
  PORTSC port1_sc;
  size_t port1_writes = 0;
  BindPortScReg(1, &port1_sc, nullptr, &port1_writes);
  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());

  port1_sc.set_reg_value(UINT32_MAX);
  InsertPortStatusChangeEvent(1);
  EXPECT_OK(Interrupt());
  EXPECT_EQ(shutdown_status(), std::optional<zx_status_t>(ZX_ERR_IO_NOT_PRESENT));
  EXPECT_EQ(shutdown_count(), 1u);
  EXPECT_FALSE(driver_test().driver()->Running());
  EXPECT_EQ(port1_writes, 0u);
  EXPECT_FALSE(HasCommand());
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    const PortState& ps1 = driver_test().driver()->GetPortState(1);
    EXPECT_FALSE(ps1.is_connected);
    EXPECT_FALSE(ps1.is_USB3);
  }
  // HandlePortStatusChangeEvent() itself fails with ZX_ERR_IO_NOT_PRESENT
  // rather than leaving its promise pending, and does not shut down again.
  EXPECT_EQ(RunPromiseUntilIdle(EventRingTestPeer::HandlePortStatusChangeEvent(*event_ring(), 1)),
            std::optional<zx_status_t>(ZX_ERR_IO_NOT_PRESENT));
  EXPECT_EQ(shutdown_count(), 1u);
  EXPECT_EQ(port1_writes, 0u);
}

TEST_F(SinglePortEventRingHarness, DisconnectClearsSlotId) {
  PORTSC port1_sc;
  BindPortScReg(1, &port1_sc, nullptr, nullptr);
  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    PortState& ps1 = driver_test().driver()->GetPortState(1);
    ps1.is_connected = true;
    ps1.link_active = true;
    ps1.is_USB3 = true;
    ps1.slot_id = 7;
  }

  port1_sc.set_CCS(false).set_CSC(true).set_PED(false);
  InsertPortStatusChangeEvent(1);
  EXPECT_OK(Interrupt());
  EXPECT_EQ(offline_slots(), (std::vector<uint32_t>{7u}));
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    const PortState& ps1 = driver_test().driver()->GetPortState(1);
    EXPECT_FALSE(ps1.is_connected);
    EXPECT_FALSE(ps1.link_active);
    EXPECT_FALSE(ps1.is_USB3);
    EXPECT_EQ(ps1.slot_id, 0u);
  }

  // A second disconnect on the same port must not call DeviceOffline() again.
  // The fake DeviceOffline() never clears slot_id (the real one normally does
  // via DisableSlotCommand()), so this checks DisconnectPort()'s own clear.
  port1_sc.set_CCS(false).set_CSC(true).set_PED(false);
  InsertPortStatusChangeEvent(1);
  EXPECT_OK(Interrupt());
  EXPECT_EQ(offline_slots(), (std::vector<uint32_t>{7u}));
}

TEST_F(SinglePortEventRingHarness, SchedulePortStatusChangeShutsDownOnAllocateContextOom) {
  PORTSC port1_sc;
  size_t port1_reads = 0;
  size_t port1_writes = 0;
  BindPortScReg(1, &port1_sc, &port1_reads, &port1_writes);
  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());
  ASSERT_EQ(pending_delayed_task_count(), 1u);

  const size_t reads_before = port1_reads;
  auto restore_alloc = fit::defer([this] {
    driver_test().driver()->GetCommandRing()->SetFailAllocateContextForTesting(false);
  });
  driver_test().driver()->GetCommandRing()->SetFailAllocateContextForTesting(true);
  port1_sc.set_CCS(true).set_CSC(true).set_PED(true).set_PLS(PORTSC::U0).set_PortSpeed(4);
  ASSERT_TRUE(RunNextDelayedTask());
  EXPECT_EQ(shutdown_status(), std::optional<zx_status_t>(ZX_ERR_NO_MEMORY));
  EXPECT_EQ(shutdown_count(), 1u);
  // Only ScheduleInitialConnectPoll() read PORTSC; SchedulePortStatusChange()
  // shut down on OOM without scheduling HandlePortStatusChangeEvent().
  EXPECT_EQ(port1_reads, reads_before + 1u);
  EXPECT_EQ(port1_writes, 0u);
  EXPECT_FALSE(HasCommand());
  EXPECT_EQ(pending_delayed_task_count(), 0u);

  // A subsequent OOM once no longer running does not invoke Shutdown() again.
  EventRingTestPeer::SchedulePortStatusChange(*event_ring(), 1);
  EXPECT_EQ(shutdown_count(), 1u);
}

TEST_F(SinglePortEventRingHarness, SchedulePortStatusChangeRetryShutsDownOnAllocateContextOom) {
  PORTSC port1_sc;
  size_t port1_writes = 0;
  BindPortScReg(1, &port1_sc, nullptr, &port1_writes);
  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());

  // Leave port 1 connected (is_connected = true, so IsPortPollable() is false)
  // and parked in WaitForPortStatusChange().
  port1_sc.set_CCS(true)
      .set_CSC(true)
      .set_PED(false)
      .set_PR(false)
      .set_PLS(PORTSC::Polling)
      .set_PortSpeed(3);
  InsertPortStatusChangeEvent(1);
  EXPECT_OK(Interrupt());
  ASSERT_FALSE(HasCommand());
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    const PortState& ps1 = driver_test().driver()->GetPortState(1);
    ASSERT_TRUE(ps1.is_connected);
    ASSERT_NE(ps1.wait_for_port_status_change_, nullptr);
  }

  // Complete the wait while AllocateContext() fails; the retry call to
  // SchedulePortStatusChange(1, /*preempt=*/true) must shut down with
  // ZX_ERR_NO_MEMORY rather than silently dropping the retry.
  const size_t writes_before_retry = port1_writes;
  auto restore_alloc = fit::defer([this] {
    driver_test().driver()->GetCommandRing()->SetFailAllocateContextForTesting(false);
  });
  driver_test().driver()->GetCommandRing()->SetFailAllocateContextForTesting(true);
  port1_sc.set_PR(false).set_PRC(true).set_PED(true).set_PLS(PORTSC::U0).set_PortSpeed(3);
  InsertPortStatusChangeEvent(1);
  EXPECT_OK(Interrupt());
  EXPECT_EQ(shutdown_status(), std::optional<zx_status_t>(ZX_ERR_NO_MEMORY));
  EXPECT_EQ(shutdown_count(), 1u);
  EXPECT_EQ(port1_writes, writes_before_retry);
  EXPECT_FALSE(HasCommand());
}

TEST_F(SinglePortEventRingHarness, WaitForPortStatusChangeShutsDownOnAllocateContextOom) {
  PORTSC port1_sc;
  bool fail_next_alloc = false;
  auto restore_alloc = fit::defer([this] {
    driver_test().driver()->GetCommandRing()->SetFailAllocateContextForTesting(false);
  });
  BindPortScReg(1, &port1_sc, nullptr, nullptr, [&] {
    if (fail_next_alloc) {
      fail_next_alloc = false;
      driver_test().driver()->GetCommandRing()->SetFailAllocateContextForTesting(true);
    }
  });
  set_defer_delayed_tasks(true);
  driver_test().driver()->SignalBringupForTesting();
  ASSERT_OK(Ring0Bringup());

  // Trigger needs_enum (USB 2.0 Polling) and inject AllocateContext() OOM just
  // before WaitForPortStatusChange() allocates its wait context.
  port1_sc.set_CCS(true)
      .set_CSC(true)
      .set_PED(false)
      .set_PR(false)
      .set_PLS(PORTSC::Polling)
      .set_PortSpeed(3);
  InsertPortStatusChangeEvent(1);
  fail_next_alloc = true;
  EXPECT_OK(Interrupt());
  EXPECT_FALSE(fail_next_alloc);
  EXPECT_EQ(shutdown_status(), std::optional<zx_status_t>(ZX_ERR_NO_MEMORY));
  EXPECT_EQ(shutdown_count(), 1u);
  EXPECT_FALSE(HasCommand());
  {
    fbl::AutoLock l(&driver_test().driver()->port_state_mutex());
    const PortState& ps1 = driver_test().driver()->GetPortState(1);
    EXPECT_TRUE(ps1.is_connected);
    EXPECT_EQ(ps1.wait_for_port_status_change_, nullptr);
  }
  // A direct call once stopped still propagates ZX_ERR_NO_MEMORY without
  // invoking Shutdown() a second time.
  EXPECT_EQ(RunPromiseUntilIdle(EventRingTestPeer::WaitForPortStatusChange(*event_ring(), 1)),
            std::optional<zx_status_t>(ZX_ERR_NO_MEMORY));
  EXPECT_EQ(shutdown_count(), 1u);
}

}  // namespace

}  // namespace usb_xhci
