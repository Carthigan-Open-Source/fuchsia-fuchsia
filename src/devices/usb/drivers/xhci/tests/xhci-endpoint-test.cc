// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/xhci/xhci-endpoint.h"

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/fake-bti/cpp/fake-bti.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/sync/cpp/completion.h>

#include <array>
#include <atomic>
#include <cstddef>
#include <list>
#include <optional>
#include <thread>
#include <utility>
#include <vector>

#include <fake-dma-buffer/fake-dma-buffer.h>

#include "src/devices/usb/drivers/xhci/tests/test-env.h"
#include "src/devices/usb/drivers/xhci/xhci-device-state.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_xhci {

namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;

struct FakeTRB : TRB {
  std::vector<TRB> contig;
};

constexpr uint32_t kDeviceId = 0;
constexpr uint32_t kSlot = kDeviceId + 1;
constexpr uint32_t kPort = 0;

class CompletionCatcher : public fidl::SyncEventHandler<fendpoint::Endpoint> {
 public:
  void OnCompletion(fidl::Event<fendpoint::Endpoint::OnCompletion>& event) override {
    for (const auto& completion : event.completion()) {
      statuses_.push_back(completion.status());
    }
  }

  const std::vector<std::optional<zx_status_t>>& statuses() const { return statuses_; }

 private:
  std::vector<std::optional<zx_status_t>> statuses_;
};

class EndpointHarness : public ::testing::Test {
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
  }

  void Init(uint8_t ep_addr, std::optional<fuchsia_hardware_usb_descriptor::EndpointType> ep_type =
                                 fuchsia_hardware_usb_descriptor::EndpointType::kBulk) {
    loop_.StartThread("ep-thread");
    ep_ = std::make_unique<Endpoint>(driver_test().driver(), kDeviceId, ep_addr);
    if (ep_type.has_value()) {
      ep_->set_ep_type(*ep_type);
    }
    EXPECT_OK(ep_->Init(nullptr, nullptr));

    // Connect client
    auto endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
    ASSERT_OK(ep_->Connect(loop_.dispatcher(), std::move(endpoints.server)));
    client_.Bind(std::move(endpoints.client));
  }

  void RegisterTestVmo(uint64_t id, size_t size) { RegisterTestVmo(client_, id, size); }

  static void RegisterTestVmo(fidl::SyncClient<fendpoint::Endpoint>& client, uint64_t id,
                              size_t size) {
    std::vector<fendpoint::VmoInfo> vmo_info;
    vmo_info.emplace_back().id(id).size(size);
    fidl::Result<fendpoint::Endpoint::RegisterVmos> result =
        client->RegisterVmos({std::move(vmo_info)});
    ASSERT_TRUE(result.is_ok());
  }

  void ConfigureIsochronousEndpoint(uint16_t max_packet_size, uint8_t max_burst_size = 0,
                                    fdescriptor::UsbSpeed speed = fdescriptor::UsbSpeed::kSuper) {
    ep_->transfer_ring().SetIsochronous();
    auto state = driver_test().driver()->GetDeviceState(kDeviceId);
    ASSERT_TRUE(state);
    fbl::AutoLock _(&state->transaction_lock());
    const size_t slot_size = driver_test().driver()->slot_size_bytes();
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    SlotContext slot_context = ReadSlotContext(input_context, slot_size);
    slot_context.set_SPEED(fidl::ToUnderlying(speed));
    WriteSlotContext(input_context, slot_size, slot_context);
    uint8_t ep_ctx_index = XhciEndpointIndex(ep_->ep_addr());
    EndpointContext endpoint_context = ReadEndpointContext(input_context, slot_size, ep_ctx_index);
    endpoint_context.set_MAX_PACKET_SIZE(max_packet_size);
    endpoint_context.set_MaxBurstSize(max_burst_size);
    WriteEndpointContext(input_context, slot_size, ep_ctx_index, endpoint_context);
  }

  void ExpectRequestCompletion(frequest::Request req, zx_status_t expected_status) {
    std::vector<frequest::Request> requests;
    requests.push_back(std::move(req));
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
    ASSERT_NO_FATAL_FAILURE(ExpectOneCompletion(expected_status));
  }

  void TearDown() override {
    if (ep_) {
      expected_cancel_all_.emplace(kDeviceId, ep_->ep_addr());
      expected_disable_endpoint_.emplace(kDeviceId, ep_->ep_addr());

      auto unused = std::move(client_);
    }
    loop_.Shutdown();
    ep_.reset();

    EXPECT_TRUE(expected_cancel_all_.empty());
    EXPECT_TRUE(expected_ring_doorbell_.empty());
    EXPECT_TRUE(expected_disable_endpoint_.empty());

    ASSERT_TRUE(driver_test().StopDriver().is_ok());
  }

  void ExpectOneCompletion(zx_status_t expected) { ExpectOneCompletion(client_, expected); }

  static void RunOnLoop(async::Loop& loop, fit::closure task) {
    libsync::Completion done;
    ASSERT_OK(async::PostTask(loop.dispatcher(), [task = std::move(task), &done]() mutable {
      auto signal_done = fit::defer([&done] { done.Signal(); });
      task();
    }));
    done.Wait();
  }

  static void ExpectOneCompletion(fidl::SyncClient<fendpoint::Endpoint>& client,
                                  zx_status_t expected) {
    CompletionCatcher catcher;
    ASSERT_TRUE(client.HandleOneEvent(catcher).ok());
    ASSERT_EQ(catcher.statuses().size(), 1u);
    EXPECT_EQ(catcher.statuses()[0], expected);
  }

  void VerifyOnUnboundWaitsForInFlightTransferCompletion(
      bool expect_hci_teardown,
      fit::function<void(const fbl::RefPtr<DeviceState>&)> before_close = nullptr) {
    async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
    ASSERT_OK(loop.StartThread("ep-unbound-wait-thread"));

    auto endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
    auto state = driver_test().driver()->GetDeviceState(kDeviceId);
    ASSERT_TRUE(state);
    Endpoint* ep_ptr = nullptr;
    {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ep = state->GetEndpoint(0);
      ep.set_ep_type(fdescriptor::EndpointType::kBulk);
      ASSERT_OK(ep.Init(nullptr, nullptr));
      ep_ptr = &ep;
    }
    zx_status_t connect_status = ZX_ERR_INTERNAL;
    ASSERT_NO_FATAL_FAILURE(RunOnLoop(loop, [&] {
      connect_status = ep_ptr->Connect(loop.dispatcher(), std::move(endpoints.server), state);
    }));
    ASSERT_OK(connect_status);
    // Arm expectations immediately after Connect() so early-failure unwind
    // before before_close() does not pop empty fake queues in OnUnbound().
    expected_cancel_all_.emplace(kDeviceId, ep_ptr->ep_addr());
    expected_disable_endpoint_.emplace(kDeviceId, ep_ptr->ep_addr());

    fidl::SyncClient<fendpoint::Endpoint> client(std::move(endpoints.client));
    {
      std::vector<fendpoint::VmoInfo> vmo;
      vmo.emplace_back(std::move(fendpoint::VmoInfo().id(7).size(zx_system_get_page_size())));
      ASSERT_TRUE(client->RegisterVmos({std::move(vmo)}).is_ok());
    }
    ASSERT_EQ(ep_ptr->GetRegisteredVmosInfo().size(), 1u);

    // Hold ScopedTransferCompletion while closing client; OnUnbound() must run
    // CancelAll/DisableEndpoint (when applicable) and then block in
    // WaitForTransferCompletions() before releasing VMO 7.
    auto scope =
        std::make_optional<Endpoint::ScopedTransferCompletion>(ep_ptr->BeginTransferCompletion());
    if (before_close) {
      before_close(state);
    }
    if (!expect_hci_teardown) {
      expected_cancel_all_.pop();
      expected_disable_endpoint_.pop();
    }
    client = {};

    ep_ptr->WaitForTransferCompletionWaiterForTesting();
    EXPECT_TRUE(expected_cancel_all_.empty());
    EXPECT_TRUE(expected_disable_endpoint_.empty());
    EXPECT_EQ(ep_ptr->GetRegisteredVmosInfo().size(), 1u);
    EXPECT_OK(ep_ptr->GetMapped(7));

    scope.reset();
    ASSERT_NO_FATAL_FAILURE(RunOnLoop(loop, [] {}));

    EXPECT_FALSE(ep_ptr->IsBound());
    EXPECT_TRUE(ep_ptr->GetRegisteredVmosInfo().empty());
    EXPECT_TRUE(expected_cancel_all_.empty());
    EXPECT_TRUE(expected_disable_endpoint_.empty());
    loop.Shutdown();
  }

  FakeTRB* CreateTRB() {
    fbl::AutoLock _(&trbs_lock_);
    auto it = trbs_.insert(trbs_.end(), std::make_unique<FakeTRB>());
    (*it)->control = 0;
    (*it)->ptr = 0;
    (*it)->status = 0;
    return it->get();
  }

  FakeTRB* CreateTRBs(size_t count) {
    fbl::AutoLock _(&trbs_lock_);
    auto it = trbs_.insert(trbs_.end(), std::make_unique<FakeTRB>());
    (*it)->control = 0;
    (*it)->ptr = 0;
    (*it)->status = 0;
    (*it)->contig.resize(count);
    return it->get();
  }

  std::vector<std::pair<TRB*, bool>> SnapshotTrbCycles() {
    fbl::AutoLock _(&trbs_lock_);
    std::vector<std::pair<TRB*, bool>> snapshot;
    snapshot.reserve(trbs_.size());
    for (const auto& trb : trbs_) {
      TRB* raw = static_cast<TRB*>(trb.get());
      snapshot.emplace_back(raw, Control::FromTRB(raw).Cycle());
    }
    return snapshot;
  }

  void set_get_current_frame_hook(fit::function<uint64_t()> hook) {
    fbl::AutoLock _(&frame_hook_lock_);
    get_current_frame_hook_ = std::move(hook);
  }
  uint64_t InvokeGetCurrentFrame() {
    fbl::AutoLock _(&frame_hook_lock_);
    if (get_current_frame_hook_) {
      return get_current_frame_hook_();
    }
    return 0;
  }

  void set_commit_transaction_hook(fit::function<void(const TransferRing::State&)> hook) {
    fbl::AutoLock _(&commit_hook_lock_);
    commit_transaction_hook_ = std::move(hook);
  }
  void InvokeCommitTransaction(const TransferRing::State& start) {
    fbl::AutoLock _(&commit_hook_lock_);
    if (commit_transaction_hook_) {
      commit_transaction_hook_(start);
    }
  }

  zx_status_t assign_context_status() const { return assign_context_status_.load(); }
  void set_assign_context_status(zx_status_t status) { assign_context_status_.store(status); }

  size_t restore_count() const { return restore_count_.load(); }
  void reset_restore_count() { restore_count_.store(0); }
  void increment_restore_count() { restore_count_.fetch_add(1); }

  fdf_testing::ForegroundDriverTest<EmptyTestConfig>& driver_test() { return driver_test_; }
  const std::list<std::unique_ptr<FakeTRB>>& trbs() { return trbs_; }
  bool allow_concurrent_hci_calls() const { return allow_concurrent_hci_calls_.load(); }
  void set_allow_concurrent_hci_calls(bool allow) { allow_concurrent_hci_calls_.store(allow); }

  sync_completion_t doorbell_;
  libsync::Completion* disable_endpoint_completion_ = nullptr;
  std::queue<std::pair<uint32_t, uint8_t>> expected_cancel_all_;
  std::queue<std::pair<uint8_t, uint8_t>> expected_ring_doorbell_;
  std::queue<std::pair<uint32_t, uint8_t>> expected_disable_endpoint_;

 protected:
  std::unique_ptr<Endpoint> ep_;
  fidl::SyncClient<fendpoint::Endpoint> client_;

 private:
  std::atomic<bool> allow_concurrent_hci_calls_{false};
  std::atomic<zx_status_t> assign_context_status_{ZX_OK};
  std::atomic<size_t> restore_count_{0};
  fbl::Mutex frame_hook_lock_;
  fit::function<uint64_t()> get_current_frame_hook_ __TA_GUARDED(frame_hook_lock_);
  fbl::Mutex commit_hook_lock_;
  fit::function<void(const TransferRing::State&)> commit_transaction_hook_
      __TA_GUARDED(commit_hook_lock_);
  async::Loop loop_{&kAsyncLoopConfigNeverAttachToThread};
  fdf_testing::ForegroundDriverTest<EmptyTestConfig> driver_test_;
  fbl::Mutex trbs_lock_;
  std::list<std::unique_ptr<FakeTRB>> trbs_;
};

// Fake implementations of UsbXhci
zx::result<> UsbXhci::Init(std::unique_ptr<dma_buffer::BufferFactory> buffer_factory) {
  buffer_factory_ = std::move(buffer_factory);

  slot_size_bytes_ = 64;

  fbl::AllocChecker ac;
  interrupters_ = fbl::MakeArray<Interrupter>(&ac, 1);
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  max_slots_ = 32;
  auto device_states = fbl::MakeArray<fbl::RefPtr<DeviceState>>(&ac, max_slots_);
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  InitDeviceState(std::move(device_states));

  // Create device_state_
  auto state = fbl::MakeRefCounted<DeviceState>(kDeviceId, this);
  {
    fbl::AutoLock _(&state->transaction_lock());
    state->SetDeviceInformation(kSlot, kPort, std::nullopt);
    state->AddressDeviceCommand(this, kSlot, kPort, std::nullopt, nullptr, 0, nullptr, nullptr,
                                false);
  }
  SetDeviceState(kDeviceId, std::move(state));

  zx::result bti = fake_bti::CreateFakeBti();
  EXPECT_OK(bti);
  bti_ = std::move(bti.value());
  return zx::ok();
}
void UsbXhci::Shutdown(zx_status_t status) {}
uint64_t UsbXhci::UsbHciGetCurrentFrame() {
  return GetTestHarness<EndpointHarness>()->InvokeGetCurrentFrame();
}
void UsbXhci::UsbHciRequestQueue(usb_request_t* usb_request,
                                 const usb_request_complete_callback_t* complete_cb) {}
zx_status_t UsbXhci::UsbHciCancelAll(uint32_t device_id, uint8_t ep_address) {
  auto* test_harness = GetTestHarness<EndpointHarness>();
  if (test_harness->allow_concurrent_hci_calls()) {
    return ZX_OK;
  }
  EXPECT_FALSE(test_harness->expected_cancel_all_.empty());
  EXPECT_EQ(test_harness->expected_cancel_all_.front().first, device_id);
  EXPECT_EQ(test_harness->expected_cancel_all_.front().second, ep_address);
  test_harness->expected_cancel_all_.pop();
  return ZX_OK;
}
fpromise::promise<void, zx_status_t> UsbXhci::UsbHciDisableEndpoint(uint32_t device_id,
                                                                    uint8_t ep_addr) {
  auto* test_harness = GetTestHarness<EndpointHarness>();
  if (test_harness->allow_concurrent_hci_calls()) {
    return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
  }
  EXPECT_FALSE(test_harness->expected_disable_endpoint_.empty());
  EXPECT_EQ(test_harness->expected_disable_endpoint_.front().first, device_id);
  EXPECT_EQ(test_harness->expected_disable_endpoint_.front().second, ep_addr);
  test_harness->expected_disable_endpoint_.pop();
  if (test_harness->disable_endpoint_completion_ != nullptr) {
    test_harness->disable_endpoint_completion_->Signal();
  }
  return fpromise::make_result_promise<void, zx_status_t>(fpromise::ok());
}
bool UsbXhci::Running() const { return running_; }
void UsbXhci::RingDoorbell(uint8_t slot, uint8_t target) {
  auto* test_harness = GetTestHarness<EndpointHarness>();
  if (test_harness->allow_concurrent_hci_calls()) {
    sync_completion_signal(&test_harness->doorbell_);
    return;
  }
  EXPECT_FALSE(test_harness->expected_ring_doorbell_.empty());
  if (!test_harness->expected_ring_doorbell_.empty()) {
    EXPECT_EQ(test_harness->expected_ring_doorbell_.front().first, slot);
    EXPECT_EQ(
        reinterpret_cast<EndpointHarness*>(test_harness_)->expected_ring_doorbell_.front().second,
        target);
    test_harness->expected_ring_doorbell_.pop();
  }

  sync_completion_signal(&test_harness->doorbell_);
}

// Fake implementations of DeviceState
TRBPromise DeviceState::AddressDeviceCommand(UsbXhci* hci, uint8_t slot_id, uint8_t port_id,
                                             std::optional<HubInfo> hub_info, uint64_t* dcbaa,
                                             uint16_t interrupter_target, CommandRing* command_ring,
                                             fdf::MmioBuffer* mmio, bool bsr) {
  interrupter_target_ = interrupter_target;
  EXPECT_OK(hci->buffer_factory().CreatePaged(
      hci->bti(), zx_system_get_page_size(), dma_buffer::CacheOptions::kDisabled, &input_context_));
  return fpromise::make_result_promise(fpromise::result<TRB*, zx_status_t>(fpromise::ok(nullptr)))
      .box();
}

// Fake implementations of EventRing
void EventRing::RemovePressure() {}
zx_status_t EventRing::AddSegmentIfNone() { return ZX_ERR_NOT_SUPPORTED; }
void EventRing::ScheduleTask(fpromise::promise<void, zx_status_t> promise) {
  SchedulePromiseWithXhciExecutorPolicy(executor_, hci_, std::move(promise));
}
void EventRing::RunUntilIdle() { executor_.run_until_idle(); }

// Fake implementations of TransferRing
zx_status_t TransferRing::Init(size_t page_size, const zx::bti& bti, EventRing* ring, bool is_32bit,
                               fdf::MmioBuffer* mmio, UsbXhci* hci) {
  hci_ = hci;
  fbl::AutoLock _(&mutex_);
  if (trbs_ != nullptr) {
    return ZX_ERR_BAD_STATE;
  }
  isochronous_ = false;
  resynchronize_.store(false, std::memory_order_release);
  token_++;
  trbs_ = hci_->GetTestHarness<EndpointHarness>()->CreateTRB();
  SetDequeueTrbLocked(trbs_);
  static_assert(sizeof(uint64_t) == sizeof(this));
  trbs_->ptr = reinterpret_cast<uint64_t>(this);
  trbs_->status = pcs_;
  stalled_ = false;
  return ZX_OK;
}
zx_status_t TransferRing::DeinitIfActive() {
  fbl::AutoLock _(&mutex_);
  if (!trbs_) {
    return ZX_OK;
  }
  trbs_ = nullptr;
  SetDequeueTrbLocked(nullptr);
  isochronous_ = false;
  resynchronize_.store(false, std::memory_order_release);
  return ZX_OK;
}
zx_status_t TransferRing::AssignContext(TRB* trb, std::unique_ptr<TRBContext>& context,
                                        TRB* first_trb, TRB* setup) {
  const zx_status_t status = hci_->GetTestHarness<EndpointHarness>()->assign_context_status();
  if (status != ZX_OK) {
    return status;
  }
  context.reset();
  return ZX_OK;
}
void TransferRing::CommitTransaction(const State& start) {
  hci_->GetTestHarness<EndpointHarness>()->InvokeCommitTransaction(start);
}
TransferRing::State TransferRing::SaveState() { return {}; }
void TransferRing::Restore(const State& state) {
  hci_->GetTestHarness<EndpointHarness>()->increment_restore_count();
}
zx_status_t TransferRing::AllocateTRB(TRB** trb, State* state) {
  fbl::AutoLock _(&mutex_);
  if (state) {
    state->pcs = pcs_;
    state->trbs = trbs_;
  }
  trbs_ = hci_->GetTestHarness<EndpointHarness>()->CreateTRB();
  trbs_->ptr = 0;
  trbs_->status = pcs_;
  *trb = trbs_;
  return ZX_OK;
}
zx::result<ContiguousTRBInfo> TransferRing::AllocateContiguous(size_t count) {
  if (count == 0) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  fbl::AutoLock _(&mutex_);
  trbs_ = hci_->GetTestHarness<EndpointHarness>()->CreateTRBs(count)->contig.data();
  for (size_t i = 0; i < count; ++i) {
    trbs_[i].ptr = 0;
    trbs_[i].status = pcs_;
  }
  ContiguousTRBInfo info;
  info.trbs = cpp20::span(trbs_, count);
  return zx::ok(info);
}

TEST_F(EndpointHarness, Empty) {}

TEST_F(EndpointHarness, Init) { Init(1); }

TEST_F(EndpointHarness, GetInfo) {
  Init(1);

  fidl::Result<fendpoint::Endpoint::GetInfo> result = client_->GetInfo();
  ASSERT_TRUE(result.is_ok());
  ASSERT_TRUE(result->info().bulk().has_value());
  EXPECT_TRUE(result->info().bulk()->supports_scatter_gather().value());
}

TEST_F(EndpointHarness, QueueControlRequest) {
  // ep_addr needs to be 0 to queue a control request.
  Init(0);

  std::vector<fendpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(8).size(2 * zx_system_get_page_size())));
  {
    fidl::Result<fendpoint::Endpoint::RegisterVmos> result =
        client_->RegisterVmos({std::move(vmo_info)});
    ASSERT_TRUE(result.is_ok());
    EXPECT_EQ(result->vmos().size(), 1UL);
    EXPECT_EQ(result->vmos().at(0).id(), 8UL);
  }

  expected_ring_doorbell_.emplace(kSlot, 1);
  zx::vmo vmo;
  EXPECT_OK(zx::vmo::create(zx_system_get_page_size() * 2, 0, &vmo));
  std::vector<frequest::Request> requests;
  ASSERT_LE(zx_system_get_page_size() * 2, static_cast<uint32_t>(UINT16_MAX));
  requests.emplace_back()
      .defer_completion(false)
      .information(frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
          fdescriptor::UsbSetup()
              .bm_request_type(kStandardDeviceIn)
              .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
              .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
              .w_length(static_cast<uint16_t>(zx_system_get_page_size() * 2)))))
      .data()
      .emplace()
      .emplace_back()
      .offset(0)
      .size(zx_system_get_page_size() * 2)
      .vmo_id(8);
  fit::result<fidl::OneWayError> result = client_->QueueRequests(std::move(requests));
  ASSERT_TRUE(result.is_ok());

  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  // Setup
  auto iter = trbs().begin();
  auto setup_trb = static_cast<struct Setup*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(setup_trb->length(), 8UL);
  EXPECT_EQ(setup_trb->IDT(), 1UL);
  EXPECT_EQ(setup_trb->TRT(), Setup::IN);
  // Data
  auto data_trb = static_cast<ControlData*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(data_trb->DIRECTION(), 1UL);
  EXPECT_EQ(data_trb->INTERRUPTER(), 0UL);
  EXPECT_EQ(data_trb->LENGTH(), zx_system_get_page_size());
  EXPECT_EQ(data_trb->SIZE(), 1UL);
  EXPECT_TRUE(data_trb->ISP());
  EXPECT_TRUE(data_trb->NO_SNOOP());
  // Normal
  auto normal_trb = static_cast<Normal*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(normal_trb->INTERRUPTER(), 0UL);
  EXPECT_EQ(normal_trb->LENGTH(), zx_system_get_page_size());
  EXPECT_EQ(normal_trb->SIZE(), 0UL);
  EXPECT_TRUE(normal_trb->ISP());
  EXPECT_TRUE(normal_trb->NO_SNOOP());
  // Status
  auto status_trb = static_cast<Status*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(status_trb->DIRECTION(), 0UL);
  EXPECT_EQ(status_trb->INTERRUPTER(), 0UL);
  EXPECT_TRUE(status_trb->IOC());
}

TEST_F(EndpointHarness, QueueControlOutAndNoDataRequests) {
  Init(0);

  std::vector<fendpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(8).size(zx_system_get_page_size())));
  {
    fidl::Result<fendpoint::Endpoint::RegisterVmos> result =
        client_->RegisterVmos({std::move(vmo_info)});
    ASSERT_TRUE(result.is_ok());
  }

  // 1. Control OUT with a data stage -> Setup::OUT (TRT=2), Data DIRECTION=0, Status DIRECTION=1.
  expected_ring_doorbell_.emplace(kSlot, 1);
  {
    std::vector<frequest::Request> requests;
    requests.emplace_back()
        .defer_completion(false)
        .information(frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
            fdescriptor::UsbSetup()
                .bm_request_type(kStandardDeviceOut)
                .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kSetDescriptor))
                .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                .w_length(64))))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(64)
        .vmo_id(8);
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
  }
  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  auto iter = trbs().begin();
  // First TRB in trbs() is the ring's initial TRB from TransferRing::Init.
  auto setup_trb = static_cast<struct Setup*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(setup_trb->length(), 8UL);
  EXPECT_EQ(setup_trb->IDT(), 1UL);
  EXPECT_EQ(setup_trb->TRT(), Setup::OUT);

  auto data_trb = static_cast<ControlData*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(data_trb->DIRECTION(), 0UL);
  EXPECT_EQ(data_trb->LENGTH(), 64UL);

  auto status_trb = static_cast<Status*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(status_trb->DIRECTION(), 1UL);
  EXPECT_TRUE(status_trb->IOC());

  // 2. Control with no data stage -> Setup::NoDataStage (TRT=0), Status DIRECTION=1.
  sync_completion_reset(&doorbell_);
  expected_ring_doorbell_.emplace(kSlot, 1);
  {
    std::vector<frequest::Request> requests;
    requests.emplace_back().defer_completion(false).information(
        frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
            fdescriptor::UsbSetup()
                .bm_request_type(kStandardDeviceOut)
                .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration))
                .w_value(1)
                .w_length(0))));
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
  }
  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  auto no_data_setup = static_cast<struct Setup*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(no_data_setup->length(), 8UL);
  EXPECT_EQ(no_data_setup->IDT(), 1UL);
  EXPECT_EQ(no_data_setup->TRT(), Setup::NoDataStage);

  auto no_data_status = static_cast<Status*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(no_data_status->DIRECTION(), 1UL);
  EXPECT_TRUE(no_data_status->IOC());
}

TEST_F(EndpointHarness, QueueNormalRequest) {
  // ep_addr needs to be non-0 to queue a normal request.
  Init(1);

  std::vector<fendpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(8).size(2 * zx_system_get_page_size())));
  {
    fidl::Result<fendpoint::Endpoint::RegisterVmos> result =
        client_->RegisterVmos({std::move(vmo_info)});
    ASSERT_TRUE(result.is_ok());
    EXPECT_EQ(result->vmos().size(), 1UL);
    EXPECT_EQ(result->vmos().at(0).id(), 8UL);
  }

  expected_ring_doorbell_.emplace(kSlot, 2 + kDeviceId);
  std::vector<frequest::Request> requests;
  requests.emplace_back()
      .defer_completion(false)
      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
      .data()
      .emplace()
      .emplace_back()
      .offset(0)
      .size(zx_system_get_page_size() * 2)
      .vmo_id(8);
  fit::result<fidl::OneWayError> result = client_->QueueRequests(std::move(requests));
  ASSERT_TRUE(result.is_ok());

  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  // Data (page 0)
  auto trb = (++trbs().begin())->get()->contig.data();
  EXPECT_EQ(Control::FromTRB(trb).Type(), Control::Normal);
  auto data_trb = static_cast<Normal*>(trb);
  EXPECT_EQ(data_trb->IOC(), 0UL);
  EXPECT_EQ(data_trb->ISP(), 1UL);
  EXPECT_EQ(data_trb->INTERRUPTER(), 0UL);
  EXPECT_EQ(data_trb->LENGTH(), zx_system_get_page_size());
  EXPECT_EQ(data_trb->SIZE(), 1UL);
  EXPECT_TRUE(data_trb->NO_SNOOP());

  // Data (page 1, contiguous)
  data_trb = static_cast<Normal*>(++trb);
  EXPECT_EQ(data_trb->IOC(), 1UL);
  EXPECT_EQ(data_trb->ISP(), 1UL);
  EXPECT_EQ(data_trb->INTERRUPTER(), 0UL);
  EXPECT_EQ(data_trb->LENGTH(), zx_system_get_page_size());
  EXPECT_EQ(data_trb->SIZE(), 0UL);
  EXPECT_TRUE(data_trb->NO_SNOOP());
}

// Regression test: QueueRequests must not crash when DeviceState has been
// torn down (e.g. during mid-stream unplug).  Previously, QueueRequest and
// QueueRequests dereferenced GetDeviceState()[device_id_] without a null
// check, causing a null-pointer dereference fault.
TEST_F(EndpointHarness, QueueRequestWithNullDeviceState) {
  Init(1);

  std::vector<fendpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(8).size(zx_system_get_page_size())));
  {
    fidl::Result<fendpoint::Endpoint::RegisterVmos> result =
        client_->RegisterVmos({std::move(vmo_info)});
    ASSERT_TRUE(result.is_ok());
  }

  // Simulate device teardown racing with in-flight FIDL requests.
  driver_test().driver()->SetDeviceState(kDeviceId, nullptr);

  // Queue a request - must complete gracefully, not crash.
  // No doorbell should be rung since the request fails early.
  std::vector<frequest::Request> requests;
  requests.emplace_back()
      .defer_completion(false)
      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
      .data()
      .emplace()
      .emplace_back()
      .offset(0)
      .size(zx_system_get_page_size())
      .vmo_id(8);
  fit::result<fidl::OneWayError> result = client_->QueueRequests(std::move(requests));
  ASSERT_TRUE(result.is_ok());

  ASSERT_NO_FATAL_FAILURE(ExpectOneCompletion(ZX_ERR_IO_NOT_PRESENT));
}

TEST_F(EndpointHarness, UnbindAfterDeviceStateDropped) {
  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  loop.StartThread("ep-unbind-thread");

  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  {
    auto state = driver_test().driver()->GetDeviceState(kDeviceId);
    ASSERT_TRUE(state);
    fbl::AutoLock _(&state->transaction_lock());
    auto& ep = state->GetEndpoint(0);
    ep.set_ep_type(fuchsia_hardware_usb_descriptor::EndpointType::kBulk);
    ASSERT_OK(ep.Init(nullptr, nullptr));
    ASSERT_OK(ep.Connect(loop.dispatcher(), std::move(endpoints.server)));
  }

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> client(std::move(endpoints.client));
  {
    auto info = client->GetInfo();
    ASSERT_TRUE(info.is_ok());
  }

  // Simulate UsbXhci::DeviceOffline disconnecting and dropping UsbXhci's DeviceState reference
  // while the FIDL Endpoint client channel is still bound.
  {
    auto state = driver_test().driver()->TakeDeviceState(kDeviceId);
    ASSERT_TRUE(state);
    {
      fbl::AutoLock _(&state->transaction_lock());
      state->Disconnect();
    }
    state->ResetHci();
  }
  ASSERT_FALSE(driver_test().driver()->GetDeviceState(kDeviceId));

  auto cancel_res = client->CancelAll();
  ASSERT_TRUE(cancel_res.is_error());
  ASSERT_TRUE(cancel_res.error_value().is_domain_error());
  EXPECT_EQ(cancel_res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);

  // Closing the client triggers Endpoint::OnUnbound after UsbXhci dropped device_state_[kDeviceId].
  client = {};
  loop.Shutdown();
}

namespace {

TEST_F(EndpointHarness, GetEndpointAfterResetHciDoesNotDereferenceNullHci) {
  auto state = driver_test().driver()->GetDeviceState(kDeviceId);
  ASSERT_TRUE(state);
  state->ResetHci();

  fbl::AutoLock _(&state->transaction_lock());
  EXPECT_TRUE(state->IsDisconnecting());

  // Lazily emplacing a new Endpoint after ResetHci() must still have a valid non-null hci_ and
  // refuse initialization with ZX_ERR_IO_NOT_PRESENT because the device is disconnecting.
  Endpoint& ep = state->GetEndpoint(3);
  ep.set_ep_type(fuchsia_hardware_usb_descriptor::EndpointType::kBulk);
  EXPECT_EQ(state->InitEndpoint(XhciEndpointIndexInverse(4), nullptr, nullptr),
            ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(EndpointHarness, ControllerStoppedReturnsBadState) {
  Init(1);

  std::vector<fendpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(8).size(zx_system_get_page_size())));
  {
    fidl::Result<fendpoint::Endpoint::RegisterVmos> result =
        client_->RegisterVmos({std::move(vmo_info)});
    ASSERT_TRUE(result.is_ok());
  }

  driver_test().driver()->SetRunningForTesting(false);

  // Endpoint::Init must return ZX_ERR_BAD_STATE when the controller is not running.
  Endpoint uninit_ep(driver_test().driver(), kDeviceId, 2);
  EXPECT_EQ(uninit_ep.Init(nullptr, nullptr), ZX_ERR_BAD_STATE);

  // CancelAll must return ZX_ERR_BAD_STATE (not ZX_ERR_IO_NOT_PRESENT) when the controller stops.
  auto cancel_res = client_->CancelAll();
  ASSERT_TRUE(cancel_res.is_error());
  ASSERT_TRUE(cancel_res.error_value().is_domain_error());
  EXPECT_EQ(cancel_res.error_value().domain_error(), ZX_ERR_BAD_STATE);

  // QueueRequests must complete with ZX_ERR_BAD_STATE when the controller stops.
  std::vector<frequest::Request> requests;
  requests.emplace_back()
      .defer_completion(false)
      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
      .data()
      .emplace()
      .emplace_back()
      .offset(0)
      .size(zx_system_get_page_size())
      .vmo_id(8);
  fit::result<fidl::OneWayError> queue_res = client_->QueueRequests(std::move(requests));
  ASSERT_TRUE(queue_res.is_ok());
  ASSERT_NO_FATAL_FAILURE(ExpectOneCompletion(ZX_ERR_BAD_STATE));

  // Restore running state so TearDown's OnUnbound expectations match.
  driver_test().driver()->SetRunningForTesting(true);
}

TEST_F(EndpointHarness, ConcurrentResetHciDuringEndpointCalls) {
  set_allow_concurrent_hci_calls(true);

  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  loop.StartThread("ep-concurrent-thread");

  auto endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  {
    auto state = driver_test().driver()->GetDeviceState(kDeviceId);
    ASSERT_TRUE(state);
    fbl::AutoLock _(&state->transaction_lock());
    auto& ep = state->GetEndpoint(0);
    ep.set_ep_type(fdescriptor::EndpointType::kBulk);
    ASSERT_OK(ep.Init(nullptr, nullptr));
    ASSERT_OK(ep.Connect(loop.dispatcher(), std::move(endpoints.server), state));
  }

  fidl::SyncClient<fendpoint::Endpoint> client(std::move(endpoints.client));
  std::vector<fendpoint::VmoInfo> vmo_info;
  vmo_info.emplace_back(std::move(fendpoint::VmoInfo().id(8).size(zx_system_get_page_size())));
  ASSERT_TRUE(client->RegisterVmos({std::move(vmo_info)}).is_ok());

  std::atomic<bool> stop_worker{false};
  std::thread worker([&] {
    while (!stop_worker.load(std::memory_order_relaxed)) {
      std::vector<frequest::Request> requests;
      requests.emplace_back()
          .defer_completion(false)
          .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
          .data()
          .emplace()
          .emplace_back()
          .offset(0)
          .size(zx_system_get_page_size())
          .vmo_id(8);
      (void)client->QueueRequests(std::move(requests));
      (void)client->CancelAll();
    }
  });

  // Let worker issue a few rounds of FIDL calls before tearing down DeviceState.
  zx::nanosleep(zx::deadline_after(zx::msec(5)));
  {
    auto state = driver_test().driver()->TakeDeviceState(kDeviceId);
    ASSERT_TRUE(state);
    state->ResetHci();
  }
  zx::nanosleep(zx::deadline_after(zx::msec(5)));

  stop_worker.store(true, std::memory_order_relaxed);
  worker.join();

  client = {};
  loop.Shutdown();
  set_allow_concurrent_hci_calls(false);
}

TEST_F(EndpointHarness, ConnectRejectsInvalidAndAlreadyBoundWithoutLeakingState) {
  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  loop.StartThread("ep-tryconnect-thread");

  auto run_on_loop = [&](auto task) {
    libsync::Completion done;
    ASSERT_OK(async::PostTask(loop.dispatcher(), [&, task = std::move(task)]() mutable {
      task();
      done.Signal();
    }));
    done.Wait();
  };

  auto state = driver_test().driver()->GetDeviceState(kDeviceId);
  ASSERT_TRUE(state);
  EXPECT_EQ(state->ref_count_debug(), 2);

  auto endpoints1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto endpoints2 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto endpoints2_fallback = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto endpoints3 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  ASSERT_NO_FATAL_FAILURE(run_on_loop([&] {
    fbl::AutoLock _(&state->transaction_lock());
    auto& ep = state->GetEndpoint(0);
    ep.set_ep_type(fdescriptor::EndpointType::kBulk);
    ASSERT_OK(ep.Init(nullptr, nullptr));

    // Invalid handle must be rejected without binding or pushing a DeviceState ref.
    EXPECT_STATUS(ep.Connect(loop.dispatcher(), fidl::ServerEnd<fendpoint::Endpoint>{}, state),
                  ZX_ERR_INVALID_ARGS);
    EXPECT_STATUS(ep.Connect(loop.dispatcher(), fidl::ServerEnd<fendpoint::Endpoint>{}),
                  ZX_ERR_INVALID_ARGS);
    EXPECT_FALSE(ep.IsBound());
    EXPECT_EQ(state->ref_count_debug(), 2);

    // First valid Connect succeeds.
    ASSERT_OK(ep.Connect(loop.dispatcher(), std::move(endpoints1.server), state));
    EXPECT_TRUE(ep.IsBound());
    EXPECT_EQ(state->ref_count_debug(), 3);

    // Second overlapping Connect must return ZX_ERR_ALREADY_BOUND on both explicit and fallback
    // DeviceState paths without modifying binding_refs_.
    EXPECT_STATUS(ep.Connect(loop.dispatcher(), std::move(endpoints2.server), state),
                  ZX_ERR_ALREADY_BOUND);
    EXPECT_STATUS(ep.Connect(loop.dispatcher(), std::move(endpoints2_fallback.server)),
                  ZX_ERR_ALREADY_BOUND);
    EXPECT_TRUE(ep.IsBound());
    EXPECT_EQ(state->ref_count_debug(), 3);
  }));

  // First client remains functional.
  fidl::SyncClient<fendpoint::Endpoint> client1(std::move(endpoints1.client));
  ASSERT_TRUE(client1->GetInfo().is_ok());

  // Close client1 and wait for Endpoint::OnUnbound to disable the endpoint and finish on the loop.
  libsync::Completion disable_done;
  disable_endpoint_completion_ = &disable_done;
  expected_cancel_all_.emplace(kDeviceId, 1);
  expected_disable_endpoint_.emplace(kDeviceId, 1);
  client1 = {};
  disable_done.Wait();
  disable_endpoint_completion_ = nullptr;

  // Reconnecting via the GetDeviceState fallback path after client1 closes must succeed cleanly.
  ASSERT_NO_FATAL_FAILURE(run_on_loop([&] {
    fbl::AutoLock _(&state->transaction_lock());
    auto& ep = state->GetEndpoint(0);
    ASSERT_FALSE(ep.IsBound());
    EXPECT_EQ(state->ref_count_debug(), 2);
    ASSERT_OK(ep.Connect(loop.dispatcher(), std::move(endpoints3.server)));
    EXPECT_EQ(state->ref_count_debug(), 3);
  }));
  fidl::SyncClient<fendpoint::Endpoint> client3(std::move(endpoints3.client));
  ASSERT_TRUE(client3->GetInfo().is_ok());

  // Dropping UsbXhci's DeviceState ref and closing client3 must drop the binding ref cleanly.
  {
    auto taken_state = driver_test().driver()->TakeDeviceState(kDeviceId);
    ASSERT_TRUE(taken_state);
    EXPECT_EQ(taken_state.get(), state.get());
  }
  state->ResetHci();
  EXPECT_EQ(state->ref_count_debug(), 2);
  client3 = {};
  loop.Shutdown();
  EXPECT_EQ(state->ref_count_debug(), 1);
}

std::vector<frequest::Request> MakeBulkRequest(uint64_t vmo_id) {
  std::vector<frequest::Request> requests;
  requests.emplace_back()
      .defer_completion(false)
      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
      .data()
      .emplace()
      .emplace_back()
      .offset(0)
      .size(zx_system_get_page_size())
      .vmo_id(vmo_id);
  return requests;
}

fbl::RefPtr<DeviceState> MakeAddressedDeviceState(UsbXhci* xhci, bool set_slot = true) {
  auto state = fbl::MakeRefCounted<DeviceState>(kDeviceId, xhci);
  fbl::AutoLock _(&state->transaction_lock());
  if (set_slot) {
    state->SetDeviceInformation(kSlot, kPort, std::nullopt);
  }
  (void)state->AddressDeviceCommand(xhci, kSlot, kPort, std::nullopt, nullptr, 0, nullptr, nullptr,
                                    false);
  return state;
}

TEST_F(EndpointHarness, SlotReuseRejectsStaleEndpointQueueRequests) {
  // Exercise both normal unplug (Disconnect/ResetHci before reuse) and direct
  // slot replacement (keeping old_state active to isolate the identity guard).
  for (bool disconnect_before_reuse : {true, false}) {
    SCOPED_TRACE(disconnect_before_reuse ? "disconnect_before_reuse" : "identity_guard_only");
    UsbXhci* xhci = driver_test().driver();
    fbl::RefPtr<DeviceState> old_state;
    async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
    ASSERT_OK(loop.StartThread("ep-reuse-thread"));

    auto endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
    auto state = xhci->GetDeviceState(kDeviceId);
    ASSERT_TRUE(state);
    Endpoint* ep_ptr = nullptr;
    {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ep = state->GetEndpoint(0);
      ep.set_ep_type(fdescriptor::EndpointType::kBulk);
      ASSERT_OK(ep.Init(nullptr, nullptr));
      ep_ptr = &ep;
    }
    zx_status_t connect_status = ZX_ERR_INTERNAL;
    ASSERT_NO_FATAL_FAILURE(RunOnLoop(loop, [&] {
      connect_status = ep_ptr->Connect(loop.dispatcher(), std::move(endpoints.server), state);
    }));
    ASSERT_OK(connect_status);
    old_state = std::move(state);

    fidl::SyncClient<fendpoint::Endpoint> client(std::move(endpoints.client));
    auto cleanup = fit::defer([&] {
      // Mark old_state disconnected before unbinding so OnUnbound() skips HCI
      // teardown (OnUnbound() checks installed-state identity in a follow-up).
      if (old_state) {
        old_state->ResetHci();
      }
      client = {};
      loop.Shutdown();
      old_state.reset();
    });

    ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(client, 8, zx_system_get_page_size()));

    ASSERT_EQ(xhci->TakeDeviceState(kDeviceId).get(), old_state.get());
    if (disconnect_before_reuse) {
      {
        fbl::AutoLock _(&old_state->transaction_lock());
        old_state->Disconnect();
      }
      old_state->ResetHci();
      old_state.reset();
    }
    xhci->SetDeviceState(kDeviceId, MakeAddressedDeviceState(xhci));

    const size_t trbs_before = trbs().size();
    ASSERT_TRUE(client->QueueRequests(MakeBulkRequest(8)).is_ok());
    ASSERT_NO_FATAL_FAILURE(ExpectOneCompletion(client, ZX_ERR_IO_NOT_PRESENT));
    ASSERT_TRUE(client->GetInfo().is_ok());
    EXPECT_EQ(trbs().size(), trbs_before);
    EXPECT_FALSE(sync_completion_signaled(&doorbell_));
  }
}

TEST_F(EndpointHarness, QueueRequestsRejectsBindingWithoutDeviceState) {
  UsbXhci* xhci = driver_test().driver();
  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(loop.StartThread("ep-unbound-ref-thread"));

  auto state = xhci->TakeDeviceState(kDeviceId);
  ASSERT_TRUE(state);
  Endpoint* ep_ptr = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    auto& ep = state->GetEndpoint(0);
    ep.set_ep_type(fdescriptor::EndpointType::kBulk);
    ASSERT_OK(ep.Init(nullptr, nullptr));
    ep_ptr = &ep;
  }

  auto endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  zx_status_t connect_status = ZX_ERR_INTERNAL;
  fidl::SyncClient<fendpoint::Endpoint> client;
  auto cleanup = fit::defer([&] {
    client = {};
    loop.Shutdown();
    if (state) {
      xhci->SetDeviceState(kDeviceId, std::move(state));
    }
  });
  ASSERT_NO_FATAL_FAILURE(RunOnLoop(loop, [&] {
    connect_status = ep_ptr->Connect(loop.dispatcher(), std::move(endpoints.server));
  }));
  ASSERT_OK(connect_status);
  client.Bind(std::move(endpoints.client));

  // Reinstall DeviceState after Connect() left binding_refs_ empty.
  xhci->SetDeviceState(kDeviceId, state);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(client, 8, zx_system_get_page_size()));

  const size_t trbs_before = trbs().size();
  ASSERT_TRUE(client->QueueRequests(MakeBulkRequest(8)).is_ok());
  ASSERT_NO_FATAL_FAILURE(ExpectOneCompletion(client, ZX_ERR_IO_NOT_PRESENT));
  ASSERT_TRUE(client->GetInfo().is_ok());
  EXPECT_EQ(trbs().size(), trbs_before);
  EXPECT_FALSE(sync_completion_signaled(&doorbell_));
}

TEST_F(EndpointHarness, QueueRequestsSkipsDoorbellWhenStateChangesMidBatch) {
  Init(1);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  UsbXhci* xhci = driver_test().driver();
  auto state = xhci->GetDeviceState(kDeviceId);
  ASSERT_TRUE(state);
  Endpoint* ep = ep_.get();
  auto replacement = MakeAddressedDeviceState(xhci);
  std::atomic<size_t> commits{0};
  auto restore = fit::defer([&] {
    set_commit_transaction_hook(nullptr);
    (void)client_->GetInfo();
    xhci->SetDeviceState(kDeviceId, state);
    {
      fbl::AutoLock _(&state->transaction_lock());
      if (!ep->transfer_ring().active()) {
        EXPECT_OK(ep->Init(nullptr, nullptr));
      }
    }
    replacement->ResetHci();
  });

  auto make_two_requests = [] {
    auto requests = MakeBulkRequest(8);
    requests.push_back(std::move(MakeBulkRequest(8).front()));
    return requests;
  };

  // 1. Slot replacement mid-batch fails request 2 and suppresses the doorbell.
  set_commit_transaction_hook([&commits, xhci, replacement](const TransferRing::State&) {
    if (commits.fetch_add(1, std::memory_order_acq_rel) == 0) {
      xhci->SetDeviceState(kDeviceId, replacement);
    }
  });
  ASSERT_TRUE(client_->QueueRequests(make_two_requests()).is_ok());
  ASSERT_NO_FATAL_FAILURE(ExpectOneCompletion(ZX_ERR_IO_NOT_PRESENT));
  ASSERT_TRUE(client_->GetInfo().is_ok());
  EXPECT_EQ(commits.load(std::memory_order_acquire), 1u);
  EXPECT_FALSE(sync_completion_signaled(&doorbell_));

  set_commit_transaction_hook(nullptr);
  xhci->SetDeviceState(kDeviceId, state);

  // 2. Ring deactivation mid-batch fails request 2 and suppresses the doorbell.
  commits.store(0, std::memory_order_release);
  set_commit_transaction_hook([&commits, ep](const TransferRing::State&) {
    if (commits.fetch_add(1, std::memory_order_acq_rel) == 0) {
      EXPECT_OK(ep->transfer_ring().DeinitIfActive());
    }
  });
  ASSERT_TRUE(client_->QueueRequests(make_two_requests()).is_ok());
  ASSERT_NO_FATAL_FAILURE(ExpectOneCompletion(ZX_ERR_IO_NOT_PRESENT));
  ASSERT_TRUE(client_->GetInfo().is_ok());
  EXPECT_EQ(commits.load(std::memory_order_acquire), 1u);
  EXPECT_FALSE(sync_completion_signaled(&doorbell_));
}

TEST_F(EndpointHarness, QueueRequestOnStateRespectsStateGuards) {
  Init(1);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  UsbXhci* xhci = driver_test().driver();
  auto state = xhci->GetDeviceState(kDeviceId);
  ASSERT_TRUE(state);
  Endpoint* ep = ep_.get();
  auto restore = fit::defer([&] {
    xhci->SetRunningForTesting(true);
    xhci->SetDeviceState(kDeviceId, state);
    fbl::AutoLock _(&state->transaction_lock());
    ep->transfer_ring().set_stall(false);
    if (!ep->transfer_ring().active()) {
      EXPECT_OK(ep->Init(nullptr, nullptr));
    }
  });
  auto expect_rejected = [&](DeviceState& target, zx_status_t expected) {
    ASSERT_FALSE(
        ep->QueueRequestOnState(target, usb::FidlRequest(std::move(MakeBulkRequest(8).front()))));
    ASSERT_NO_FATAL_FAILURE(ExpectOneCompletion(expected));
  };

  // 1. Inactive ring returns ZX_ERR_IO_NOT_PRESENT (even if stall flag is set).
  const size_t trbs_before = trbs().size();
  {
    fbl::AutoLock _(&state->transaction_lock());
    ASSERT_OK(ep->transfer_ring().DeinitIfActive());
  }
  ASSERT_TRUE(client_->QueueRequests(MakeBulkRequest(8)).is_ok());
  ASSERT_NO_FATAL_FAILURE(ExpectOneCompletion(ZX_ERR_IO_NOT_PRESENT));
  ASSERT_TRUE(client_->GetInfo().is_ok());
  ep->transfer_ring().set_stall(true);
  ASSERT_NO_FATAL_FAILURE(expect_rejected(*state, ZX_ERR_IO_NOT_PRESENT));
  EXPECT_EQ(trbs().size(), trbs_before);

  {
    fbl::AutoLock _(&state->transaction_lock());
    ep->transfer_ring().set_stall(false);
    ASSERT_OK(ep->Init(nullptr, nullptr));
  }
  const size_t trbs_after_reinit = trbs().size();

  // 2. Active stalled ring still returns ZX_ERR_IO_REFUSED.
  ep->transfer_ring().set_stall(true);
  ASSERT_NO_FATAL_FAILURE(expect_rejected(*state, ZX_ERR_IO_REFUSED));
  ep->transfer_ring().set_stall(false);

  // 3. Stopped controller returns ZX_ERR_BAD_STATE.
  xhci->SetRunningForTesting(false);
  ASSERT_NO_FATAL_FAILURE(expect_rejected(*state, ZX_ERR_BAD_STATE));
  xhci->SetRunningForTesting(true);

  // 4. Uninstalled DeviceState (valid slot, active ring) is rejected ahead of
  // stall handling.
  auto uninstalled = MakeAddressedDeviceState(xhci);
  auto reset_uninstalled = fit::defer([&] { uninstalled->ResetHci(); });
  ASSERT_NO_FATAL_FAILURE(expect_rejected(*uninstalled, ZX_ERR_IO_NOT_PRESENT));
  ep->transfer_ring().set_stall(true);
  ASSERT_NO_FATAL_FAILURE(expect_rejected(*uninstalled, ZX_ERR_IO_NOT_PRESENT));
  ep->transfer_ring().set_stall(false);
  reset_uninstalled.call();

  // 5. Installed zero-slot DeviceState returns IO_NOT_PRESENT.
  auto zero_slot = MakeAddressedDeviceState(xhci, /*set_slot=*/false);
  auto reset_zero_slot = fit::defer([&] { zero_slot->ResetHci(); });
  xhci->SetDeviceState(kDeviceId, zero_slot);
  ASSERT_NO_FATAL_FAILURE(expect_rejected(*zero_slot, ZX_ERR_IO_NOT_PRESENT));
  xhci->SetDeviceState(kDeviceId, state);
  reset_zero_slot.call();

  // 6. Installed disconnecting DeviceState returns IO_NOT_PRESENT.
  auto disconnecting = MakeAddressedDeviceState(xhci);
  auto reset_disconnecting = fit::defer([&] { disconnecting->ResetHci(); });
  {
    fbl::AutoLock _(&disconnecting->transaction_lock());
    disconnecting->Disconnect();
  }
  xhci->SetDeviceState(kDeviceId, disconnecting);
  ASSERT_NO_FATAL_FAILURE(expect_rejected(*disconnecting, ZX_ERR_IO_NOT_PRESENT));
  xhci->SetDeviceState(kDeviceId, state);
  reset_disconnecting.call();

  EXPECT_EQ(trbs().size(), trbs_after_reinit);
  EXPECT_FALSE(sync_completion_signaled(&doorbell_));
}

TEST_F(EndpointHarness, OnUnboundWaitsForInFlightTransferCompletion) {
  ASSERT_NO_FATAL_FAILURE(
      VerifyOnUnboundWaitsForInFlightTransferCompletion(/*expect_hci_teardown=*/true));
}

TEST_F(EndpointHarness, OnUnboundWaitsForInFlightTransferCompletionWhenDisconnecting) {
  ASSERT_NO_FATAL_FAILURE(VerifyOnUnboundWaitsForInFlightTransferCompletion(
      /*expect_hci_teardown=*/false, [](const fbl::RefPtr<DeviceState>& state) {
        fbl::AutoLock _(&state->transaction_lock());
        state->Disconnect();
      }));
}

TEST_F(EndpointHarness, OnUnboundWaitsForInFlightTransferCompletionWhenNotRunning) {
  auto restore_running = fit::defer([this] { driver_test().driver()->SetRunningForTesting(true); });
  ASSERT_NO_FATAL_FAILURE(VerifyOnUnboundWaitsForInFlightTransferCompletion(
      /*expect_hci_teardown=*/false, [this](const fbl::RefPtr<DeviceState>&) {
        driver_test().driver()->SetRunningForTesting(false);
      }));
}

TEST_F(EndpointHarness, ScopedTransferCompletionOverlappingScopesBlockUntilLastEnds) {
  auto state = driver_test().driver()->GetDeviceState(kDeviceId);
  ASSERT_TRUE(state);
  Endpoint* ep = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    ep = &state->GetEndpoint(0);
  }

  libsync::Completion wait1_done;
  libsync::Completion wait2_done;
  std::thread waiter1;
  std::thread waiter2;
  auto join_waiters = fit::defer([&] {
    if (waiter1.joinable()) {
      waiter1.join();
    }
    if (waiter2.joinable()) {
      waiter2.join();
    }
  });

  auto scope1 = std::make_optional(ep->BeginTransferCompletion());
  auto scope2 = std::make_optional(ep->BeginTransferCompletion());

  waiter1 = std::thread([&] {
    ep->WaitForTransferCompletions();
    wait1_done.Signal();
  });
  ep->WaitForTransferCompletionWaiterForTesting(1);
  EXPECT_FALSE(wait1_done.signaled());

  // Ending only the first scope must leave the counter nonzero so waiter1 stays
  // blocked and a second waiter also blocks (raising the waiter count to 2).
  scope1.reset();
  waiter2 = std::thread([&] {
    ep->WaitForTransferCompletions();
    wait2_done.Signal();
  });
  ep->WaitForTransferCompletionWaiterForTesting(2);
  EXPECT_FALSE(wait1_done.signaled());
  EXPECT_FALSE(wait2_done.signaled());

  scope2.reset();
  wait1_done.Wait();
  wait2_done.Wait();
  join_waiters.call();
  EXPECT_EQ(ep->transfer_completion_waiters_for_testing(), 0u);
}

TEST_F(EndpointHarness, ScopedTransferCompletionMoveAssignReleasesPreviousScope) {
  auto state = driver_test().driver()->GetDeviceState(kDeviceId);
  ASSERT_TRUE(state);
  Endpoint* ep0 = nullptr;
  Endpoint* ep1 = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    ep0 = &state->GetEndpoint(0);
    ep1 = &state->GetEndpoint(1);
  }

  libsync::Completion wait0_done;
  libsync::Completion wait1a_done;
  libsync::Completion wait1b_done;
  std::thread waiter0;
  std::thread waiter1a;
  std::thread waiter1b;
  auto join_waiters = fit::defer([&] {
    if (waiter0.joinable()) {
      waiter0.join();
    }
    if (waiter1a.joinable()) {
      waiter1a.join();
    }
    if (waiter1b.joinable()) {
      waiter1b.join();
    }
  });

  auto scope = std::make_optional(ep0->BeginTransferCompletion());
  waiter0 = std::thread([&] {
    ep0->WaitForTransferCompletions();
    wait0_done.Signal();
  });
  ep0->WaitForTransferCompletionWaiterForTesting(1);

  {
    Endpoint::ScopedTransferCompletion replacement = ep1->BeginTransferCompletion();
    waiter1a = std::thread([&] {
      ep1->WaitForTransferCompletions();
      wait1a_done.Signal();
    });
    ep1->WaitForTransferCompletionWaiterForTesting(1);
    EXPECT_FALSE(wait0_done.signaled());
    EXPECT_FALSE(wait1a_done.signaled());
    *scope = std::move(replacement);
  }

  // Previous ep0 scope must be released, while ep1 remains held after the
  // moved-from replacement is destroyed.
  wait0_done.Wait();
  waiter1b = std::thread([&] {
    ep1->WaitForTransferCompletions();
    wait1b_done.Signal();
  });
  ep1->WaitForTransferCompletionWaiterForTesting(2);
  EXPECT_FALSE(wait1a_done.signaled());
  EXPECT_FALSE(wait1b_done.signaled());

  // Move-assigning an empty scope releases ep1 as well.
  *scope = Endpoint::ScopedTransferCompletion{};
  wait1a_done.Wait();
  wait1b_done.Wait();
  join_waiters.call();
  EXPECT_EQ(ep0->transfer_completion_waiters_for_testing(), 0u);
  EXPECT_EQ(ep1->transfer_completion_waiters_for_testing(), 0u);
}

TEST_F(EndpointHarness, WaitForTransferCompletionsWakesAllWaiters) {
  auto state = driver_test().driver()->GetDeviceState(kDeviceId);
  ASSERT_TRUE(state);
  Endpoint* ep = nullptr;
  {
    fbl::AutoLock _(&state->transaction_lock());
    ep = &state->GetEndpoint(0);
  }

  constexpr size_t kWaiterCount = 3;
  std::array<libsync::Completion, kWaiterCount> done;
  std::vector<std::thread> waiters;
  waiters.reserve(kWaiterCount);
  auto join_waiters = fit::defer([&] {
    for (std::thread& waiter : waiters) {
      if (waiter.joinable()) {
        waiter.join();
      }
    }
  });

  auto scope = std::make_optional(ep->BeginTransferCompletion());
  for (size_t i = 0; i < kWaiterCount; ++i) {
    waiters.emplace_back([ep, &done, i] {
      ep->WaitForTransferCompletions();
      done[i].Signal();
    });
  }
  ep->WaitForTransferCompletionWaiterForTesting(kWaiterCount);
  for (size_t i = 0; i < kWaiterCount; ++i) {
    EXPECT_FALSE(done[i].signaled());
  }

  scope.reset();
  for (size_t i = 0; i < kWaiterCount; ++i) {
    done[i].Wait();
  }
  join_waiters.call();
  EXPECT_EQ(ep->transfer_completion_waiters_for_testing(), 0u);
}

TEST_F(EndpointHarness, OnUnboundSkipsCancelAndDisableWhenRingInactive) {
  auto state = driver_test().driver()->GetDeviceState(kDeviceId);
  ASSERT_TRUE(state);
  const int base_refs = state->ref_count_debug();

  auto verify_inactive_unbind = [&](const char* thread_name, auto prepare_ep, auto before_close) {
    async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
    loop.StartThread(thread_name);

    auto endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
    {
      fbl::AutoLock _(&state->transaction_lock());
      auto& ep = state->GetEndpoint(0);
      prepare_ep(ep);
      ASSERT_OK(ep.Connect(loop.dispatcher(), std::move(endpoints.server), state));
      ASSERT_TRUE(ep.IsBound());
    }

    fidl::SyncClient<fendpoint::Endpoint> client(std::move(endpoints.client));
    ASSERT_TRUE(client->GetInfo().is_ok());

    {
      fbl::AutoLock _(&state->transaction_lock());
      before_close(state->GetEndpoint(0));
    }

    // CancelAll on an inactive transfer ring must return ZX_ERR_IO_NOT_PRESENT without forwarding
    // to UsbHciCancelAll.
    auto cancel_res = client->CancelAll();
    ASSERT_TRUE(cancel_res.is_error());
    ASSERT_TRUE(cancel_res.error_value().is_domain_error())
        << cancel_res.error_value().FormatDescription();
    EXPECT_EQ(cancel_res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);

    // Closing a channel whose transfer ring is inactive must skip UsbHciCancelAll and
    // UsbHciDisableEndpoint (expected queues remain empty; any call fails the test).
    client = {};
    loop.Shutdown();

    {
      fbl::AutoLock _(&state->transaction_lock());
      EXPECT_FALSE(state->GetEndpoint(0).IsBound());
    }
    EXPECT_EQ(state->ref_count_debug(), base_refs);
    EXPECT_TRUE(expected_cancel_all_.empty());
    EXPECT_TRUE(expected_disable_endpoint_.empty());
  };

  // Subcase 1: transfer ring was never initialized.
  ASSERT_NO_FATAL_FAILURE(verify_inactive_unbind(
      "ep-inactive-unbind-thread",
      [](Endpoint& ep) {
        ep.set_ep_type(fdescriptor::EndpointType::kIsochronous);
        ASSERT_FALSE(ep.transfer_ring().active());
      },
      [](Endpoint& ep) { ASSERT_FALSE(ep.transfer_ring().active()); }));

  // Subcase 2: transfer ring was initialized and then synchronously deinitialized before unbind.
  ASSERT_NO_FATAL_FAILURE(verify_inactive_unbind(
      "ep-deinit-unbind-thread",
      [](Endpoint& ep) {
        ep.set_ep_type(fdescriptor::EndpointType::kBulk);
        ASSERT_OK(ep.Init(nullptr, nullptr));
        ASSERT_TRUE(ep.transfer_ring().active());
      },
      [](Endpoint& ep) {
        ASSERT_OK(ep.transfer_ring().DeinitIfActive());
        ASSERT_FALSE(ep.transfer_ring().active());
      }));
}

}  // namespace

TEST_F(EndpointHarness, XhciEndpointIndexMasksReservedBits) {
  // Valid endpoint addresses without reserved bits.
  EXPECT_EQ(XhciEndpointIndex(0x00), 0u);
  EXPECT_EQ(XhciEndpointIndex(0x01), 1u);
  EXPECT_EQ(XhciEndpointIndex(0x81), 2u);
  EXPECT_EQ(XhciEndpointIndex(0x0F), 29u);
  EXPECT_EQ(XhciEndpointIndex(0x8F), 30u);

  // Endpoint addresses with reserved bits 4-6 (0x70) set must mask to the 4-bit endpoint number
  // and never exceed the legal maximum index of 30 or underflow on endpoint 0.
  EXPECT_EQ(XhciEndpointIndex(0xFF), 30u);
  EXPECT_EQ(XhciEndpointIndex(0x7F), 29u);
  EXPECT_EQ(XhciEndpointIndex(0xA1), 2u);
  EXPECT_EQ(XhciEndpointIndex(0x21), 1u);
  EXPECT_EQ(XhciEndpointIndex(0x10), 0u);
  EXPECT_EQ(XhciEndpointIndex(0x70), 0u);
  EXPECT_EQ(XhciEndpointIndex(0x80), 0u);
  EXPECT_EQ(XhciEndpointIndex(0xF0), 0u);

  for (uint16_t raw = 0; raw <= 0xFF; ++raw) {
    uint8_t addr = static_cast<uint8_t>(raw);
    uint8_t idx = XhciEndpointIndex(addr);
    EXPECT_LE(idx, 30u);
    if ((addr & 0x0F) == 0) {
      EXPECT_EQ(idx, 0u);
    } else {
      EXPECT_GE(idx, 1u);
      EXPECT_EQ(idx, XhciEndpointIndex(addr & 0x8F));
    }
  }
}

TEST_F(EndpointHarness, IsochNonMultiplePacketCountTbcTlbpcAndTdSize) {
  Init(1, fdescriptor::EndpointType::kIsochronous);
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/512,
                                                       /*max_burst_size=*/3));
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, 2 * zx_system_get_page_size()));

  const uint8_t doorbell_target = static_cast<uint8_t>(2 + (XhciEndpointIndex(ep_->ep_addr()) - 1));

  // 1. Single-TRB non-multiple transfer: 1500 bytes -> ceil(1500 / 512) = 3 packets,
  // burst_size = 4 -> TBC = (3 - 1) / 4 = 0, TLBPC = (3 - 1) % 4 = 2, TD Size = 0 (single TRB).
  expected_ring_doorbell_.emplace(kSlot, doorbell_target);
  {
    std::vector<frequest::Request> requests;
    requests.emplace_back()
        .defer_completion(false)
        .information(
            frequest::RequestInfo::WithIsochronous(frequest::IsochronousRequestInfo().frame_id(0)))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(1500)
        .vmo_id(8);
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
  }
  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  auto iter = trbs().begin();
  auto* single_trb_group = (++iter)->get();
  ASSERT_EQ(single_trb_group->contig.size(), 1UL);
  TRB* trb = single_trb_group->contig.data();
  EXPECT_EQ(Control::FromTRB(trb).Type(), Control::Isoch);
  auto* isoch_trb = static_cast<Isoch*>(trb);
  EXPECT_EQ(isoch_trb->CHAIN(), 0UL);
  EXPECT_EQ(isoch_trb->IOC(), 1UL);
  EXPECT_EQ(isoch_trb->ISP(), 1UL);
  EXPECT_EQ(isoch_trb->LENGTH(), 1500UL);
  EXPECT_EQ(isoch_trb->SIZE(), 0UL);
  EXPECT_EQ(isoch_trb->SIA(), 1UL);
  EXPECT_EQ(isoch_trb->FrameID(), 0UL);
  EXPECT_EQ(isoch_trb->TBC(), 0UL);
  EXPECT_EQ(isoch_trb->TLBPC(), 2UL);

  // 2. Multi-TRB (3-TRB) scatter-gather transfer: 512 + 512 + 1488 = 2512 bytes ->
  // ceil(2512 / 512) = 5 packets, TBC = (5 - 1) / 4 = 1, TLBPC = (5 - 1) % 4 = 0,
  // TRB 0 (Isoch) TD Size = 5 - 1 = 4, TRB 1 (Normal) TD Size = 5 - 2 = 3, TRB 2 TD Size = 0.
  sync_completion_reset(&doorbell_);
  expected_ring_doorbell_.emplace(kSlot, doorbell_target);
  {
    std::vector<frequest::Request> requests;
    auto& data = requests.emplace_back()
                     .defer_completion(false)
                     .information(frequest::RequestInfo::WithIsochronous(
                         frequest::IsochronousRequestInfo().frame_id(10)))
                     .data()
                     .emplace();
    data.emplace_back().offset(0).size(512).vmo_id(8);
    data.emplace_back().offset(512).size(512).vmo_id(8);
    data.emplace_back().offset(1024).size(1488).vmo_id(8);
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
  }
  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  auto* multi_trb_group = (++iter)->get();
  ASSERT_EQ(multi_trb_group->contig.size(), 3UL);
  TRB* first_trb = multi_trb_group->contig.data();
  EXPECT_EQ(Control::FromTRB(first_trb).Type(), Control::Isoch);
  auto* first_isoch = static_cast<Isoch*>(first_trb);
  EXPECT_EQ(first_isoch->CHAIN(), 1UL);
  EXPECT_EQ(first_isoch->IOC(), 0UL);
  EXPECT_EQ(first_isoch->LENGTH(), 512UL);
  EXPECT_EQ(first_isoch->SIZE(), 4UL);
  EXPECT_EQ(first_isoch->SIA(), 0UL);
  EXPECT_EQ(first_isoch->FrameID(), 10UL);
  EXPECT_EQ(first_isoch->TBC(), 1UL);
  EXPECT_EQ(first_isoch->TLBPC(), 0UL);

  TRB* second_trb = first_trb + 1;
  EXPECT_EQ(Control::FromTRB(second_trb).Type(), Control::Normal);
  auto* second_normal = static_cast<Normal*>(second_trb);
  EXPECT_EQ(second_normal->CHAIN(), 1UL);
  EXPECT_EQ(second_normal->IOC(), 0UL);
  EXPECT_EQ(second_normal->LENGTH(), 512UL);
  EXPECT_EQ(second_normal->SIZE(), 3UL);

  TRB* third_trb = first_trb + 2;
  EXPECT_EQ(Control::FromTRB(third_trb).Type(), Control::Normal);
  auto* third_normal = static_cast<Normal*>(third_trb);
  EXPECT_EQ(third_normal->CHAIN(), 0UL);
  EXPECT_EQ(third_normal->IOC(), 1UL);
  EXPECT_EQ(third_normal->LENGTH(), 1488UL);
  EXPECT_EQ(third_normal->SIZE(), 0UL);

  // 3. Exact burst multiple: 2048 bytes -> 4 packets, TBC = (4 - 1) / 4 = 0, TLBPC = 3.
  sync_completion_reset(&doorbell_);
  expected_ring_doorbell_.emplace(kSlot, doorbell_target);
  {
    std::vector<frequest::Request> requests;
    requests.emplace_back()
        .defer_completion(false)
        .information(
            frequest::RequestInfo::WithIsochronous(frequest::IsochronousRequestInfo().frame_id(20)))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(2048)
        .vmo_id(8);
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
  }
  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  auto* exact_trb_group = (++iter)->get();
  ASSERT_EQ(exact_trb_group->contig.size(), 1UL);
  auto* exact_isoch = static_cast<Isoch*>(exact_trb_group->contig.data());
  EXPECT_EQ(exact_isoch->TBC(), 0UL);
  EXPECT_EQ(exact_isoch->TLBPC(), 3UL);
  EXPECT_EQ(exact_isoch->SIZE(), 0UL);

  // 4. Sub-packet scatter-gather split: 200 + 200 + 600 = 1000 bytes -> ceil(1000 / 512) = 2
  // packets, TRB 0 (200B -> 0 full packets) TD Size = 2, TRB 1 (400B -> 0 full packets) TD Size =
  // 2, TRB 2 (last) TD Size = 0.
  sync_completion_reset(&doorbell_);
  expected_ring_doorbell_.emplace(kSlot, doorbell_target);
  {
    std::vector<frequest::Request> requests;
    auto& data = requests.emplace_back()
                     .defer_completion(false)
                     .information(frequest::RequestInfo::WithIsochronous(
                         frequest::IsochronousRequestInfo().frame_id(30)))
                     .data()
                     .emplace();
    data.emplace_back().offset(0).size(200).vmo_id(8);
    data.emplace_back().offset(200).size(200).vmo_id(8);
    data.emplace_back().offset(400).size(600).vmo_id(8);
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
  }
  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  auto* sub_packet_group = (++iter)->get();
  ASSERT_EQ(sub_packet_group->contig.size(), 3UL);
  EXPECT_EQ(static_cast<Isoch*>(sub_packet_group->contig.data())->SIZE(), 2UL);
  EXPECT_EQ(static_cast<Normal*>(sub_packet_group->contig.data() + 1)->SIZE(), 2UL);
  EXPECT_EQ(static_cast<Normal*>(sub_packet_group->contig.data() + 2)->SIZE(), 0UL);

  // 5. Boundary-crossing sub-packet split at Enhanced SuperSpeed: 300 + 300 + 400 = 1000 bytes ->
  // ceil(1000 / 512) = 2 packets, TRB 0 (300 B -> 0 full packets) TD Size = 2,
  // TRB 1 (600 B cumulative -> 1 full packet) TD Size = 1, TRB 2 (last) TD Size = 0.
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/512,
                                                       /*max_burst_size=*/3,
                                                       fdescriptor::UsbSpeed::kEnhancedSuper));
  sync_completion_reset(&doorbell_);
  expected_ring_doorbell_.emplace(kSlot, doorbell_target);
  {
    std::vector<frequest::Request> requests;
    auto& data = requests.emplace_back()
                     .defer_completion(false)
                     .information(frequest::RequestInfo::WithIsochronous(
                         frequest::IsochronousRequestInfo().frame_id(40)))
                     .data()
                     .emplace();
    data.emplace_back().offset(0).size(300).vmo_id(8);
    data.emplace_back().offset(300).size(300).vmo_id(8);
    data.emplace_back().offset(600).size(400).vmo_id(8);
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
  }
  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  auto* cross_packet_group = (++iter)->get();
  ASSERT_EQ(cross_packet_group->contig.size(), 3UL);
  auto* cross_isoch = static_cast<Isoch*>(cross_packet_group->contig.data());
  EXPECT_EQ(cross_isoch->TBC(), 0UL);
  EXPECT_EQ(cross_isoch->TLBPC(), 1UL);
  EXPECT_EQ(cross_isoch->SIZE(), 2UL);
  EXPECT_EQ(static_cast<Normal*>(cross_packet_group->contig.data() + 1)->SIZE(), 1UL);
  EXPECT_EQ(static_cast<Normal*>(cross_packet_group->contig.data() + 2)->SIZE(), 0UL);
}

TEST_F(EndpointHarness, IsochTdSizeClampsToFiveBitMaximum) {
  Init(1, fdescriptor::EndpointType::kIsochronous);
  // max_burst_size=15 -> burst_size=16; 48 packets fit within TBC=2 (<=3), TLBPC=15 (<=15),
  // while remaining packet counts (47 and 46) exceed the 5-bit TD Size maximum of 31.
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/64,
                                                       /*max_burst_size=*/15));
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  const uint8_t doorbell_target = static_cast<uint8_t>(2 + (XhciEndpointIndex(ep_->ep_addr()) - 1));
  expected_ring_doorbell_.emplace(kSlot, doorbell_target);
  {
    std::vector<frequest::Request> requests;
    auto& data = requests.emplace_back()
                     .defer_completion(false)
                     .information(frequest::RequestInfo::WithIsochronous(
                         frequest::IsochronousRequestInfo().frame_id(5)))
                     .data()
                     .emplace();
    data.emplace_back().offset(0).size(64).vmo_id(8);
    data.emplace_back().offset(64).size(64).vmo_id(8);
    data.emplace_back().offset(128).size(2944).vmo_id(8);
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
  }
  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  auto* trb_group = (++trbs().begin())->get();
  ASSERT_EQ(trb_group->contig.size(), 3UL);
  auto* first = static_cast<Isoch*>(trb_group->contig.data());
  EXPECT_EQ(Control::FromTRB(first).Type(), Control::Isoch);
  EXPECT_EQ(first->TBC(), 2UL);
  EXPECT_EQ(first->TLBPC(), 15UL);
  EXPECT_EQ(first->SIZE(), 31UL);
  EXPECT_EQ(first->INTERRUPTER(), 0UL);

  auto* second = static_cast<Normal*>(trb_group->contig.data() + 1);
  EXPECT_EQ(Control::FromTRB(second).Type(), Control::Normal);
  EXPECT_EQ(second->SIZE(), 31UL);
  EXPECT_EQ(second->INTERRUPTER(), 0UL);

  auto* third = static_cast<Normal*>(trb_group->contig.data() + 2);
  EXPECT_EQ(Control::FromTRB(third).Type(), Control::Normal);
  EXPECT_EQ(third->SIZE(), 0UL);
}

TEST_F(EndpointHarness, ControlRequestClampsOversizedBufferToWLength) {
  Init(0);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  // 1. w_length > 0 with oversized buffer clamps Data stage TRB LENGTH to w_length.
  expected_ring_doorbell_.emplace(kSlot, 1);
  {
    std::vector<frequest::Request> requests;
    requests.emplace_back()
        .defer_completion(false)
        .information(frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
            fdescriptor::UsbSetup()
                .bm_request_type(kStandardDeviceIn)
                .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                .w_length(64))))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(256)
        .vmo_id(8);
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
  }
  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  auto iter = trbs().begin();
  auto* setup_trb = static_cast<struct Setup*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(setup_trb->TRT(), Setup::IN);
  auto* data_trb = static_cast<ControlData*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(data_trb->LENGTH(), 64UL);
  auto* status_trb = static_cast<Status*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_TRUE(status_trb->IOC());

  // 2. w_length == 0 with oversized buffer omits the Data stage even when bmRequestType is IN.
  sync_completion_reset(&doorbell_);
  expected_ring_doorbell_.emplace(kSlot, 1);
  {
    std::vector<frequest::Request> requests;
    requests.emplace_back()
        .defer_completion(false)
        .information(frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
            fdescriptor::UsbSetup()
                .bm_request_type(kStandardDeviceIn)
                .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                .w_length(0))))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(256)
        .vmo_id(8);
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
  }
  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  auto* no_data_setup = static_cast<struct Setup*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(no_data_setup->TRT(), Setup::NoDataStage);
  auto* no_data_status = static_cast<Status*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(no_data_status->DIRECTION(), 1UL);
  EXPECT_TRUE(no_data_status->IOC());
}

TEST_F(EndpointHarness, IsochRejectsOverflowedBurstCount) {
  Init(1, fdescriptor::EndpointType::kIsochronous);
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/512,
                                                       /*max_burst_size=*/0));
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, 2 * zx_system_get_page_size()));

  // 2560 bytes at 512 bytes/packet and burst_size=1 yields 5 packets -> TBC=4, exceeding 2-bit TBC.
  frequest::Request req;
  req.defer_completion(false)
      .information(
          frequest::RequestInfo::WithIsochronous(frequest::IsochronousRequestInfo().frame_id(0)))
      .data()
      .emplace()
      .emplace_back()
      .offset(0)
      .size(2560)
      .vmo_id(8);
  ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_INVALID_ARGS));
  EXPECT_EQ(trbs().size(), 1UL);
}

TEST_F(EndpointHarness, RejectZeroLengthNormalRequest) {
  Init(1);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  {
    SCOPED_TRACE("omitted data buffer");
    frequest::Request req;
    req.defer_completion(false).information(
        frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()));
    ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_INVALID_ARGS));
  }
  {
    SCOPED_TRACE("zero-byte BufferRegion");
    frequest::Request req;
    req.defer_completion(false)
        .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(0)
        .vmo_id(8);
    ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_INVALID_ARGS));
  }

  EXPECT_EQ(trbs().size(), 1UL);
}

TEST_F(EndpointHarness, RejectZeroLengthIsochRequest) {
  Init(1, fdescriptor::EndpointType::kIsochronous);
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/512));
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  {
    SCOPED_TRACE("omitted data buffer");
    frequest::Request req;
    req.defer_completion(false).information(
        frequest::RequestInfo::WithIsochronous(frequest::IsochronousRequestInfo().frame_id(0)));
    ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_INVALID_ARGS));
  }
  {
    SCOPED_TRACE("zero-byte BufferRegion");
    frequest::Request req;
    req.defer_completion(false)
        .information(
            frequest::RequestInfo::WithIsochronous(frequest::IsochronousRequestInfo().frame_id(0)))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(0)
        .vmo_id(8);
    ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_INVALID_ARGS));
  }

  EXPECT_EQ(trbs().size(), 1UL);
}

TEST_F(EndpointHarness, RejectControlNonZeroWLengthWithEmptyOrUndersizedBuffer) {
  Init(0);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  {
    SCOPED_TRACE("w_length > 0 with omitted data buffer");
    frequest::Request req;
    req.defer_completion(false).information(
        frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
            fdescriptor::UsbSetup()
                .bm_request_type(kStandardDeviceIn)
                .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                .w_length(64))));
    ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_INVALID_ARGS));
  }
  {
    SCOPED_TRACE("w_length > 0 with zero-byte BufferRegion");
    frequest::Request req;
    req.defer_completion(false)
        .information(frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
            fdescriptor::UsbSetup()
                .bm_request_type(kStandardDeviceOut)
                .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kSetDescriptor))
                .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                .w_length(64))))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(0)
        .vmo_id(8);
    ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_INVALID_ARGS));
  }
  {
    SCOPED_TRACE("w_length > 0 with undersized BufferRegion");
    frequest::Request req;
    req.defer_completion(false)
        .information(frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
            fdescriptor::UsbSetup()
                .bm_request_type(kStandardDeviceOut)
                .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kSetDescriptor))
                .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                .w_length(64))))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(32)
        .vmo_id(8);
    ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_BUFFER_TOO_SMALL));
  }
  EXPECT_EQ(trbs().size(), 1UL);
}

TEST_F(EndpointHarness, RejectMissingControlSetup) {
  Init(0);

  std::optional<frequest::RequestInfo> cases[] = {
      std::nullopt,
      frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()),
      frequest::RequestInfo::WithControl(frequest::ControlRequestInfo()),
  };
  for (size_t i = 0; i < std::size(cases); ++i) {
    SCOPED_TRACE(i);
    frequest::Request req;
    req.defer_completion(false);
    if (cases[i].has_value()) {
      req.information(std::move(*cases[i]));
    }
    ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_INVALID_ARGS));
  }
}

TEST_F(EndpointHarness, RejectMissingIsochFrameId) {
  Init(1, fdescriptor::EndpointType::kIsochronous);
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/512));
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  std::optional<frequest::RequestInfo> cases[] = {
      std::nullopt,
      frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()),
      frequest::RequestInfo::WithIsochronous(frequest::IsochronousRequestInfo()),
  };
  for (size_t i = 0; i < std::size(cases); ++i) {
    SCOPED_TRACE(i);
    frequest::Request req;
    req.defer_completion(false).data().emplace().emplace_back().offset(0).size(64).vmo_id(8);
    if (cases[i].has_value()) {
      req.information(std::move(*cases[i]));
    }
    ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_INVALID_ARGS));
  }
}

TEST_F(EndpointHarness, SkipZeroLengthScatterGatherRegions) {
  Init(1);

  std::optional<usb::Request<void>> owned_req;
  ASSERT_OK(usb::Request<void>::Alloc(&owned_req, zx_system_get_page_size(), 1,
                                      driver_test().driver()->UsbHciGetRequestSize()));

  sg_entry_t sg_entries[] = {
      {.length = 64, .offset = 0},
      {.length = 0, .offset = 64},
      {.length = 128, .offset = 128},
  };
  owned_req->request()->sg_list = sg_entries;
  owned_req->request()->sg_count = std::size(sg_entries);
  auto clear_sg = fit::defer([&] {
    // Clear stack-allocated sg_list pointer before owned_req's destructor calls
    // usb_request_release.
    owned_req->request()->sg_list = nullptr;
    owned_req->request()->sg_count = 0;
  });
  owned_req->request()->header.length = 192;

  size_t completion_count = 0;
  const usb_request_complete_callback_t complete_cb = {
      .callback = [](void* ctx, usb_request_t* req) { (*static_cast<size_t*>(ctx))++; },
      .ctx = &completion_count,
  };
  auto state = driver_test().driver()->GetDeviceState(kDeviceId);
  ASSERT_TRUE(state);
  EXPECT_TRUE(ep_->QueueRequestOnState(
      *state,
      Request(owned_req->request(), complete_cb, sizeof(usb_request_t), /*allow_destruct=*/false)));
  EXPECT_EQ(completion_count, 0u);

  // QueueRequestOnState does not ring the doorbell; check TRBs directly.
  ASSERT_EQ(trbs().size(), 2UL);
  auto* trb_group = (++trbs().begin())->get();
  ASSERT_EQ(trb_group->contig.size(), 2UL);

  auto* first = static_cast<Normal*>(trb_group->contig.data());
  EXPECT_EQ(Control::FromTRB(first).Type(), Control::Normal);
  EXPECT_EQ(first->LENGTH(), 64UL);
  EXPECT_EQ(first->SIZE(), 1UL);
  EXPECT_EQ(first->CHAIN(), 1UL);
  EXPECT_EQ(first->IOC(), 0UL);

  auto* second = first + 1;
  EXPECT_EQ(Control::FromTRB(second).Type(), Control::Normal);
  EXPECT_EQ(second->LENGTH(), 128UL);
  EXPECT_EQ(second->SIZE(), 0UL);
  EXPECT_EQ(second->CHAIN(), 0UL);
  EXPECT_EQ(second->IOC(), 1UL);

  // Test terminating early when header.length is exhausted before remaining sg_list entries.
  owned_req->request()->header.length = 64;
  EXPECT_TRUE(ep_->QueueRequestOnState(
      *state,
      Request(owned_req->request(), complete_cb, sizeof(usb_request_t), /*allow_destruct=*/false)));
  EXPECT_EQ(completion_count, 0u);

  ASSERT_EQ(trbs().size(), 3UL);
  auto* capped_group = trbs().back().get();
  ASSERT_EQ(capped_group->contig.size(), 1UL);
  auto* capped = static_cast<Normal*>(capped_group->contig.data());
  EXPECT_EQ(capped->LENGTH(), 64UL);
  EXPECT_EQ(capped->SIZE(), 0UL);
  EXPECT_EQ(capped->CHAIN(), 0UL);
  EXPECT_EQ(capped->IOC(), 1UL);
}

TEST_F(EndpointHarness, MixedValidAndInvalidQueueRequestsBatchRingsDoorbellOnce) {
  Init(1);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  const uint8_t doorbell_target = static_cast<uint8_t>(2 + (XhciEndpointIndex(ep_->ep_addr()) - 1));
  expected_ring_doorbell_.emplace(kSlot, doorbell_target);

  std::vector<frequest::Request> requests;
  // Invalid (omitted data buffer).
  requests.emplace_back().defer_completion(false).information(
      frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()));
  // Valid 64-byte request.
  requests.emplace_back()
      .defer_completion(false)
      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
      .data()
      .emplace()
      .emplace_back()
      .offset(0)
      .size(64)
      .vmo_id(8);
  // Invalid (zero-byte BufferRegion).
  requests.emplace_back()
      .defer_completion(false)
      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
      .data()
      .emplace()
      .emplace_back()
      .offset(0)
      .size(0)
      .vmo_id(8);

  ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());

  CompletionCatcher catcher;
  while (catcher.statuses().size() < 2u) {
    ASSERT_TRUE(client_.HandleOneEvent(catcher).ok());
  }
  ASSERT_EQ(catcher.statuses().size(), 2u);
  EXPECT_EQ(catcher.statuses()[0], ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(catcher.statuses()[1], ZX_ERR_INVALID_ARGS);

  sync_completion_wait(&doorbell_, zx::time::infinite().get());
  ASSERT_EQ(trbs().size(), 2UL);
  auto* trb_group = trbs().back().get();
  ASSERT_EQ(trb_group->contig.size(), 1UL);
  EXPECT_EQ(static_cast<Normal*>(trb_group->contig.data())->LENGTH(), 64UL);
}

TEST_F(EndpointHarness, IsochRejectsOverflowedLastBurstPacketCount) {
  Init(1, fdescriptor::EndpointType::kIsochronous);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, size_t{2} * zx_system_get_page_size()));

  for (const auto speed : {fdescriptor::UsbSpeed::kSuper, fdescriptor::UsbSpeed::kEnhancedSuper,
                           fdescriptor::UsbSpeed::kHigh}) {
    // max_burst_size=16 yields burst_size=17, exceeding xHCI 1.2 Table 6-9 max of 15 (burst 16).
    // Reject regardless of whether tdpc lands on TLBPC=0 (1 pkt), TLBPC=16 (17 pkts), or wraps
    // with an illegal 17-packet burst stride (18 pkts).
    ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/64,
                                                         /*max_burst_size=*/16, speed));
    for (const uint64_t packets : {1u, 17u, 18u}) {
      SCOPED_TRACE(fidl::ToUnderlying(speed) * 100 + packets);
      frequest::Request req;
      req.defer_completion(false)
          .information(frequest::RequestInfo::WithIsochronous(
              frequest::IsochronousRequestInfo().frame_id(0)))
          .data()
          .emplace()
          .emplace_back()
          .offset(0)
          .size(packets * 64)
          .vmo_id(8);
      ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_INVALID_ARGS));
    }
  }
  EXPECT_EQ(trbs().size(), 1UL);
}

TEST_F(EndpointHarness, IsochRejectsZeroMaxPacketSize) {
  Init(1, fdescriptor::EndpointType::kIsochronous);
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/0,
                                                       /*max_burst_size=*/0));
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  frequest::Request req;
  req.defer_completion(false)
      .information(
          frequest::RequestInfo::WithIsochronous(frequest::IsochronousRequestInfo().frame_id(0)))
      .data()
      .emplace()
      .emplace_back()
      .offset(0)
      .size(64)
      .vmo_id(8);
  ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_INVALID_ARGS));
  EXPECT_EQ(trbs().size(), 1UL);
}

TEST_F(EndpointHarness, RejectNormalRequestExceedingUint32Max) {
  Init(1);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  frequest::Request req;
  req.defer_completion(false)
      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
      .data()
      .emplace()
      .emplace_back()
      .offset(0)
      .size(static_cast<uint64_t>(UINT32_MAX) + 1)
      .vmo_id(8);
  ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_INVALID_ARGS));
  EXPECT_EQ(trbs().size(), 1UL);
}

TEST_F(EndpointHarness, ControlRequestClampsMultiRegionOversizedBufferToWLength) {
  Init(0);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  expected_ring_doorbell_.emplace(kSlot, 1);
  {
    std::vector<frequest::Request> requests;
    auto& data =
        requests.emplace_back()
            .defer_completion(false)
            .information(frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
                fdescriptor::UsbSetup()
                    .bm_request_type(kStandardDeviceIn)
                    .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                    .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                    .w_length(100))))
            .data()
            .emplace();
    data.emplace_back().offset(0).size(64).vmo_id(8);
    data.emplace_back().offset(64).size(64).vmo_id(8);
    data.emplace_back().offset(128).size(64).vmo_id(8);
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
  }
  sync_completion_wait(&doorbell_, zx::time::infinite().get());

  // Sentinel + Setup + Data (64 B) + Normal (36 B) + Status; third 64 B region is omitted.
  ASSERT_EQ(trbs().size(), 5UL);
  auto iter = trbs().begin();
  auto* setup_trb = static_cast<struct Setup*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(setup_trb->TRT(), Setup::IN);
  auto* data_trb = static_cast<ControlData*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(data_trb->LENGTH(), 64UL);
  EXPECT_EQ(data_trb->CHAIN(), 1UL);
  EXPECT_EQ(data_trb->SIZE(), 1UL);
  auto* normal_trb = static_cast<Normal*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(normal_trb->LENGTH(), 36UL);
  EXPECT_EQ(normal_trb->CHAIN(), 0UL);
  EXPECT_EQ(normal_trb->SIZE(), 0UL);
  auto* status_trb = static_cast<Status*>(static_cast<TRB*>((++iter)->get()));
  EXPECT_EQ(status_trb->DIRECTION(), 0UL);
  EXPECT_TRUE(status_trb->IOC());
}

TEST_F(EndpointHarness, IsochUsb2FullAndHighSpeedKeepTbcZeroAndClampTlbpc) {
  Init(1, fdescriptor::EndpointType::kIsochronous);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, size_t{2} * zx_system_get_page_size()));

  const uint8_t doorbell_target = static_cast<uint8_t>(2 + (XhciEndpointIndex(ep_->ep_addr()) - 1));
  auto queue_isoch = [&](uint64_t size) {
    sync_completion_reset(&doorbell_);
    expected_ring_doorbell_.emplace(kSlot, doorbell_target);
    std::vector<frequest::Request> requests;
    requests.emplace_back()
        .defer_completion(false)
        .information(
            frequest::RequestInfo::WithIsochronous(frequest::IsochronousRequestInfo().frame_id(0)))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(size)
        .vmo_id(8);
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
    sync_completion_wait(&doorbell_, zx::time::infinite().get());
  };

  // 1. Full-Speed oversized SCO read (258 B on 9 B/packet alt setting): TBC=0, TLBPC=0.
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/9,
                                                       /*max_burst_size=*/0,
                                                       fdescriptor::UsbSpeed::kFull));
  ASSERT_NO_FATAL_FAILURE(queue_isoch(258));
  auto* fs_isoch = static_cast<Isoch*>(trbs().back()->contig.data());
  EXPECT_EQ(fs_isoch->TBC(), 0UL);
  EXPECT_EQ(fs_isoch->TLBPC(), 0UL);
  EXPECT_EQ(fs_isoch->LENGTH(), 258UL);
  EXPECT_EQ(fs_isoch->SIZE(), 0UL);

  // 2. High-Speed 2x512 valid transfer (1024 B): TBC=0, TLBPC=1.
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/512,
                                                       /*max_burst_size=*/1,
                                                       fdescriptor::UsbSpeed::kHigh));
  ASSERT_NO_FATAL_FAILURE(queue_isoch(1024));
  auto* hs_valid = static_cast<Isoch*>(trbs().back()->contig.data());
  EXPECT_EQ(hs_valid->TBC(), 0UL);
  EXPECT_EQ(hs_valid->TLBPC(), 1UL);
  EXPECT_EQ(hs_valid->LENGTH(), 1024UL);

  // 3. High-Speed 2x512 single packet (512 B): TBC=0, TLBPC=0.
  ASSERT_NO_FATAL_FAILURE(queue_isoch(512));
  auto* hs_single = static_cast<Isoch*>(trbs().back()->contig.data());
  EXPECT_EQ(hs_single->TBC(), 0UL);
  EXPECT_EQ(hs_single->TLBPC(), 0UL);

  // 4. High-Speed 2x512 oversized transfer (2560 B = 5 packets): clamps TLBPC to burst_size - 1
  // (1) instead of wrapping modulo 2 to 0, and keeps TBC=0.
  ASSERT_NO_FATAL_FAILURE(queue_isoch(2560));
  auto* hs_oversized = static_cast<Isoch*>(trbs().back()->contig.data());
  EXPECT_EQ(hs_oversized->TBC(), 0UL);
  EXPECT_EQ(hs_oversized->TLBPC(), 1UL);
  EXPECT_EQ(hs_oversized->LENGTH(), 2560UL);
}

TEST_F(EndpointHarness, ControlCommitFlushesDataAndStatusBeforeSetupCycleBit) {
  Init(0);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));
  ASSERT_FALSE(driver_test().driver()->HasCoherentState());

  struct CommitRecord {
    TRB* start_trb = nullptr;
    bool start_pcs = false;
    std::vector<std::pair<TRB*, bool>> cycles;
  };
  std::vector<CommitRecord> commits;
  auto clear_hook = fit::defer([&] { set_commit_transaction_hook(nullptr); });
  set_commit_transaction_hook([&](const TransferRing::State& start) {
    commits.push_back(CommitRecord{
        .start_trb = start.trbs,
        .start_pcs = start.pcs,
        .cycles = SnapshotTrbCycles(),
    });
  });

  auto cycle_of = [](const CommitRecord& record, TRB* target) -> std::optional<bool> {
    for (const auto& [ptr, cycle] : record.cycles) {
      if (ptr == target) {
        return cycle;
      }
    }
    return std::nullopt;
  };

  auto queue_control = [&](uint16_t w_length) {
    commits.clear();
    sync_completion_reset(&doorbell_);
    expected_ring_doorbell_.emplace(kSlot, 1);
    std::vector<frequest::Request> requests;
    auto& req = requests.emplace_back().defer_completion(false).information(
        frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
            fdescriptor::UsbSetup()
                .bm_request_type(kStandardDeviceIn)
                .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                .w_length(w_length))));
    if (w_length > 0) {
      req.data().emplace().emplace_back().offset(0).size(w_length).vmo_id(8);
    }
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
    sync_completion_wait(&doorbell_, zx::time::infinite().get());
  };

  // 1. Non-coherent 3-stage control request flushes Data/Status before activating Setup cycle bit.
  ASSERT_NO_FATAL_FAILURE(queue_control(64));
  auto iter = trbs().begin();
  TRB* setup_trb = static_cast<TRB*>((++iter)->get());
  TRB* data_trb = static_cast<TRB*>((++iter)->get());
  TRB* status_trb = static_cast<TRB*>((++iter)->get());
  ASSERT_EQ(commits.size(), 2u);
  EXPECT_EQ(commits[0].start_trb, data_trb);
  EXPECT_TRUE(commits[0].start_pcs);
  EXPECT_EQ(cycle_of(commits[0], setup_trb), std::optional<bool>(false));
  EXPECT_EQ(cycle_of(commits[0], data_trb), std::optional<bool>(true));
  EXPECT_EQ(cycle_of(commits[0], status_trb), std::optional<bool>(true));
  EXPECT_EQ(cycle_of(commits[1], setup_trb), std::optional<bool>(true));
  EXPECT_EQ(Control::FromTRB(setup_trb).Type(), Control::Setup);

  // 2. Non-coherent 2-stage control request (no Data stage) commits Setup after Status flush.
  ASSERT_NO_FATAL_FAILURE(queue_control(0));
  TRB* no_data_setup = static_cast<TRB*>((++iter)->get());
  TRB* no_data_status = static_cast<TRB*>((++iter)->get());
  ASSERT_EQ(commits.size(), 1u);
  EXPECT_EQ(cycle_of(commits[0], no_data_setup), std::optional<bool>(true));
  EXPECT_EQ(cycle_of(commits[0], no_data_status), std::optional<bool>(true));

  // 3. Coherent 3-stage control request skips the extra pre-Setup Data/Status flush.
  auto restore_coherent = fit::defer(
      [this] { driver_test().driver()->SetHasCoherentCacheForTesting(/*coherent=*/false); });
  driver_test().driver()->SetHasCoherentCacheForTesting(/*coherent=*/true);
  ASSERT_NO_FATAL_FAILURE(queue_control(64));
  TRB* coherent_setup = static_cast<TRB*>((++iter)->get());
  ASSERT_EQ(commits.size(), 1u);
  EXPECT_EQ(cycle_of(commits[0], coherent_setup), std::optional<bool>(true));
}

TEST_F(EndpointHarness, IsochRevalidatesTokenAndContextAfterWaitForIsochronousReady) {
  Init(1, fdescriptor::EndpointType::kIsochronous);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, size_t{2} * zx_system_get_page_size()));

  const uint8_t doorbell_target = static_cast<uint8_t>(2 + (XhciEndpointIndex(ep_->ep_addr()) - 1));
  auto make_isoch_req = [](uint64_t size, uint64_t frame_id) {
    frequest::Request req;
    req.defer_completion(false)
        .information(frequest::RequestInfo::WithIsochronous(
            frequest::IsochronousRequestInfo().frame_id(frame_id)))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(size)
        .vmo_id(8);
    return req;
  };

  // Capture DeviceState and slot size on the driver test dispatcher thread so the frame hook
  // (which runs on ep-thread) never calls driver_test().driver() off-dispatcher.
  auto state = driver_test().driver()->GetDeviceState(kDeviceId);
  ASSERT_TRUE(state);
  const size_t slot_size = driver_test().driver()->slot_size_bytes();
  const uint8_t ep_ctx_index = XhciEndpointIndex(ep_->ep_addr());
  auto set_max_packet_size = [&](uint16_t max_packet_size) {
    fbl::AutoLock _(&state->transaction_lock());
    const dma_buffer::PagedBuffer& input_context = *state->GetInputContext();
    EndpointContext endpoint_context = ReadEndpointContext(input_context, slot_size, ep_ctx_index);
    endpoint_context.set_MAX_PACKET_SIZE(max_packet_size);
    WriteEndpointContext(input_context, slot_size, ep_ctx_index, endpoint_context);
  };
  auto clear_hook = fit::defer([&] { set_get_current_frame_hook(nullptr); });

  // 1. Endpoint context changes while transaction_lock() is released during wait: driver re-reads
  // the new max_packet_size (256 B) and computes TBC=1, TLBPC=1 for 1500 B (6 packets).
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/512,
                                                       /*max_burst_size=*/3));
  set_get_current_frame_hook([&] -> uint64_t {
    set_max_packet_size(256);
    return 0;
  });
  expected_ring_doorbell_.emplace(kSlot, doorbell_target);
  {
    std::vector<frequest::Request> requests;
    requests.push_back(make_isoch_req(1500, /*frame_id=*/1));
    ASSERT_TRUE(client_->QueueRequests(std::move(requests)).is_ok());
  }
  sync_completion_wait(&doorbell_, zx::time::infinite().get());
  auto* reconfigured_isoch = static_cast<Isoch*>(trbs().back()->contig.data());
  EXPECT_EQ(reconfigured_isoch->TBC(), 1UL);
  EXPECT_EQ(reconfigured_isoch->TLBPC(), 1UL);

  // 2. Endpoint context switches to max_packet_size=0 during wait: rejected cleanly.
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/512,
                                                       /*max_burst_size=*/3));
  const size_t trbs_before_zero_mps = trbs().size();
  set_get_current_frame_hook([&] -> uint64_t {
    set_max_packet_size(0);
    return 0;
  });
  ASSERT_NO_FATAL_FAILURE(
      ExpectRequestCompletion(make_isoch_req(1500, /*frame_id=*/1), ZX_ERR_INVALID_ARGS));
  EXPECT_EQ(trbs().size(), trbs_before_zero_mps);

  // 3. Transfer ring is reinitialized (token incremented) during wait: canceled cleanly.
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/512,
                                                       /*max_burst_size=*/3));
  const size_t trbs_before_reinit = trbs().size();
  set_get_current_frame_hook([&] -> uint64_t {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_OK(ep_->transfer_ring().DeinitIfActive());
    EXPECT_OK(ep_->Init(nullptr, nullptr));
    ep_->transfer_ring().SetIsochronous();
    return 0;
  });
  ASSERT_NO_FATAL_FAILURE(
      ExpectRequestCompletion(make_isoch_req(1500, /*frame_id=*/1), ZX_ERR_CANCELED));
  // Only the sentinel TRB created by Init() was added; no contiguous transfer TRBs were allocated.
  EXPECT_EQ(trbs().size(), trbs_before_reinit + 1);
}

TEST_F(EndpointHarness, IsochRejectsInactiveRingAndReplacedStateAfterWait) {
  Init(1, fdescriptor::EndpointType::kIsochronous);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  UsbXhci* xhci = driver_test().driver();
  auto state = xhci->GetDeviceState(kDeviceId);
  ASSERT_TRUE(state);
  Endpoint* ep = ep_.get();
  auto replacement = MakeAddressedDeviceState(xhci);
  auto restore = fit::defer([&] {
    set_get_current_frame_hook(nullptr);
    (void)client_->GetInfo();
    xhci->SetDeviceState(kDeviceId, state);
    {
      fbl::AutoLock _(&state->transaction_lock());
      ep->transfer_ring().set_stall(false);
      if (!ep->transfer_ring().active()) {
        EXPECT_OK(ep->Init(nullptr, nullptr));
      }
    }
    replacement->ResetHci();
  });

  auto make_isoch_req = [] {
    frequest::Request req;
    req.defer_completion(false)
        .information(
            frequest::RequestInfo::WithIsochronous(frequest::IsochronousRequestInfo().frame_id(1)))
        .data()
        .emplace()
        .emplace_back()
        .offset(0)
        .size(64)
        .vmo_id(8);
    return req;
  };

  // 1. Ring deinitialized during wait returns ZX_ERR_IO_NOT_PRESENT (even if
  // the stall flag is set).
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/512));
  const size_t trbs_before_deinit = trbs().size();
  set_get_current_frame_hook([ep, state] -> uint64_t {
    fbl::AutoLock _(&state->transaction_lock());
    EXPECT_OK(ep->transfer_ring().DeinitIfActive());
    ep->transfer_ring().set_stall(true);
    return 0;
  });
  ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(make_isoch_req(), ZX_ERR_IO_NOT_PRESENT));
  ASSERT_TRUE(client_->GetInfo().is_ok());
  EXPECT_EQ(trbs().size(), trbs_before_deinit);
  EXPECT_FALSE(sync_completion_signaled(&doorbell_));

  {
    fbl::AutoLock _(&state->transaction_lock());
    ep->transfer_ring().set_stall(false);
    ASSERT_OK(ep->Init(nullptr, nullptr));
  }
  ASSERT_NO_FATAL_FAILURE(ConfigureIsochronousEndpoint(/*max_packet_size=*/512));

  // 2. Replaced DeviceState during wait (active ring) is rejected ahead of
  // stall handling.
  const size_t trbs_before_swap = trbs().size();
  set_get_current_frame_hook([xhci, ep, state, replacement] -> uint64_t {
    xhci->SetDeviceState(kDeviceId, replacement);
    fbl::AutoLock _(&state->transaction_lock());
    ep->transfer_ring().set_stall(true);
    return 0;
  });
  ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(make_isoch_req(), ZX_ERR_IO_NOT_PRESENT));
  ASSERT_TRUE(client_->GetInfo().is_ok());
  EXPECT_EQ(trbs().size(), trbs_before_swap);
  EXPECT_FALSE(sync_completion_signaled(&doorbell_));
}

TEST_F(EndpointHarness, NormalAssignContextFailurePreservesRequestWithoutActivatingCycleBit) {
  Init(1);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  size_t commit_count = 0;
  auto cleanup = fit::defer([&] {
    set_assign_context_status(ZX_OK);
    set_commit_transaction_hook(nullptr);
  });
  set_assign_context_status(ZX_ERR_NO_MEMORY);
  set_commit_transaction_hook([&](const TransferRing::State&) { commit_count++; });
  reset_restore_count();

  // Multi-region (2-TRB) request verifies neither head nor trailing TRBs receive active cycle bits.
  frequest::Request req;
  auto& data = req.defer_completion(false)
                   .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                   .data()
                   .emplace();
  data.emplace_back().offset(0).size(64).vmo_id(8);
  data.emplace_back().offset(64).size(64).vmo_id(8);
  ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_NO_MEMORY));

  EXPECT_EQ(commit_count, 0u);
  EXPECT_GE(restore_count(), 1u);
  ASSERT_EQ(trbs().size(), 2UL);
  const auto& contig = trbs().back()->contig;
  ASSERT_EQ(contig.size(), 2UL);
  for (size_t i = 0; i < contig.size(); ++i) {
    SCOPED_TRACE(i);
    EXPECT_FALSE(Control::FromTRB(const_cast<TRB*>(&contig[i])).Cycle());
    EXPECT_EQ(contig[i].ptr, 0u);
  }
}

TEST_F(EndpointHarness, ControlAssignContextFailurePreservesRequestWithoutActivatingCycleBit) {
  Init(0);
  ASSERT_NO_FATAL_FAILURE(RegisterTestVmo(8, zx_system_get_page_size()));

  size_t commit_count = 0;
  auto cleanup = fit::defer([&] {
    set_assign_context_status(ZX_OK);
    set_commit_transaction_hook(nullptr);
  });
  set_assign_context_status(ZX_ERR_NO_MEMORY);
  set_commit_transaction_hook([&](const TransferRing::State&) { commit_count++; });
  reset_restore_count();

  // Multi-region (Setup + Data + Normal + Status) request verifies no TRB receives an active cycle.
  frequest::Request req;
  auto& data =
      req.defer_completion(false)
          .information(frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
              fdescriptor::UsbSetup()
                  .bm_request_type(kStandardDeviceIn)
                  .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                  .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                  .w_length(128))))
          .data()
          .emplace();
  data.emplace_back().offset(0).size(64).vmo_id(8);
  data.emplace_back().offset(64).size(64).vmo_id(8);
  ASSERT_NO_FATAL_FAILURE(ExpectRequestCompletion(std::move(req), ZX_ERR_NO_MEMORY));

  EXPECT_EQ(commit_count, 0u);
  EXPECT_GE(restore_count(), 1u);
  // Sentinel + Setup + Data + Normal + Status.
  ASSERT_EQ(trbs().size(), 5UL);
  auto iter = trbs().begin();
  for (size_t i = 0; i < 4; ++i) {
    SCOPED_TRACE(i);
    TRB* trb = static_cast<TRB*>((++iter)->get());
    EXPECT_FALSE(Control::FromTRB(trb).Cycle());
  }
}

}  // namespace usb_xhci
