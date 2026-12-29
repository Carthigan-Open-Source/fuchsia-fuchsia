// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/driver/fake-bti/cpp/fake-bti.h>
#include <lib/fpromise/single_threaded_executor.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/sync/cpp/completion.h>

#include <algorithm>
#include <limits>

#include <gtest/gtest.h>

#include "src/devices/usb/drivers/dwc3/dwc3-test-fixture.h"
#include "src/devices/usb/drivers/dwc3/dwc3.h"
#include "src/lib/testing/predicates/status.h"

namespace dwc3 {

namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fdci = fuchsia_hardware_usb_dci;
namespace frequest = fuchsia_hardware_usb_request;

namespace {
void AssertZlpChainedControlBits(const std::vector<dwc3_trb_t>& trbs, bool enqueue_many) {
  ASSERT_GE(trbs.size(), 2u);
  // First TRB is chained into the trailing ZLP TRB without IOC or LST.
  uint32_t expected = TRB_TRBCTL_NORMAL | TRB_CHN | TRB_HWO;
  EXPECT_EQ(trbs[0].control, expected);

  // Trailing ZLP TRB terminates the chain with IOC (and LST in single-transfer mode).
  uint32_t expected_control = TRB_TRBCTL_NORMAL | TRB_IOC | TRB_HWO | (enqueue_many ? 0u : TRB_LST);
  EXPECT_EQ(trbs[1].control, expected_control);
  EXPECT_EQ(TRB_BUFSIZ(trbs[1].status), 0u);
}
}  // namespace

// Non-parameterized base fixture for DWC3 endpoint tests.
template <typename Base>
class Dwc3EndpointsTestFixture : public Base {
 public:
  using Endpoint = typename Base::Endpoint;
  using TransferState = typename Base::TransferState;
  using UserEndpoint = typename Base::UserEndpoint;
  using Base::dut_;
  using Base::GetBti;
  using Base::GetPlatformExtension;
  using Base::GetUserEndpoint;
  using Base::TriggerConnectionPlugIn;
  using Base::TriggerEpTransferComplete;
  using Base::TriggerEpTransferEnded;
  using Base::TriggerEpTransferInProgress;
  using Base::TriggerEpTransferNotReady;
  using Base::TriggerEpTransferStarted;
  using Base::UsbAddressToEpNum;
  using Base::WaitForPhy;

  static constexpr uint32_t kResourceId = 12;

  void SetUp() override {
    Base::SetUp();
    dut_.RunInEnvironmentTypeContext([&](Environment& env) {
      // Mock GHWPARAMS0 to return MDWIDTH = 2 (128-bit = 16 bytes).
      auto& ghwparams0 = env.reg_region()[GHWPARAMS0::Get().addr()];
      ghwparams0.SetReadCallback([] -> uint32_t {
        return GHWPARAMS0::Get().FromValue(0).set_DWC_USB31_MDWIDTH(2).reg_value();
      });
      // Mock GRXFIFOSIZ for FIFO 0 to have depth 64 (1024 bytes).
      auto& grxfifosiz0 = env.reg_region()[GRXFIFOSIZ::Get(0).addr()];
      grxfifosiz0.SetReadCallback(
          [] -> uint32_t { return GRXFIFOSIZ::Get(0).FromValue(0).set_RXFDEP(64).reg_value(); });
      // Mock GTXFIFOSIZ for FIFOs to have depth 64 (1024 bytes).
      for (unsigned i = 0; i < 16; i++) {
        auto& gtxfifosiz = env.reg_region()[GTXFIFOSIZ::Get(i).addr()];
        gtxfifosiz.SetReadCallback(
            [i] -> uint32_t { return GTXFIFOSIZ::Get(i).FromValue(0).set_TXFDEP(64).reg_value(); });
      }
    });

    // Start the client loop thread to process async callbacks.
    ASSERT_OK(client_loop_.StartThread("client-loop"));
  }

  void TearDown() override {
    ep_client_ = {};
    dci_ = {};
    client_loop_.Shutdown();
    Base::TearDown();
  }

 protected:
  void TriggerConnection(bool start_controller = true,
                         fdescriptor::UsbSpeed speed = fdescriptor::UsbSpeed::kSuper) {
    TriggerConnectionPlugIn(speed);

    auto dci_service = dut_.template Connect<fdci::UsbDciService::Device>();
    ASSERT_TRUE(dci_service.is_ok())
        << "Failed to connect to UsbDciService: " << dci_service.status_string();
    dci_.Bind(std::move(*dci_service));

    if (start_controller) {
      fidl::WireResult res = dci_->StartController();
      ASSERT_OK(res.status());
    }
  }

  void SetupEndpoint(uint8_t ep_address, fdescriptor::EndpointType ep_type,
                     uint16_t max_packet_size) {
    ASSERT_NO_FATAL_FAILURE(ConfigureEndpoint(ep_address, ep_type, max_packet_size));

    zx::result endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
    ASSERT_OK(endpoints);
    auto [client_end, server_end] = std::move(*endpoints);

    fidl::WireResult conn_res = dci_->ConnectToEndpoint(ep_address, std::move(server_end));
    ASSERT_OK(conn_res.status());
    ASSERT_TRUE(conn_res.value().is_ok()) << "ConnectToEndpoint protocol failed: "
                                          << zx_status_get_string(conn_res.value().error_value());

    ep_client_.Bind(std::move(client_end), client_loop_.dispatcher(), &event_handler_);
  }

  // Configures (or, after a bus reset disabled it, re-configures) the endpoint over the DCI
  // protocol without touching the Endpoint channel bound by SetupEndpoint().
  void ConfigureEndpoint(uint8_t ep_address, fdescriptor::EndpointType ep_type,
                         uint16_t max_packet_size) {
    fdescriptor::wire::UsbEndpointDescriptor ep_desc{
        .b_length = sizeof(fdescriptor::wire::UsbEndpointDescriptor),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = ep_address,
        .bm_attributes = static_cast<uint8_t>(ep_type),
        .w_max_packet_size = max_packet_size,
        .b_interval = 0,
    };
    fdescriptor::wire::UsbSsEpCompDescriptor ss_comp_desc{
        .b_length = sizeof(fdescriptor::wire::UsbSsEpCompDescriptor),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
        .b_max_burst = 0,
        .bm_attributes = 0,
        .w_bytes_per_interval = 0,
    };

    fidl::WireResult config_res = dci_->ConfigureEndpoint(ep_desc, ss_comp_desc);
    ASSERT_OK(config_res.status());
    ASSERT_TRUE(config_res.value().is_ok())
        << "ConfigureEndpoint protocol failed: "
        << zx_status_get_string(config_res.value().error_value());
  }

  void RegisterVmo(uint8_t vmo_id, uint64_t size) {
    fidl::Arena arena;
    fendpoint::wire::VmoInfo vmo_info =
        fendpoint::wire::VmoInfo::Builder(arena).id(vmo_id).size(size).Build();

    fidl::WireResult result = ep_client_.wire_sync()->RegisterVmos(
        fidl::VectorView<fendpoint::wire::VmoInfo>::FromExternal(&vmo_info, 1));
    ASSERT_OK(result.status());
    EXPECT_EQ(result->vmos.size(), 1UL);
    EXPECT_EQ(result->vmos[0].id(), vmo_id);
  }

  void QueueRequest(uint8_t vmo_id, uint64_t offset, uint64_t size,
                    fdescriptor::EndpointType ep_type, bool short_bit = false) {
    QueueRequests(1, vmo_id, offset, size, ep_type, short_bit);
  }

  void QueueRequests(size_t count, uint8_t vmo_id, uint64_t offset, uint64_t size,
                     fdescriptor::EndpointType ep_type, bool short_bit = false) {
    std::vector<frequest::Request> reqs;
    reqs.reserve(count);
    for (size_t i = 0; i < count; i++) {
      // EndpointServer::get_iter rejects a BufferRegion with size == 0 with ZX_ERR_INVALID_ARGS;
      // zero-length transfers are represented by an empty `data` vector.
      std::vector<frequest::BufferRegion> regions;
      if (size > 0) {
        frequest::BufferRegion region;
        region.vmo_id(vmo_id);
        region.offset(offset + (size * i));
        region.size(size);

        regions.reserve(1);
        regions.push_back(std::move(region));
      }

      frequest::RequestInfo req_info =
          (ep_type == fdescriptor::EndpointType::kBulk)
              ? frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{})
              : frequest::RequestInfo::WithInterrupt(frequest::InterruptRequestInfo{});

      frequest::Request req;
      req.data(std::move(regions));
      req.defer_completion(false);
      req.information(std::move(req_info));
      req.short_(short_bit);
      reqs.push_back(std::move(req));
    }

    // QueueRequests is a one-way (fire-and-forget) FIDL method; calling it on fidl::SharedClient
    // synchronously writes to the channel and returns fit::result<fidl::OneWayError>.
    fit::result result = ep_client_->QueueRequests({std::move(reqs)});
    ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                                << result.error_value().FormatDescription();
  }

  void WaitForState(uint8_t ep_num, TransferState expected_state) {
    dut_.runtime().RunUntil([&] {
      return dut_.template RunInDriverContext<bool>([&](Dwc3& drv) {
        return GetUserEndpoint(drv, ep_num).ep.transfer_state == expected_state;
      });
    });
  }

  void WaitForQueuedCount(uint8_t ep_num, size_t count) {
    dut_.runtime().RunUntil([&] {
      return dut_.template RunInDriverContext<bool>([&](Dwc3& drv) {
        return GetUserEndpoint(drv, ep_num).server->queued_reqs.size() == count;
      });
    });
  }

  void WaitForActiveCount(uint8_t ep_num, size_t count) {
    dut_.runtime().RunUntil([&] {
      return dut_.template RunInDriverContext<bool>([&](Dwc3& drv) {
        return GetUserEndpoint(drv, ep_num).server->active_reqs.size() == count;
      });
    });
  }

  // Waits for EpServer::OnUnbound() to have moved the endpoint into `expected_state` and released
  // the endpoint server's registered VMO table.
  void WaitForUnbound(uint8_t ep_num, TransferState expected_state) {
    dut_.runtime().RunUntil([&] {
      return dut_.template RunInDriverContext<bool>([&](Dwc3& drv) {
        auto& uep = GetUserEndpoint(drv, ep_num);
        return uep.ep.transfer_state == expected_state &&
               uep.server->GetRegisteredVmosInfo().empty();
      });
    });
  }

  fidl::WireSharedClient<fdci::UsbDci> ConnectAsyncDci() {
    auto dci_async_service = dut_.template Connect<fdci::UsbDciService::Device>();
    ZX_ASSERT(dci_async_service.is_ok());
    return fidl::WireSharedClient<fdci::UsbDci>(std::move(*dci_async_service),
                                                client_loop_.dispatcher());
  }

  void WaitForHardwareIdleCallback(uint8_t ep_num, size_t expected_count = 1) {
    dut_.runtime().RunUntil([&] {
      return dut_.template RunInDriverContext<bool>([&](Dwc3& drv) {
        return GetUserEndpoint(drv, ep_num).on_hardware_idle_callbacks.size() >= expected_count;
      });
    });
  }

  void ExpectEndpointIdle(uint8_t ep_num) {
    dut_.RunInDriverContext([&](Dwc3& drv) {
      auto& uep = GetUserEndpoint(drv, ep_num);
      EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
      EXPECT_TRUE(uep.server->queued_reqs.empty());
      EXPECT_TRUE(uep.server->active_reqs.empty());
      EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
      EXPECT_EQ(uep.ep.queued_trbs, 0u);
    });
  }

  // A VMO size that no driver-owned DMA buffer uses (those are one page, or 64 KiB for EP0), so a
  // registered VMO of this size can be identified among the fake BTI's pinned VMOs.
  static uint64_t UniqueVmoSize() { return 3ul * zx_system_get_page_size(); }

  bool IsVmoSizePinned(uint64_t size) {
    return dut_.template RunInDriverContext<bool>([&](Dwc3& drv) {
      zx::result pinned = fake_bti::GetPinnedVmo(GetBti(drv).borrow());
      ZX_ASSERT(pinned.is_ok());
      return std::ranges::any_of(
          *pinned, [&](const fake_bti::FakeBtiPinnedVmoInfo& info) { return info.size == size; });
    });
  }

  void SetupBulkEndpointForActiveTransfer(
      uint8_t ep_address, fidl::WireSharedClient<fdci::UsbDci>& out_async_dci,
      uint16_t max_packet_size = 512, fdescriptor::UsbSpeed speed = fdescriptor::UsbSpeed::kSuper) {
    SetEnableEnqueueManyTrbs(true);
    TriggerConnection(/*start_controller=*/true, speed);
    SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, max_packet_size);
    RegisterVmo(1, 4096);
    dut_.RunInDriverContext([&](Dwc3& drv) { Dwc3TestHelper::SetConnectionSpeed(drv, speed); });

    auto dci_async_service = dut_.template Connect<fdci::UsbDciService::Device>();
    ASSERT_OK(dci_async_service);
    out_async_dci.Bind(std::move(*dci_async_service), client_loop_.dispatcher());
  }

  void StartActiveBulkTransfer(uint8_t ep_address, uint16_t length = 512) {
    const uint8_t ep_num = UsbAddressToEpNum(ep_address);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
    dut_.runtime().RunUntilIdle();

    QueueRequest(1, 0, length, fdescriptor::EndpointType::kBulk);
    WaitForState(ep_num, TransferState::kStartingOngoing);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
    WaitForState(ep_num, TransferState::kActiveOngoing);
    WaitForActiveCount(ep_num, 1u);
  }

  // What the controller would observe at the DEPUPDXFER doorbells of one endpoint.
  struct UpdateTransferProbe {
    std::atomic<uint32_t> update_writes{0};
    std::atomic<uint32_t> last_update_cmd{0};
    std::atomic<uint32_t> busy_reads_remaining{0};
    std::atomic<uint32_t> depcmd_reads_after_update{0};
    std::atomic<uint32_t> depcmdpar_writes{0};
    // The endpoint's ring, and its slots [trb_start, trb_start + trbs_at_doorbell.size()) as read
    // at the last DEPUPDXFER write. Only accessed on the driver dispatcher.
    TrbFifo* fifo = nullptr;
    size_t trb_start = 0;
    std::vector<dwc3_trb_t> trbs_at_doorbell;
  };

  // Returns `count` TRBs of `fifo` starting at ring slot `start`, following the wrap from the last
  // slot before the link TRB back to slot 0.
  static std::vector<dwc3_trb_t> ReadRingTrbs(TrbFifo& fifo, size_t start, size_t count) {
    dwc3_trb_t* const base = fifo.current_read() - fifo.ReadOffset();
    std::vector<dwc3_trb_t> trbs;
    trbs.reserve(count);
    for (size_t i = 0; i < count; i++) {
      trbs.push_back(base[(start + i) % fifo.TotalSlots()]);
    }
    return trbs;
  }

  // Checks that every TRB snapshotted at the DEPUPDXFER doorbell was already owned by the
  // controller and fully written, i.e. matches what the driver left in the ring afterwards.
  static void ExpectTrbsCommittedAtDoorbell(const UpdateTransferProbe& probe, TrbFifo& fifo) {
    const std::vector<dwc3_trb_t> final_trbs =
        ReadRingTrbs(fifo, probe.trb_start, probe.trbs_at_doorbell.size());
    for (size_t i = 0; i < final_trbs.size(); i++) {
      const dwc3_trb_t& at_doorbell = probe.trbs_at_doorbell[i];
      EXPECT_NE(at_doorbell.control & TRB_HWO, 0u) << "TRB " << i;
      EXPECT_EQ(at_doorbell.ptr_low, final_trbs[i].ptr_low) << "TRB " << i;
      EXPECT_EQ(at_doorbell.ptr_high, final_trbs[i].ptr_high) << "TRB " << i;
      EXPECT_EQ(at_doorbell.status, final_trbs[i].status) << "TRB " << i;
      EXPECT_EQ(at_doorbell.control, final_trbs[i].control) << "TRB " << i;
    }
  }

  // Makes DEPCMD(ep_num) hold CMDACT for `cmdact_busy_reads` reads after each command written with
  // CMDACT=1, counts DEPCMDPARn writes, and snapshots the `trb_count` ring slots starting at the
  // endpoint's current write position whenever DEPUPDXFER is written. The returned guard restores
  // the default register callbacks.
  [[nodiscard]] auto InstallUpdateTransferProbe(uint8_t ep_num, size_t trb_count,
                                                uint32_t cmdact_busy_reads,
                                                std::shared_ptr<UpdateTransferProbe> probe) {
    dut_.RunInDriverContext([ep_num, &probe](Dwc3& drv) {
      probe->fifo = &GetUserEndpoint(drv, ep_num).fifo;
      probe->trb_start = probe->fifo->WriteOffset();
    });
    dut_.RunInEnvironmentTypeContext(
        [ep_num, trb_count, cmdact_busy_reads, probe](Environment& env) {
          auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
          depcmd.SetWriteCallback([ep_num, trb_count, cmdact_busy_reads, probe](uint64_t val_raw) {
            auto cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
            if (cmd.CMDTYP() == DEPCMD::DEPUPDXFER) {
              // DEPCMD is written from the driver dispatcher, so the ring can be read here.
              probe->trbs_at_doorbell = ReadRingTrbs(*probe->fifo, probe->trb_start, trb_count);
              probe->last_update_cmd.store(cmd.reg_value());
              probe->update_writes.fetch_add(1);
            }
            probe->busy_reads_remaining.store(cmd.CMDACT() ? cmdact_busy_reads : 0);
          });
          depcmd.SetReadCallback([ep_num, probe]() -> uint32_t {
            if (probe->update_writes.load() > 0) {
              probe->depcmd_reads_after_update.fetch_add(1);
            }
            if (probe->busy_reads_remaining.load() > 0) {
              probe->busy_reads_remaining.fetch_sub(1);
              return DEPCMD::Get(ep_num).FromValue(0).set_CMDACT(1).reg_value();
            }
            return 0;
          });
          for (uint32_t addr : {DEPCMDPAR0::Get(ep_num).addr(), DEPCMDPAR1::Get(ep_num).addr(),
                                DEPCMDPAR2::Get(ep_num).addr()}) {
            env.reg_region()[addr].SetWriteCallback(
                [probe](uint64_t) { probe->depcmdpar_writes.fetch_add(1); });
          }
        });
    return fit::defer([this, ep_num]() {
      dut_.RunInEnvironmentTypeContext([ep_num](Environment& env) {
        for (uint32_t addr : {DEPCMD::Get(ep_num).addr(), DEPCMDPAR0::Get(ep_num).addr(),
                              DEPCMDPAR1::Get(ep_num).addr(), DEPCMDPAR2::Get(ep_num).addr()}) {
          env.reg_region()[addr].SetWriteCallback([](uint64_t) {});
          env.reg_region()[addr].SetReadCallback([]() -> uint32_t { return 0; });
        }
      });
    });
  }

  async::Loop client_loop_{&kAsyncLoopConfigNeverAttachToThread};
  fidl::WireSyncClient<fdci::UsbDci> dci_;

  struct CompletionResult {
    zx_status_t status;
    uint64_t transfer_size;
    uint64_t offset = 0;
  };

  class EventHandler : public fidl::AsyncEventHandler<fendpoint::Endpoint> {
   public:
    void OnCompletion(fidl::Event<fendpoint::Endpoint::OnCompletion>& event) override {
      std::lock_guard<std::mutex> lock(mutex_);
      for (const auto& completion : event.completion()) {
        uint64_t offset = 0;
        if (completion.request().has_value() && completion.request()->data().has_value() &&
            !completion.request()->data()->empty()) {
          offset = (*completion.request()->data())[0].offset().value_or(0);
        }
        completions_.push_back(CompletionResult{
            .status = completion.status().value_or(ZX_ERR_INTERNAL),
            .transfer_size = completion.transfer_size().value_or(0),
            .offset = offset,
        });
      }
      completion_cond_.notify_all();
    }

    std::vector<CompletionResult> WaitForCompletions(size_t count) {
      std::unique_lock<std::mutex> lock(mutex_);
      // Safety watchdog timeout: Under normal test execution, completions arrive
      // near-instantaneously via dispatcher events. 5 seconds provides protection against hanging
      // tests.
      bool success = completion_cond_.wait_for(lock, std::chrono::seconds(5),
                                               [&]() { return completions_.size() >= count; });
      if (!success) {
        ADD_FAILURE() << "WaitForCompletions timed out waiting for " << count << " completions";
        return {};
      }

      size_t take = std::min(count, completions_.size());
      std::vector<CompletionResult> res(std::make_move_iterator(completions_.begin()),
                                        std::make_move_iterator(completions_.begin() + take));
      completions_.erase(completions_.begin(), completions_.begin() + take);
      return res;
    }

    size_t completion_count() {
      std::lock_guard<std::mutex> lock(mutex_);
      return completions_.size();
    }

    void on_fidl_error(fidl::UnbindInfo error) override {
      std::lock_guard<std::mutex> lock(mutex_);
      fidl_error_status_ = error.status();
      completion_cond_.notify_all();
    }

    zx_status_t WaitForFidlError() {
      std::unique_lock<std::mutex> lock(mutex_);
      completion_cond_.wait(lock, [&] { return fidl_error_status_.has_value(); });
      return *fidl_error_status_;
    }

   private:
    std::mutex mutex_;
    std::condition_variable completion_cond_;
    std::vector<CompletionResult> completions_;
    std::optional<zx_status_t> fidl_error_status_;
  };

  void SetEnableEnqueueManyTrbs(bool enable) {
    dut_.RunInDriverContext([&](Dwc3& drv) { drv.SetEnableEnqueueManyTrbs(enable); });
  }

  EventHandler event_handler_;
  fidl::SharedClient<fendpoint::Endpoint> ep_client_;
};

using Dwc3EndpointsTestBase = Dwc3EndpointsTestFixture<TestFixture<true>>;

TEST_F(Dwc3EndpointsTestBase, UserEndpointGetInfoReportsBulkScatterGatherBeforeConfigure) {
  auto dci_service = dut_.Connect<fdci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok()) << dci_service.status_string();
  fidl::WireSyncClient<fdci::UsbDci> dci(std::move(*dci_service));

  for (uint8_t ep_address : {uint8_t{0x02}, uint8_t{0x81}}) {
    zx::result endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
    ASSERT_OK(endpoints);
    fidl::WireResult conn_res = dci->ConnectToEndpoint(ep_address, std::move(endpoints->server));
    ASSERT_OK(conn_res.status());
    ASSERT_TRUE(conn_res.value().is_ok()) << zx_status_get_string(conn_res.value().error_value());

    fidl::WireSyncClient<fendpoint::Endpoint> ep_client(std::move(endpoints->client));
    fidl::WireResult info_res = ep_client->GetInfo();
    ASSERT_OK(info_res.status());
    ASSERT_TRUE(info_res->is_ok());
    ASSERT_EQ(info_res->value()->info.Which(), fendpoint::wire::EndpointInfo::Tag::kBulk);
    ASSERT_TRUE(info_res->value()->info.bulk().has_supports_scatter_gather());
    EXPECT_TRUE(info_res->value()->info.bulk().supports_scatter_gather());
  }
}

// Parameterized fixture over whether enqueueing multiple TRBs is enabled.
class Dwc3EndpointsTest : public Dwc3EndpointsTestBase, public ::testing::WithParamInterface<bool> {
 public:
  void SetUp() override {
    Dwc3EndpointsTestBase::SetUp();
    SetEnableEnqueueManyTrbs(GetParam());
  }
};

TEST_P(Dwc3EndpointsTest, InterruptEndpointQueueAndComplete) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  // Interrupt endpoints are always using a single-transfer setup.
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);
  RegisterVmo(1, 4096);

  // Initially transfer state is kIdle.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_FALSE(uep.ep.got_not_ready);
  });

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.got_not_ready);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
  });

  // Client queues a request.
  QueueRequest(1, 0, 64, fdescriptor::EndpointType::kInterrupt);
  WaitForState(ep_num, TransferState::kStartingSingle);

  // Trigger started event to initialize rsrc_id and transition to active.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveSingle);

  // Check state transitions to kActiveSingle.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 1u);
  });

  // Host sends Transfer Complete event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);

  // State should be back to kIdle.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
  });

  // Verify completion is received.
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 64UL);
}

TEST_P(Dwc3EndpointsTest, BulkEndpointQueueAndComplete) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });

  // Queue first request.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  auto expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 1u);
  });

  // Queue second request.
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, expected_starting_state);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 1u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
  });

  // Trigger started event for first request to initialize rsrc_id.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  auto expected_first_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_first_state);

  if (enqueue_many) {
    // If enqueue_many is enabled, starting the transfer automatically queues the next queued
    // requests.
    WaitForActiveCount(ep_num, 2u);

    dut_.RunInDriverContext([&](Dwc3& drv) {
      auto& uep = GetUserEndpoint(drv, ep_num);
      EXPECT_EQ(uep.ep.rsrc_id, kResourceId);
      EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
      EXPECT_EQ(uep.server->queued_reqs.size(), 0u);
    });

    // Complete request 1.
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
    WaitForActiveCount(ep_num, 1u);

    dut_.RunInDriverContext([&](Dwc3& drv) {
      auto& uep = GetUserEndpoint(drv, ep_num);
      EXPECT_EQ(uep.ep.transfer_state, TransferState::kActiveOngoing);
      EXPECT_EQ(uep.fifo.GetActiveCount(), 1u);
    });

    // Complete request 2.
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
    WaitForActiveCount(ep_num, 0u);
  } else {
    // Complete request 1. This transitions state to kIdle, and UserEpQueueNext kicks in to start
    // request 2.
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });
    WaitForState(ep_num, TransferState::kStartingSingle);

    dut_.RunInDriverContext([&](Dwc3& drv) {
      auto& uep = GetUserEndpoint(drv, ep_num);
      EXPECT_EQ(uep.fifo.GetActiveCount(), 1u);
      EXPECT_EQ(uep.server->queued_reqs.size(), 0u);
      EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    });

    // Trigger started event for second request to initialize rsrc_id.
    dut_.RunInDriverContext(
        [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 1); });
    WaitForState(ep_num, TransferState::kActiveSingle);

    // Complete request 2.
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });
    WaitForState(ep_num, TransferState::kIdle);
  }

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    auto expected_final_state = enqueue_many ? TransferState::kActiveOngoing : TransferState::kIdle;
    EXPECT_EQ(uep.ep.transfer_state, expected_final_state);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_EQ(uep.server->active_reqs.size(), 0u);
  });

  // Verify completions.
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 512UL);
  EXPECT_OK(completions[1].status);
  EXPECT_EQ(completions[1].transfer_size, 512UL);
}

TEST_P(Dwc3EndpointsTest, CancelAllRequests) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue two requests.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  auto expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);

  // Trigger started event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  auto expected_state = enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 2u);
  }

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, expected_state);
    if (enqueue_many) {
      EXPECT_EQ(uep.server->active_reqs.size(), 2u);
      EXPECT_EQ(uep.server->queued_reqs.size(), 0u);
    } else {
      EXPECT_EQ(uep.server->active_reqs.size(), 1u);
      EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
    }
  });

  // Cancel all requests via client asynchronously.
  auto cancel_result =
      std::make_shared<std::optional<fidl::Result<fendpoint::Endpoint::CancelAll>>>();
  auto cancel_completed = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_result, cancel_completed](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        *cancel_result = std::move(res);
        cancel_completed->Signal();
      });

  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_FALSE(cancel_completed->signaled());

  // The state should be kCanceling, and active_reqs should not be empty yet.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.server->active_reqs.size(), enqueue_many ? 2u : 1u);
  });

  // Hardware emits Command Complete (End Transfer) to acknowledge End Transfer.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);

  dut_.runtime().RunUntil([&]() { return cancel_completed->signaled(); });
  ASSERT_TRUE(cancel_completed->signaled());
  ASSERT_TRUE(cancel_result->has_value());
  ASSERT_TRUE((*cancel_result)->is_ok());

  // Now, active_reqs should be empty.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.server->active_reqs.size(), 0u);
  });

  // Verify completions returned with cancellation error.
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_CANCELED);
  EXPECT_EQ(completions[1].status, ZX_ERR_CANCELED);
}

TEST_P(Dwc3EndpointsTest, CancelAllRequestsOnControllerStop) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue two requests.
  QueueRequests(2, 1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, enqueue_many ? 2 : 1);

  auto expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);

  // Trigger started event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  auto expected_state = enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 2u);
  }

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, expected_state);
    if (enqueue_many) {
      EXPECT_EQ(uep.server->active_reqs.size(), 2u);
      EXPECT_EQ(uep.server->queued_reqs.size(), 0u);
    } else {
      EXPECT_EQ(uep.server->active_reqs.size(), 1u);
      EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
    }
  });

  // Issue CancelAll while active so that the FIDL completer is queued in cancel_completers.
  auto cancel_result =
      std::make_shared<std::optional<fidl::Result<fendpoint::Endpoint::CancelAll>>>();
  auto cancel_completed = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_result, cancel_completed](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        *cancel_result = std::move(res);
        cancel_completed->Signal();
      });
  WaitForState(ep_num, TransferState::kCanceling);

  // Stop controller before hardware EndTransfer completes; software fallback must drain requests
  // and reply ZX_OK to pending CancelAll completers.
  fidl::WireResult res = dci_->StopController();
  ASSERT_OK(res.status());
  WaitForState(ep_num, TransferState::kIdle);

  dut_.runtime().RunUntil([&]() { return cancel_completed->signaled(); });
  ASSERT_TRUE(cancel_completed->signaled());
  ASSERT_TRUE(cancel_result->has_value());
  ASSERT_TRUE((*cancel_result)->is_ok());

  // Now, active_reqs and queued_reqs should be empty.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.server->active_reqs.size(), 0u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 0u);
  });

  // Verify completions returned with cancellation error.
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2UL);
  if (enqueue_many) {
    EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(completions[1].status, ZX_ERR_IO_NOT_PRESENT);
  } else {
    EXPECT_EQ(completions[0].status, ZX_ERR_CANCELED);
    EXPECT_EQ(completions[1].status, ZX_ERR_IO_NOT_PRESENT);
  }
}

TEST_P(Dwc3EndpointsTest, CancelAllRequestsWhenControllerStopped) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  // Stop controller.
  fidl::WireResult res = dci_->StopController();
  ASSERT_OK(res.status());
  WaitForState(ep_num, TransferState::kIdle);

  // Cancel all requests via client. It should reply immediately because controller is stopped.
  auto cancel_result =
      std::make_shared<std::optional<fidl::Result<fendpoint::Endpoint::CancelAll>>>();
  auto cancel_completed = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_result, cancel_completed](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        *cancel_result = std::move(res);
        cancel_completed->Signal();
      });

  dut_.runtime().RunUntil([&]() { return cancel_completed->signaled(); });
  ASSERT_TRUE(cancel_completed->signaled());
  ASSERT_TRUE(cancel_result->has_value());
  ASSERT_TRUE((*cancel_result)->is_ok());
}

TEST_P(Dwc3EndpointsTest, CancelAllRequestsWhenPowerOff) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue two requests.
  QueueRequests(2, 1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, enqueue_many ? 2 : 1);

  auto expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);

  // Trigger started event so requests become active.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  auto expected_state = enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  // Simulate hardware power off (with a pre-existing pending_cancel_reason from an interrupted
  // cancel) and verify that CancelAll resets pending_cancel_reason alongside the queues and FIFO.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    uep.server->pending_cancel_reason = ZX_ERR_IO_NOT_PRESENT;
    Dwc3TestHelper::SetPowerOn(drv, false);
  });

  // Cancel all requests via client. It should reply immediately because power is off.
  auto cancel_result =
      std::make_shared<std::optional<fidl::Result<fendpoint::Endpoint::CancelAll>>>();
  auto cancel_completed = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_result, cancel_completed](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        *cancel_result = std::move(res);
        cancel_completed->Signal();
      });

  dut_.runtime().RunUntil([&]() { return cancel_completed->signaled(); });
  ASSERT_TRUE(cancel_completed->signaled());
  ASSERT_TRUE(cancel_result->has_value());
  ASSERT_TRUE((*cancel_result)->is_ok());

  WaitForState(ep_num, TransferState::kIdle);

  // Now, active_reqs, queued_reqs, and pending_cancel_reason should be empty, and FIFO cleared.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.server->active_reqs.size(), 0u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 0u);
    EXPECT_FALSE(uep.server->pending_cancel_reason.has_value());
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
  });

  // Verify completions returned with cancellation error.
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2u);
  EXPECT_EQ(completions[0].status, ZX_ERR_CANCELED);
  EXPECT_EQ(completions[1].status, ZX_ERR_CANCELED);
}

TEST_P(Dwc3EndpointsTest, CancelAllRequestsWhenIdle) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  // Endpoint is idle (no requests queued).
  // Cancel all requests via client. It should reply immediately because endpoint is idle.
  auto cancel_result =
      std::make_shared<std::optional<fidl::Result<fendpoint::Endpoint::CancelAll>>>();
  auto cancel_completed = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_result, cancel_completed](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        *cancel_result = std::move(res);
        cancel_completed->Signal();
      });

  dut_.runtime().RunUntil([&]() { return cancel_completed->signaled(); });
  ASSERT_TRUE(cancel_completed->signaled());
  ASSERT_TRUE(cancel_result->has_value());
  ASSERT_TRUE((*cancel_result)->is_ok());
}

TEST_P(Dwc3EndpointsTest, InputEndpointZlpComplete) {
  TriggerConnection();

  // 0x82 is an INPUT (IN) endpoint.
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  // Configure endpoint as Bulk IN with max packet size 512.
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a request with short_bit = true, size = 512 (multiple of max packet
  // size).
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk, /*short_bit=*/true);

  // Wait for the endpoint state to become starting.
  bool enqueue_many = GetParam();
  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);

  // Verify that two TRBs were written in the FIFO.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
    const auto& trbs = uep.fifo.Read(2);

    AssertZlpChainedControlBits(trbs, enqueue_many);
  });

  // Trigger started event to initialize rsrc_id.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  // Complete the chained 2-TRB transfer (data TRB + ZLP TRB) in a single event.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  // Wait for the endpoint transfer to complete.
  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_TRUE(uep.server->active_reqs.empty());
  });

  // Verify that the completion is received.
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 512UL);
}

TEST_F(Dwc3EndpointsTestBase, RingBufferWraparoundZlp) {
  SetEnableEnqueueManyTrbs(true);
  TriggerConnection();

  const uint8_t ep_address = 0x82;  // IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Enqueue initial test request to trigger start_transfer (so it resets FIFO)
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk, false);
  WaitForState(ep_num, TransferState::kStartingOngoing);

  // Trigger started event to initialize rsrc_id and enter kActiveOngoing
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveOngoing);

  // Complete the initial test request
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  dut_.runtime().RunUntilIdle();

  // Now manually advance write and read pointers to `last_ - 1`
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    // Advance the write pointer so it sits on the very last usable entry before the Link TRB
    // (index last_ - 1). This forces 2-TRB queries to wrap across the boundary.
    // TotalSlots() returns capacity minus Link TRB.
    // Thus TotalSlots() evaluates to 255. The Link TRB operates at index 255.
    // Therefore index 254 (TotalSlots() - 1) is strictly the last usable entry before the wrap.
    ASSERT_LT(uep.fifo.WriteOffset(), uep.fifo.TotalSlots());
    size_t advance_count = uep.fifo.TotalSlots() - 1 - uep.fifo.WriteOffset();
    Dwc3TestHelper::AdvanceFifo(uep.fifo, advance_count);
    ASSERT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_EQ(uep.fifo.WriteOffset(), uep.fifo.TotalSlots() - 1)
        << "Failed to advance write pointer to the wraparound boundary";
    EXPECT_EQ(uep.fifo.ReadOffset(), uep.fifo.TotalSlots() - 1)
        << "Failed to advance read pointer to the wraparound boundary";
  });

  // Enqueue the primary request that requires two TRBs and will trigger a ring buffer wraparound.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk, true);
  WaitForActiveCount(ep_num, 1);

  const dwc3_trb_t* initial_read = nullptr;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
    const auto& trbs = uep.fifo.Read(2);

    // Note: RingBufferWraparoundZlp is only ever executed with enqueue_many == true
    AssertZlpChainedControlBits(trbs, true);
    initial_read = uep.fifo.current_read();

    // A single event retires both chained TRBs (data at slot 254 and ZLP at slot 0) across the
    // Link TRB at slot 255.
    TriggerEpTransferInProgress(drv, ep_num);
    const auto* wrapped_read = uep.fifo.current_read();

    // Distance should not be linear, proving it wrapped past slot 0 to slot 1.
    EXPECT_LT(wrapped_read, initial_read);
    EXPECT_EQ(uep.fifo.ReadOffset(), 1u);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
  });
  WaitForActiveCount(ep_num, 0u);
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 512UL);
}

TEST_P(Dwc3EndpointsTest, InputEndpointMultiPacketZlpComplete) {
  TriggerConnection();

  const uint8_t ep_address = 0x82;  // IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  // Configure endpoint as Bulk IN with max packet size 512.
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 8192);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a multi-packet request (4096 bytes = 8 x 512-byte max packets) with short_bit = true.
  QueueRequest(1, 0, 4096, fdescriptor::EndpointType::kBulk, /*short_bit=*/true);

  bool enqueue_many = GetParam();
  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);

  // Verify that two TRBs were written: 1 multi-packet Data TRB (4096 bytes) + 1 ZLP TRB.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
    const auto& trbs = uep.fifo.Read(2);

    EXPECT_EQ(TRB_BUFSIZ(trbs[0].status), 4096UL);
    EXPECT_EQ(TRB_BUFSIZ(trbs[1].status), 0UL);
    AssertZlpChainedControlBits(trbs, enqueue_many);
  });

  // Trigger started event to initialize rsrc_id.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  // Complete both chained TRBs (data + ZLP) in a single event.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_TRUE(uep.server->active_reqs.empty());
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 4096UL);
}

TEST_F(Dwc3EndpointsTestBase, OutEndpointRingBufferWraparound) {
  SetEnableEnqueueManyTrbs(true);
  TriggerConnection();

  const uint8_t ep_address = 0x02;  // OUT endpoint 2
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Enqueue initial test request to trigger start_transfer (resets FIFO)
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk, false);
  WaitForState(ep_num, TransferState::kStartingOngoing);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveOngoing);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  dut_.runtime().RunUntilIdle();

  // Manually advance write and read pointers to `last_ - 1` (index 254)
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_LT(uep.fifo.WriteOffset(), uep.fifo.TotalSlots());
    size_t advance_count = uep.fifo.TotalSlots() - 1 - uep.fifo.WriteOffset();
    Dwc3TestHelper::AdvanceFifo(uep.fifo, advance_count);
    ASSERT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_EQ(uep.fifo.WriteOffset(), uep.fifo.TotalSlots() - 1);
    EXPECT_EQ(uep.fifo.ReadOffset(), uep.fifo.TotalSlots() - 1);
  });

  // Enqueue OUT request sitting on wraparound boundary.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  QueueRequest(1, 512, 1024, fdescriptor::EndpointType::kBulk, false);
  WaitForActiveCount(ep_num, 1);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 1u);

    const auto* initial_read = uep.fifo.current_read();
    TriggerEpTransferInProgress(drv, ep_num);
    const auto* wrapped_read = uep.fifo.current_read();

    // Verify wraparound across slot 255 Link TRB back to index 0
    EXPECT_LT(wrapped_read, initial_read);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
  });
  WaitForActiveCount(ep_num, 0u);
}

TEST_F(Dwc3EndpointsTestBase, EndpointStallAndClear) {
  TriggerConnection(/*start_controller=*/true, fdescriptor::UsbSpeed::kSuper);

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::SetSupportsClearPendIn(drv, true);
    Dwc3TestHelper::SetConnectionSpeed(drv, fdescriptor::UsbSpeed::kSuper);
  });

  auto last_depcmd = std::make_shared<std::atomic<uint32_t>>(0);
  auto write_called = std::make_shared<std::atomic<bool>>(false);
  auto cleanup_callbacks = DeferClearDepcmdCallbacks(ep_num);

  dut_.RunInEnvironmentTypeContext([ep_num, last_depcmd, write_called](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    depcmd.SetReadCallback([]() -> uint32_t { return 0; });
    depcmd.SetWriteCallback([last_depcmd, write_called](uint64_t val_raw) {
      uint32_t val = static_cast<uint32_t>(val_raw);
      last_depcmd->store(val);
      write_called->store(true);
    });
  });

  // Clearing stall when the endpoint is not stalled still issues DEPCSTALL to reset the hardware
  // data toggle / sequence number (USB 2.0 §9.4.5).
  fidl::WireResult clear_unstalled_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(clear_unstalled_res.status());
  ASSERT_TRUE(clear_unstalled_res.value().is_ok());
  EXPECT_TRUE(write_called->load());
  const auto clear_unstalled_cmd = DEPCMD::Get(ep_num).FromValue(last_depcmd->load());
  EXPECT_EQ(clear_unstalled_cmd.CMDTYP(), DEPCMD::DEPCSTALL);
  EXPECT_EQ(clear_unstalled_cmd.CMDIOC(), 0u);
  EXPECT_EQ(clear_unstalled_cmd.CLEARPENDIN(), 1u);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { EXPECT_FALSE(GetUserEndpoint(drv, ep_num).ep.stalled); });

  write_called->store(false);
  last_depcmd->store(0);
  fidl::WireResult stall_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_res.status());
  ASSERT_TRUE(stall_res.value().is_ok());

  EXPECT_TRUE(write_called->load());
  const auto set_stall_cmd = DEPCMD::Get(ep_num).FromValue(last_depcmd->load());
  EXPECT_EQ(set_stall_cmd.CMDTYP(), DEPCMD::DEPSSTALL);
  EXPECT_EQ(set_stall_cmd.CMDIOC(), 0u);
  dut_.RunInDriverContext([&](Dwc3& drv) { EXPECT_TRUE(GetUserEndpoint(drv, ep_num).ep.stalled); });

  // Setting stall when already stalled is a no-op (no duplicate DEPSSTALL).
  write_called->store(false);
  last_depcmd->store(0);
  fidl::WireResult stall_again_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_again_res.status());
  ASSERT_TRUE(stall_again_res.value().is_ok());
  EXPECT_FALSE(write_called->load());
  dut_.RunInDriverContext([&](Dwc3& drv) { EXPECT_TRUE(GetUserEndpoint(drv, ep_num).ep.stalled); });

  write_called->store(false);
  last_depcmd->store(0);
  fidl::WireResult clear_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(clear_res.status());
  ASSERT_TRUE(clear_res.value().is_ok());

  EXPECT_TRUE(write_called->load());
  const auto clear_stall_cmd = DEPCMD::Get(ep_num).FromValue(last_depcmd->load());
  EXPECT_EQ(clear_stall_cmd.CMDTYP(), DEPCMD::DEPCSTALL);
  EXPECT_EQ(clear_stall_cmd.CMDIOC(), 0u);
  EXPECT_EQ(clear_stall_cmd.CLEARPENDIN(), 1u);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { EXPECT_FALSE(GetUserEndpoint(drv, ep_num).ep.stalled); });
}

TEST_F(Dwc3EndpointsTestBase, EndpointConfiguration) {
  auto depcfg_called = std::make_shared<std::atomic<bool>>(false);
  auto depxfercfg_called = std::make_shared<std::atomic<bool>>(false);
  auto dalepena_called = std::make_shared<std::atomic<bool>>(false);

  SetUpAndPowerOnEndpoints();

  auto cleanup_depcmd = DeferClearDepcmdCallbacks(2);
  auto cleanup_dalepena = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    uep->ep.type = fdescriptor::EndpointType::kBulk;
    uep->ep.max_packet_size = 512;
  });

  dut_.RunInEnvironmentTypeContext(
      [depcfg_called, depxfercfg_called, dalepena_called](Environment& env) {
        auto& depcmd = env.reg_region()[DEPCMD::Get(2).addr()];
        depcmd.SetWriteCallback([depcfg_called, depxfercfg_called](uint64_t val_raw) {
          uint32_t val = static_cast<uint32_t>(val_raw);
          auto cmd = DEPCMD::Get(2).FromValue(val);
          if (cmd.CMDTYP() == DEPCMD::DEPCFG) {
            depcfg_called->store(true);
          } else if (cmd.CMDTYP() == DEPCMD::DEPXFERCFG) {
            depxfercfg_called->store(true);
          }
        });

        auto& dalepena = env.reg_region()[DALEPENA::Get().addr()];
        dalepena.SetWriteCallback(
            [dalepena_called](uint64_t val_raw) { dalepena_called->store(true); });
      });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    Dwc3TestHelper::EpSetConfig(drv, uep->ep, true);
  });

  EXPECT_TRUE(depcfg_called->load());
  EXPECT_TRUE(depxfercfg_called->load());
  EXPECT_TRUE(dalepena_called->load());
}

TEST_F(Dwc3EndpointsTestBase, EndpointReset) {
  auto dalepena_called = std::make_shared<std::atomic<bool>>(false);
  auto dalepena_val = std::make_shared<std::atomic<uint32_t>>(0);

  SetUpAndPowerOnEndpoints();

  auto cleanup_callbacks = fit::defer([&]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    uep->ep.type = fdescriptor::EndpointType::kBulk;
    uep->ep.max_packet_size = 512;

    // Enable it first
    Dwc3TestHelper::EpSetConfig(drv, uep->ep, true);

    // Set some flags
    Dwc3TestHelper::SetGotNotReady(drv, 2, true);
    Dwc3TestHelper::SetEpRsrcId(drv, 2, 5);
    Dwc3TestHelper::SetEpTransferState(drv, 2, Dwc3TestHelper::TransferState::kActiveSingle);
  });

  dut_.RunInEnvironmentTypeContext([dalepena_called, dalepena_val](Environment& env) {
    auto& dalepena = env.reg_region()[DALEPENA::Get().addr()];
    dalepena.SetWriteCallback([dalepena_called, dalepena_val](uint64_t val_raw) {
      dalepena_called->store(true);
      dalepena_val->store(static_cast<uint32_t>(val_raw));
    });
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    Dwc3TestHelper::EpReset(drv, uep->ep);

    // Verify flags are reset
    EXPECT_FALSE(Dwc3TestHelper::GetGotNotReady(drv, 2));
  });

  EXPECT_TRUE(dalepena_called->load());
  EXPECT_EQ(dalepena_val->load() & (1 << 2), 0u);
}

struct EndpointTransferSweepParams {
  uint8_t ep_addr;
  fdescriptor::EndpointType ep_type;
  uint32_t max_packet_size;
};

class Dwc3EndpointTransferSweepTest
    : public TestFixture<true>,
      public testing::WithParamInterface<EndpointTransferSweepParams> {};

TEST_P(Dwc3EndpointTransferSweepTest, DisconnectDuringActiveTransfer) {
  auto params = GetParam();
  uint8_t ep_addr = params.ep_addr;
  fdescriptor::EndpointType ep_type = params.ep_type;
  uint32_t max_packet_size = params.max_packet_size;

  SetUpAndPowerOnEndpoints();

  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  ASSERT_TRUE(endpoints.is_ok());

  bool completed = false;
  zx_status_t completion_status = ZX_OK;
  TestEndpointEventHandler event_handler(completed, completion_status);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, ep_addr);
    ASSERT_NE(uep, nullptr);
    uep->ep.type = ep_type;
    uep->ep.max_packet_size = static_cast<uint16_t>(max_packet_size);
    uep->ep.enabled = true;
    uep->ep.got_not_ready = true;
    ASSERT_TRUE(Dwc3TestHelper::InitFifo(drv, ep_addr).is_ok());

    auto* dispatcher = Dwc3TestHelper::GetDispatcher(drv);
    uep->server->Connect(dispatcher, std::move(endpoints->server));
  });

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> sync_client{
      std::move(endpoints->client)};

  auto requests = CreateVmoBuffer(sync_client, max_packet_size, max_packet_size);
  QueueRequestsAndWaitForStartTransfer(ep_addr, sync_client, std::move(requests));

  // Safe Barrier Fulfillment: Simulate missing hardware interrupt to release deferred command!
  dut_.RunInDriverContext([&](Dwc3& drv) {
    constexpr uint8_t kMockRsrcId = 5;
    Dwc3TestHelper::HandleEpTransferStartedEvent(drv, ep_addr, kMockRsrcId);
  });

  WaitForPhy();

  // Trigger disconnect
  this->dsts_val_.store(DSTS::Get()
                            .FromValue(this->dsts_val_.load())
                            .set_USBLNKST(DSTS::USBLNKST_DISCONNECTED)
                            .reg_value());
  dut_.RunInEnvironmentTypeContext([&](Environment& env) { env.usb_phy().TriggerDisconnect(); });

  // Simulate the hardware core posting the aborted interrupt event!
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { Dwc3TestHelper::HandleEpTransferCompleteEvent(drv, ep_addr); });

  // Wait for request completion
  ASSERT_TRUE(sync_client.HandleOneEvent(event_handler).ok());
  EXPECT_TRUE(completed);
  EXPECT_TRUE(completion_status == ZX_ERR_IO_NOT_PRESENT || completion_status == ZX_ERR_CANCELED)
      << "Unexpected completion status: " << zx_status_get_string(completion_status);

  sync_client = {};
}

TEST_P(Dwc3EndpointTransferSweepTest, StallDuringActiveTransfer) {
  auto params = GetParam();
  uint8_t ep_addr = params.ep_addr;
  fdescriptor::EndpointType ep_type = params.ep_type;
  uint32_t max_packet_size = params.max_packet_size;

  SetUpAndPowerOnEndpoints();

  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  ASSERT_TRUE(endpoints.is_ok());

  bool completed = false;
  zx_status_t completion_status = ZX_OK;
  TestEndpointEventHandler event_handler(completed, completion_status);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, ep_addr);
    ASSERT_NE(uep, nullptr);
    uep->ep.type = ep_type;
    uep->ep.max_packet_size = static_cast<uint16_t>(max_packet_size);
    uep->ep.enabled = true;
    uep->ep.got_not_ready = true;
    ASSERT_TRUE(Dwc3TestHelper::InitFifo(drv, ep_addr).is_ok());

    auto* dispatcher = Dwc3TestHelper::GetDispatcher(drv);
    uep->server->Connect(dispatcher, std::move(endpoints->server));
  });

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> sync_client{
      std::move(endpoints->client)};

  auto requests = CreateVmoBuffer(sync_client, max_packet_size, max_packet_size);
  QueueRequestsAndWaitForStartTransfer(ep_addr, sync_client, std::move(requests));

  // Stall endpoint
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, ep_addr);
    Dwc3TestHelper::EpSetStall(drv, uep->ep, true);
  });

  // Verify request is not completed
  EXPECT_FALSE(completed);

  // Clear stall
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, ep_addr);
    Dwc3TestHelper::EpSetStall(drv, uep->ep, false);
  });

  // Verify request is still not completed
  EXPECT_FALSE(completed);

  // Simulate completion event
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, ep_addr);
    dwc3_trb_t* trb = uep->fifo.current_read();
    trb->control &= ~TRB_HWO;
    Dwc3TestHelper::HandleEpTransferCompleteEvent(drv, ep_addr);
  });

  // Wait for request completion
  ASSERT_TRUE(sync_client.HandleOneEvent(event_handler).ok());
  EXPECT_TRUE(completed);
  EXPECT_OK(completion_status);

  sync_client = {};
}

TEST_P(Dwc3EndpointTransferSweepTest, CancelAllDuringActiveTransfer) {
  auto params = GetParam();
  uint8_t ep_addr = params.ep_addr;
  fdescriptor::EndpointType ep_type = params.ep_type;
  uint32_t max_packet_size = params.max_packet_size;

  SetUpAndPowerOnEndpoints();

  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  ASSERT_TRUE(endpoints.is_ok());

  bool completed = false;
  zx_status_t completion_status = ZX_OK;
  TestEndpointEventHandler event_handler(completed, completion_status);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, ep_addr);
    ASSERT_NE(uep, nullptr);
    uep->ep.type = ep_type;
    uep->ep.max_packet_size = static_cast<uint16_t>(max_packet_size);
    uep->ep.enabled = true;
    uep->ep.got_not_ready = true;
    ASSERT_TRUE(Dwc3TestHelper::InitFifo(drv, ep_addr).is_ok());

    auto* dispatcher = Dwc3TestHelper::GetDispatcher(drv);
    uep->server->Connect(dispatcher, std::move(endpoints->server));
  });

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> sync_client{
      std::move(endpoints->client)};

  auto requests = CreateVmoBuffer(sync_client, max_packet_size, max_packet_size);
  QueueRequestsAndWaitForStartTransfer(ep_addr, sync_client, std::move(requests));

  // Deliver the started event to make the endpoint active with resource ID.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    constexpr uint8_t kMockRsrcId = 5;
    Dwc3TestHelper::HandleEpTransferStartedEvent(drv, ep_addr, kMockRsrcId);
  });

  // Call CancelAll via FIDL to cancel requests during an active transfer.
  auto cancel_result = sync_client->CancelAll();
  ASSERT_TRUE(cancel_result.is_ok())
      << "CancelAll failed: " << cancel_result.error_value().FormatDescription();

  // Wait for request completion (EpServer::CancelAll completes cancelled requests with
  // ZX_ERR_CANCELED).
  ASSERT_TRUE(sync_client.HandleOneEvent(event_handler).ok());
  EXPECT_TRUE(completed);
  EXPECT_EQ(completion_status, ZX_ERR_CANCELED);

  sync_client = {};
}

TEST_P(Dwc3EndpointTransferSweepTest, DisableDuringActiveTransfer) {
  auto params = GetParam();
  uint8_t ep_addr = params.ep_addr;
  fdescriptor::EndpointType ep_type = params.ep_type;
  uint32_t max_packet_size = params.max_packet_size;

  SetUpAndPowerOnEndpoints();

  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  ASSERT_TRUE(endpoints.is_ok());

  bool completed = false;
  zx_status_t completion_status = ZX_OK;
  TestEndpointEventHandler event_handler(completed, completion_status);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, ep_addr);
    ASSERT_NE(uep, nullptr);
    uep->ep.type = ep_type;
    uep->ep.max_packet_size = static_cast<uint16_t>(max_packet_size);
    uep->ep.enabled = true;
    uep->ep.got_not_ready = true;
    ASSERT_TRUE(Dwc3TestHelper::InitFifo(drv, ep_addr).is_ok());

    auto* dispatcher = Dwc3TestHelper::GetDispatcher(drv);
    uep->server->Connect(dispatcher, std::move(endpoints->server));
  });

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> sync_client{
      std::move(endpoints->client)};

  auto requests = CreateVmoBuffer(sync_client, max_packet_size, max_packet_size);
  QueueRequestsAndWaitForStartTransfer(ep_addr, sync_client, std::move(requests));

  // Deliver the started event to make the endpoint active with resource ID.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    constexpr uint8_t kMockRsrcId = 5;
    Dwc3TestHelper::HandleEpTransferStartedEvent(drv, ep_addr, kMockRsrcId);
  });

  // Verify DEPENDXFER was NOT sent
  auto dependxfer_sent = std::make_shared<std::atomic<bool>>(false);
  auto cleanup_callbacks = DeferClearDepcmdCallbacks(ep_addr);
  dut_.RunInEnvironmentTypeContext([dependxfer_sent, ep_addr](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(ep_addr).addr()];
    depcmd.SetWriteCallback([dependxfer_sent, ep_addr](uint64_t val_raw) {
      uint32_t val = static_cast<uint32_t>(val_raw);
      if (DEPCMD::Get(ep_addr).FromValue(val).CMDTYP() == DEPCMD::DEPENDXFER) {
        dependxfer_sent->store(true);
      }
    });
  });

  // Call DisableEndpoint (via UserEpReset in test helper)
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, ep_addr);
    Dwc3TestHelper::UserEpReset(drv, *uep);
  });

  // Verify DEPENDXFER was NOT sent
  EXPECT_FALSE(dependxfer_sent->load());

  // Explicitly dispatch the asynchronous request completion event from the sync client.
  // EpServer::CancelAll completes cancelled requests with ZX_ERR_IO_NOT_PRESENT upon disable.
  ASSERT_TRUE(sync_client.HandleOneEvent(event_handler).ok());
  EXPECT_TRUE(completed);
  EXPECT_EQ(completion_status, ZX_ERR_IO_NOT_PRESENT);

  sync_client = {};
}

INSTANTIATE_TEST_SUITE_P(
    Dwc3EndpointTransferSweep, Dwc3EndpointTransferSweepTest,
    testing::Values(EndpointTransferSweepParams{.ep_addr = 2,
                                                .ep_type = fdescriptor::EndpointType::kBulk,
                                                .max_packet_size = 512},  // Bulk OUT
                    EndpointTransferSweepParams{.ep_addr = 3,
                                                .ep_type = fdescriptor::EndpointType::kBulk,
                                                .max_packet_size = 512},  // Bulk IN
                    EndpointTransferSweepParams{.ep_addr = 2,
                                                .ep_type = fdescriptor::EndpointType::kInterrupt,
                                                .max_packet_size = 64},  // Interrupt OUT
                    EndpointTransferSweepParams{.ep_addr = 3,
                                                .ep_type = fdescriptor::EndpointType::kInterrupt,
                                                .max_packet_size = 64}  // Interrupt IN
                    ),
    [](const testing::TestParamInfo<Dwc3EndpointTransferSweepTest::ParamType>& info) {
      std::stringstream test_name;
      test_name << info.index << "_"
                << (info.param.ep_type == fdescriptor::EndpointType::kBulk ? "BULK" : "INTERRUPT")
                << "_" << (info.param.ep_addr % 2 == 0 ? "OUT" : "IN");
      return test_name.str();
    });

TEST_P(Dwc3EndpointsTest, ShortPacketTransfer) {
  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  ASSERT_TRUE(endpoints.is_ok());

  bool completed = false;
  zx_status_t completion_status = ZX_OK;
  size_t completed_length = 0;

  TestEndpointEventHandler event_handler(completed, completion_status, &completed_length);

  SetUpAndPowerOnEndpoints();

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    uep->ep.type = fdescriptor::EndpointType::kBulk;
    uep->ep.max_packet_size = 512;
    uep->ep.enabled = true;
    uep->ep.got_not_ready = true;
    ASSERT_TRUE(Dwc3TestHelper::InitFifo(drv, 2).is_ok());

    auto* dispatcher = Dwc3TestHelper::GetDispatcher(drv);
    uep->server->Connect(dispatcher, std::move(endpoints->server));
  });

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> sync_client{
      std::move(endpoints->client)};

  auto requests = CreateVmoBuffer(sync_client, 512, 512, 1);
  QueueRequestsAndWaitForStartTransfer(2, sync_client, std::move(requests));

  // Simulate completion event with short packet (256 bytes)
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    dwc3_trb_t* trb = uep->fifo.current_read();
    trb->control &= ~TRB_HWO;
    // Set remaining size to 256 (so 256 bytes were transferred)
    trb->status = TRB_BUFSIZ(256);
    Dwc3TestHelper::HandleEpTransferCompleteEvent(drv, 2);
  });

  // Wait for request completion
  ASSERT_TRUE(sync_client.HandleOneEvent(event_handler).ok());
  EXPECT_TRUE(completed);
  EXPECT_OK(completion_status);
  EXPECT_EQ(completed_length, 256UL);

  sync_client = {};
}

TEST_P(Dwc3EndpointsTest, ZeroLengthTransfer) {
  SetUpAndPowerOnEndpoints();

  constexpr uint8_t kInEpNum = 3;
  constexpr uint16_t kMaxPacketSize = 512;

  zx::result endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
  ASSERT_OK(endpoints);

  bool completed = false;
  zx_status_t completion_status = ZX_ERR_INTERNAL;
  TestEndpointEventHandler event_handler(completed, completion_status);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, kInEpNum);
    ASSERT_NE(uep, nullptr);
    uep->ep.type = fdescriptor::EndpointType::kBulk;
    uep->ep.max_packet_size = kMaxPacketSize;
    uep->ep.enabled = true;
    uep->ep.got_not_ready = true;
    ASSERT_OK(Dwc3TestHelper::InitFifo(drv, kInEpNum));

    auto* dispatcher = Dwc3TestHelper::GetDispatcher(drv);
    uep->server->Connect(dispatcher, std::move(endpoints->server));
  });

  fidl::SyncClient<fendpoint::Endpoint> sync_client{std::move(endpoints->client)};

  auto requests = CreateVmoBuffer(sync_client, kMaxPacketSize, 0, 1);
  ASSERT_FALSE(requests.empty());
  ASSERT_TRUE(requests[0].data().has_value());
  // CreateVmoBuffer unconditionally populates a BufferRegion, but EndpointServer::get_iter
  // rejects zero-sized regions with ZX_ERR_INVALID_ARGS; clear `data` for a zero-length request.
  requests[0].data()->clear();
  QueueRequestsAndWaitForStartTransfer(kInEpNum, sync_client, std::move(requests));

  // Verify TRB length is 0.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, kInEpNum);
    ASSERT_NE(uep, nullptr);
    dwc3_trb_t* trb = uep->fifo.current_read();
    ASSERT_NE(trb, nullptr);
    EXPECT_EQ(TRB_BUFSIZ(trb->status), 0UL);
  });

  // Simulate completion event.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, kInEpNum);
    ASSERT_NE(uep, nullptr);
    dwc3_trb_t* trb = uep->fifo.current_read();
    ASSERT_NE(trb, nullptr);
    trb->control &= ~TRB_HWO;
    Dwc3TestHelper::HandleEpTransferCompleteEvent(drv, kInEpNum);
  });

  // Wait for request completion.
  ASSERT_TRUE(sync_client.HandleOneEvent(event_handler).ok());
  EXPECT_TRUE(completed);
  EXPECT_OK(completion_status);

  sync_client = {};
}

TEST_P(Dwc3EndpointsTest, VerifySiliconBufferingDuringHandshakeReset) {
  SetUpAndPowerOnEndpoints();

  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  ASSERT_TRUE(endpoints.is_ok());

  bool completed = false;
  zx_status_t completion_status = ZX_OK;
  TestEndpointEventHandler event_handler(completed, completion_status);

  // 1. Initialize endpoint server while awaiting XferNotReady handshake.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    uep->ep.type = fdescriptor::EndpointType::kBulk;
    uep->ep.max_packet_size = 512;

    uep->ep.enabled = true;
    uep->ep.got_not_ready = false;

    ASSERT_TRUE(Dwc3TestHelper::InitFifo(drv, 2).is_ok());

    auto* dispatcher = Dwc3TestHelper::GetDispatcher(drv);
    uep->server->Connect(dispatcher, std::move(endpoints->server));
  });

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> sync_client{
      std::move(endpoints->client)};

  auto requests = CreateVmoBuffer(sync_client, 512, 512, 1);

  // 2. Queue request before XferNotReady arrives!
  auto result = sync_client->QueueRequests({std::move(requests)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: " << result.error_value().status_string();

  dut_.runtime().RunUntilIdle();

  // 3. VERIFY SILICON BUFFERING:
  // - Assert that the request has not completed (completed is false)
  // - Assert that Dwc3 has safely buffered the request in uep->server->queued_reqs!
  EXPECT_FALSE(completed);

  dut_.runtime().RunUntil([&]() {
    size_t size = 0;
    dut_.RunInDriverContext([&](Dwc3& drv) { size = Dwc3TestHelper::GetQueuedReqsSize(drv, 2); });
    return size == 1;
  });

  size_t queued_size = 0;
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { queued_size = Dwc3TestHelper::GetQueuedReqsSize(drv, 2); });
  EXPECT_EQ(queued_size, 1UL) << "Request was not buffered in queued_reqs!";

  // 4. Simulate hardware XferNotReady event arriving to complete the handshake
  // and drain the software queue!
  auto completion = std::make_shared<libsync::Completion>();
  auto cleanup_callbacks = DeferClearDepcmdCallbacks(2);

  dut_.RunInEnvironmentTypeContext([completion](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(2).addr()];
    depcmd.SetWriteCallback([completion](uint64_t val_raw) {
      uint32_t val = static_cast<uint32_t>(val_raw);
      if (DEPCMD::Get(2).FromValue(val).CMDTYP() ==
          DEPCMD::DEPSTRTXFER) {  // DEPSTRTXFER (DMA starts)
        completion->Signal();
      }
    });
    depcmd.SetReadCallback([]() -> uint32_t { return 0; });
  });

  dut_.RunInDriverContext(
      [&](Dwc3& drv) { Dwc3TestHelper::HandleEpTransferNotReadyEvent(drv, 2, 0); });

  // 5. VERIFY RESUMPTION:
  // - Assert that DMA successfully starts on the buffered request!
  dut_.runtime().RunUntil([&]() { return completion->signaled(); });
  ASSERT_TRUE(completion->signaled());

  // Simulate completion event
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    dwc3_trb_t* trb = uep->fifo.current_read();
    trb->control &= ~TRB_HWO;
    Dwc3TestHelper::HandleEpTransferCompleteEvent(drv, 2);
  });

  // Wait for completion event to bubble up to client
  ASSERT_TRUE(sync_client.HandleOneEvent(event_handler).ok());
  EXPECT_TRUE(completed);
  EXPECT_OK(completion_status);

  sync_client = {};
}

// Verifies that resetting an endpoint with an active cancel in progress completes outstanding
// requests without leaking FIFO or resource tracking when a trailing completion event arrives.
TEST_P(Dwc3EndpointsTest, DeferredCancelDisableAccountingLeak) {
  SetUpAndPowerOnEndpoints();

  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  ASSERT_TRUE(endpoints.is_ok());

  bool completed = false;
  zx_status_t completion_status = ZX_OK;
  TestEndpointEventHandler event_handler(completed, completion_status);

  // 1. Initialize and configure a mock Bulk Endpoint 7
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 7);
    ASSERT_NE(uep, nullptr);
    uep->ep.type = fdescriptor::EndpointType::kBulk;
    uep->ep.max_packet_size = 512;
    uep->ep.enabled = true;
    uep->ep.got_not_ready = true;
    ASSERT_TRUE(Dwc3TestHelper::InitFifo(drv, 7).is_ok());

    auto* dispatcher = Dwc3TestHelper::GetDispatcher(drv);
    uep->server->Connect(dispatcher, std::move(endpoints->server));
  });

  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> sync_client{
      std::move(endpoints->client)};

  auto requests = CreateVmoBuffer(sync_client, 512, 512, 1);
  QueueRequestsAndWaitForStartTransfer(7, sync_client, std::move(requests));

  // 2. Force an EndTransfer operation with a simulated busy hardware return to mark
  // ep->pending_cancel = true. This is done by calling CancelAll before
  // HandleEpTransferStartedEvent, which leaves ep.rsrc_id at kInvalidResourceId.
  auto cancel_result = sync_client->CancelAll();
  ASSERT_TRUE(cancel_result.is_ok())
      << "CancelAll failed: " << cancel_result.error_value().FormatDescription();

  // 3. Forcefully execute the endpoint clear/disable track (UserEpReset)
  // which completes the request with ZX_ERR_IO_NOT_PRESENT and wipes the tracking pointer.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 7);
    Dwc3TestHelper::UserEpReset(drv, *uep);
  });

  // Flush completion events to event handler so we are 100% in sync
  ASSERT_TRUE(sync_client.HandleOneEvent(event_handler).ok());
  EXPECT_TRUE(completed);
  EXPECT_EQ(completion_status, ZX_ERR_CANCELED);

  // 4. Fire a mock trailing edge hardware event interrupt (DEPEVT_XFER_COMPLETE) against
  // Endpoint 7.
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { Dwc3TestHelper::HandleEpTransferCompleteEvent(drv, 7); });

  sync_client = {};
}

TEST_P(Dwc3EndpointsTest, CancelAllRequestsOnUnbound) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  const bool enqueue_many = GetParam();
  const TransferState starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  const TransferState active_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a request.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  WaitForState(ep_num, starting_state);

  // Trigger started event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, active_state);

  // Cancel all requests via client asynchronously.
  auto cancel_replied = std::make_shared<std::atomic<bool>>(false);
  ep_client_->CancelAll().Then([cancel_replied](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
    cancel_replied->store(true);
  });

  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_FALSE(cancel_replied->load());

  // Verify that cancel_completers has 1 pending completer in the server.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_TRUE(uep.server.has_value());
    EXPECT_EQ(uep.server->cancel_completers.size(), 1u);
  });

  // Close the client endpoint channel to unbind the endpoint server.
  ep_client_ = {};

  // Wait for the driver dispatcher to process OnUnbound and flush completers.
  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<bool>([&](Dwc3& drv) {
      auto& uep = GetUserEndpoint(drv, ep_num);
      return uep.server.has_value() && uep.server->cancel_completers.empty();
    });
  });

  // Complete the hardware transfer.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
}

TEST_P(Dwc3EndpointsTest, CancelAllTransferEndedBeforeUnbound) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  const bool enqueue_many = GetParam();
  const TransferState starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  const TransferState active_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a request.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  WaitForState(ep_num, starting_state);

  // Trigger started event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, active_state);

  // Cancel all requests via client asynchronously.
  auto cancel_replied = std::make_shared<std::atomic<bool>>(false);
  ep_client_->CancelAll().Then([cancel_replied](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
    cancel_replied->store(true);
  });

  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_FALSE(cancel_replied->load());

  // Verify that cancel_completers has 1 pending completer in the server.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_TRUE(uep.server.has_value());
    EXPECT_EQ(uep.server->cancel_completers.size(), 1u);
  });

  // Close the client endpoint channel to initiate unbind.
  ep_client_ = {};

  // Fire HandleEpTransferEndedEvent BEFORE driver dispatcher processes OnUnbound.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });

  // Now process queued events on driver dispatcher including OnUnbound.
  dut_.runtime().RunUntilIdle();

  // Verify state is cleanly Idle and completers vector is empty.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_TRUE(uep.server.has_value());
    EXPECT_EQ(uep.server->cancel_completers.size(), 0u);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
  });
}

// Verifies that closing the Endpoint channel while the controller still owns a request's TRBs does
// not unpin the request's registered VMO: the transfer is ended with DEPENDXFER (CMDIOC=1) and the
// controller may access the buffer until DEPEVT_CMD_CMPLT arrives.
TEST_P(Dwc3EndpointsTest, UnbindDuringActiveTransferKeepsVmoPinnedUntilTransferEnded) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, UniqueVmoSize());
  ASSERT_TRUE(IsVmoSizePinned(UniqueVmoSize()));

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, GetParam() ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  // Close the client endpoint channel and wait for OnUnbound to begin ending the transfer and
  // release the endpoint server's registered VMO table.
  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);

  // The request is still owned by the controller, so its buffer must remain pinned.
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { EXPECT_EQ(GetUserEndpoint(drv, ep_num).server->active_reqs.size(), 1u); });
  EXPECT_TRUE(IsVmoSizePinned(UniqueVmoSize()));

  // Once DEPEVT_CMD_CMPLT confirms the transfer has ended, the request is retired and the buffer is
  // unpinned.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { EXPECT_TRUE(GetUserEndpoint(drv, ep_num).server->active_reqs.empty()); });
  EXPECT_FALSE(IsVmoSizePinned(UniqueVmoSize()));
}

// Same as above, but the channel closes while DEPSTRTXFER is still in flight (kPendingCancel). The
// buffer must stay pinned across the DEPSTRTXFER completion and the DEPENDXFER it triggers, until
// DEPEVT_CMD_CMPLT for the DEPENDXFER arrives.
TEST_P(Dwc3EndpointsTest, UnbindDuringTransferStartKeepsVmoPinnedUntilTransferEnded) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, UniqueVmoSize());
  ASSERT_TRUE(IsVmoSizePinned(UniqueVmoSize()));

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  WaitForState(ep_num,
               GetParam() ? TransferState::kStartingOngoing : TransferState::kStartingSingle);

  // Close the client endpoint channel before DEPSTRTXFER completes.
  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kPendingCancel);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { EXPECT_EQ(GetUserEndpoint(drv, ep_num).server->active_reqs.size(), 1u); });
  EXPECT_TRUE(IsVmoSizePinned(UniqueVmoSize()));

  // The DEPSTRTXFER completion makes the driver issue DEPENDXFER; the buffer is still in use.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kCanceling);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { EXPECT_EQ(GetUserEndpoint(drv, ep_num).server->active_reqs.size(), 1u); });
  EXPECT_TRUE(IsVmoSizePinned(UniqueVmoSize()));

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { EXPECT_TRUE(GetUserEndpoint(drv, ep_num).server->active_reqs.empty()); });
  EXPECT_FALSE(IsVmoSizePinned(UniqueVmoSize()));
}

// Tests that completing a single-transfer request via TransferComplete correctly
// returns the endpoint state machine to kIdle and starts the next queued request.
TEST_P(Dwc3EndpointsTest, SingleTransfer_SequentialCompletionAndNextStart) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 64, fdescriptor::EndpointType::kInterrupt);
  QueueRequest(1, 64, 64, fdescriptor::EndpointType::kInterrupt);

  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveSingle);

  // Complete request 1 via TransferComplete.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });

  // Verify that request 2 is dequeued and begins starting.
  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 1u);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 0u);
  });

  // Start and complete request 2 via TransferComplete.
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 1); });
  WaitForState(ep_num, TransferState::kActiveSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });

  WaitForState(ep_num, TransferState::kIdle);
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  EXPECT_EQ(completions.size(), 2u);
}

// Tests that when the active queue drains to 0 via TransferComplete, the endpoint
// returns to kIdle and subsequent calls to QueueRequests start transfers cleanly.
TEST_P(Dwc3EndpointsTest, SingleTransfer_ActiveQueueDrainThenRequeue) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 64, fdescriptor::EndpointType::kInterrupt);
  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveSingle);

  // Complete request 1 via TransferComplete so active count drains to 0.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });

  // State should return to kIdle once active requests drain.
  WaitForState(ep_num, TransferState::kIdle);
  std::vector<CompletionResult> completions1 = event_handler_.WaitForCompletions(1);
  EXPECT_EQ(completions1.size(), 1u);

  // Later, client queues Request 2.
  QueueRequest(1, 64, 64, fdescriptor::EndpointType::kInterrupt);
  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 1); });
  WaitForState(ep_num, TransferState::kActiveSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });

  WaitForState(ep_num, TransferState::kIdle);
  std::vector<CompletionResult> completions2 = event_handler_.WaitForCompletions(1);
  EXPECT_EQ(completions2.size(), 1u);
}

// Tests that a 64-byte transfer on a 64-byte max-packet Interrupt IN endpoint with short_bit set
// enqueues a chained 2-TRB transfer (data TRB with TRB_CHN + ZLP TRB with TRB_IOC | TRB_LST) and
// completes both TRBs on a single TransferComplete event.
TEST_P(Dwc3EndpointsTest, InterruptIn_ZlpTwoTrbCompletion) {
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a 64-byte IN request with short_bit = true.
  QueueRequest(1, 0, 64, fdescriptor::EndpointType::kInterrupt, /*short_bit=*/true);
  WaitForState(ep_num, TransferState::kStartingSingle);

  // Verify that 2 chained TRBs (data TRB + ZLP TRB) were queued in the FIFO.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
    AssertZlpChainedControlBits(uep.fifo.Read(2), /*enqueue_many=*/false);
    ASSERT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.server->active_reqs.front().total_trbs, 2u);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveSingle);

  // Interrupt endpoints use single-transfer mode without DEPCFG_XFER_IN_PROGRESS_EN; a single
  // TransferComplete event retires both chained TRBs.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_TRUE(uep.server->active_reqs.empty());
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_OK);
  EXPECT_EQ(completions[0].transfer_size, 64u);
}

// Tests rapid sequential queuing of small notification packets on Interrupt IN (CDC notification
// style).
TEST_P(Dwc3EndpointsTest, InterruptIn_RapidNotificationBurst) {
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  constexpr size_t kBurstCount = 6;
  for (size_t i = 0; i < kBurstCount; i++) {
    QueueRequest(1, i * 8, 8, fdescriptor::EndpointType::kInterrupt);
  }

  for (size_t i = 0; i < kBurstCount; i++) {
    WaitForState(ep_num, TransferState::kStartingSingle);
    dut_.RunInDriverContext([&](Dwc3& drv) {
      TriggerEpTransferStarted(drv, ep_num, kResourceId + static_cast<uint32_t>(i));
    });
    WaitForState(ep_num, TransferState::kActiveSingle);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });
  }

  WaitForState(ep_num, TransferState::kIdle);
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(kBurstCount);
  EXPECT_EQ(completions.size(), kBurstCount);
}

// Tests CancelAll while an Interrupt transfer is active, verifying that queued requests
// cancel immediately, active request aborts via DEPENDXFER, and state returns to kIdle.
TEST_P(Dwc3EndpointsTest, Interrupt_CancelAllWhileTransferActive) {
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 16, fdescriptor::EndpointType::kInterrupt);
  QueueRequest(1, 16, 16, fdescriptor::EndpointType::kInterrupt);
  QueueRequest(1, 32, 16, fdescriptor::EndpointType::kInterrupt);

  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveSingle);

  auto cancel_replied = std::make_shared<std::atomic<bool>>(false);
  ep_client_->CancelAll().Then([cancel_replied](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
    cancel_replied->store(true);
  });

  // Unstarted requests 2 & 3 should be completed immediately with IO_NOT_PRESENT.
  std::vector<CompletionResult> completions1 = event_handler_.WaitForCompletions(2);
  EXPECT_EQ(completions1.size(), 2u);
  EXPECT_FALSE(cancel_replied->load());

  WaitForState(ep_num, TransferState::kCanceling);

  // Trigger TransferEnded event for active Request 1.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });

  dut_.runtime().RunUntil([&]() { return cancel_replied->load(); });
  EXPECT_TRUE(cancel_replied->load());
  std::vector<CompletionResult> completions2 = event_handler_.WaitForCompletions(1);
  EXPECT_EQ(completions2.size(), 1u);
  WaitForState(ep_num, TransferState::kIdle);
}

// Tests CancelAll while an Interrupt transfer is in kStartingSingle (before TransferStarted).
TEST_P(Dwc3EndpointsTest, Interrupt_CancelAllWhileTransferStarting) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 64, fdescriptor::EndpointType::kInterrupt);
  QueueRequest(1, 64, 64, fdescriptor::EndpointType::kInterrupt);

  WaitForState(ep_num, TransferState::kStartingSingle);

  auto cancel_replied = std::make_shared<std::atomic<bool>>(false);
  ep_client_->CancelAll().Then([cancel_replied](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
    cancel_replied->store(true);
  });

  std::vector<CompletionResult> completions1 = event_handler_.WaitForCompletions(1);
  EXPECT_EQ(completions1.size(), 1u);
  WaitForState(ep_num, TransferState::kPendingCancel);
  EXPECT_FALSE(cancel_replied->load());

  // When TransferStarted arrives, it should transition to kCanceling and issue EndTransfer.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kCanceling);

  // TransferEnded completes the cancellation.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&]() { return cancel_replied->load(); });
  EXPECT_TRUE(cancel_replied->load());
  std::vector<CompletionResult> completions2 = event_handler_.WaitForCompletions(1);
  EXPECT_EQ(completions2.size(), 1u);
  WaitForState(ep_num, TransferState::kIdle);
}

// Tests setting stall on an Interrupt endpoint, verifying that queued requests stall,
// and clearing stall cleanly resumes execution.
TEST_P(Dwc3EndpointsTest, Interrupt_StallAndClearHaltResumesQueue) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Request 1 executes and completes.
  QueueRequest(1, 0, 64, fdescriptor::EndpointType::kInterrupt);
  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  std::vector<CompletionResult> completions1 = event_handler_.WaitForCompletions(1);
  EXPECT_EQ(completions1.size(), 1u);

  // Stall endpoint via DCI.
  fidl::WireResult stall_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_res.status());
  ASSERT_TRUE(stall_res.value().is_ok());

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.stalled);
  });

  // Queue Request 2 while stalled; it should remain in queued_reqs.
  QueueRequest(1, 64, 64, fdescriptor::EndpointType::kInterrupt);
  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<bool>(
        [&](Dwc3& drv) { return GetUserEndpoint(drv, ep_num).server->queued_reqs.size() == 1u; });
  });
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
  });

  // Clear stall; Request 2 should immediately start.
  fidl::WireResult clear_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(clear_res.status());
  ASSERT_TRUE(clear_res.value().is_ok());

  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 1); });
  WaitForState(ep_num, TransferState::kActiveSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });

  WaitForState(ep_num, TransferState::kIdle);
  std::vector<CompletionResult> completions2 = event_handler_.WaitForCompletions(1);
  EXPECT_EQ(completions2.size(), 1u);
}

// Tests handling repeated TransferNotReady events during host polling without dropping requests.
TEST_P(Dwc3EndpointsTest, Interrupt_TransferNotReadyLoop) {
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);
  RegisterVmo(1, 4096);

  // Host polls while endpoint is empty (fires NotReady multiple times).
  for (int i = 0; i < 3; i++) {
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  }

  // Queue Request 1 and complete it.
  QueueRequest(1, 0, 16, fdescriptor::EndpointType::kInterrupt);
  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);

  // Host polls again.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });

  // Queue Request 2 and complete it.
  QueueRequest(1, 16, 16, fdescriptor::EndpointType::kInterrupt);
  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 1); });
  WaitForState(ep_num, TransferState::kActiveSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  EXPECT_EQ(completions.size(), 2u);
}

// Tests short packet reception on Interrupt OUT endpoint.
TEST_P(Dwc3EndpointsTest, InterruptOut_ShortPacketHandling) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 64, fdescriptor::EndpointType::kInterrupt);
  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveSingle);

  // Mock hardware receiving a short packet: 16 bytes transferred out of 64 (residual 48 bytes).
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num, 48); });

  WaitForState(ep_num, TransferState::kIdle);
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_OK);
  EXPECT_EQ(completions[0].transfer_size, 16u);
}

// Tests disabling an active Interrupt endpoint (simulating alternate setting switch).
TEST_P(Dwc3EndpointsTest, Interrupt_ReconfigureAltSettingTeardown) {
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 16, fdescriptor::EndpointType::kInterrupt);
  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveSingle);

  // Disable endpoint (simulating alternate setting switch).
  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto disable_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce([disable_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        disable_done->Signal();
      });

  WaitForState(ep_num, TransferState::kCanceling);
  WaitForHardwareIdleCallback(ep_num);

  // Trigger TransferEnded event to simulate hardware completion of EndTransfer.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return disable_done->signaled(); });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.enabled);
  });
}

// Verifies that calling CancelAll on a stalled/halted endpoint drains in-flight requests with
// ZX_ERR_CANCELED once the hardware EndTransfer sequence completes.
TEST_P(Dwc3EndpointsTest, CancelAllStrandedWhenHalted) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a request.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);

  auto expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);

  // Trigger started event to move to active.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  auto expected_state = enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  // Call SetStall(true) on the endpoint.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    Dwc3TestHelper::EpSetStall(drv, uep.ep, true);
  });

  // Initiate CancelAll
  auto cancel_result =
      std::make_shared<std::optional<fidl::Result<fendpoint::Endpoint::CancelAll>>>();
  auto cancel_completed = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_result, cancel_completed](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        *cancel_result = std::move(res);
        cancel_completed->Signal();
      });

  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_FALSE(cancel_completed->signaled());

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });

  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil([&]() { return cancel_completed->signaled(); });
  ASSERT_TRUE(cancel_completed->signaled());
  ASSERT_TRUE(cancel_result->has_value());
  ASSERT_TRUE((*cancel_result)->is_ok());

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_CANCELED);
}

// Verifies that calling CancelAll on a stalled endpoint while in idle state immediately drains
// queued requests with ZX_ERR_CANCELED without waiting for hardware EndTransfer.
TEST_F(Dwc3EndpointsTestBase, CancelAllStalledWhileIdle) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Stall the endpoint before any transfer starts.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    Dwc3TestHelper::EpSetStall(drv, uep.ep, true);
  });

  // Queue a request.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
  });

  // CancelAll should complete immediately using natural async bindings.
  auto cancel_result =
      std::make_shared<std::optional<fidl::Result<fendpoint::Endpoint::CancelAll>>>();
  auto cancel_completed = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_result, cancel_completed](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        *cancel_result = std::move(res);
        cancel_completed->Signal();
      });

  dut_.runtime().RunUntil([&]() { return cancel_completed->signaled(); });
  ASSERT_TRUE(cancel_completed->signaled());
  ASSERT_TRUE(cancel_result->has_value());
  ASSERT_TRUE((*cancel_result)->is_ok());

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_CANCELED);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.server->queued_reqs.empty());
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
  });
}

// Verifies that requests queued while an endpoint is stalled remain in queued_reqs and resume
// execution automatically once the stall is cleared.
TEST_P(Dwc3EndpointsTest, QueueRequestsWhileStalledResumeOnClearStall) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Stall the endpoint via DCI.
  fidl::WireResult stall_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_res.status());
  ASSERT_TRUE(stall_res.value().is_ok());

  // Queue request while stalled.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.stalled);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
  });

  // Clear stall via DCI EndpointClearStall; queued_reqs must automatically unpark.
  fidl::WireResult clear_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(clear_res.status());
  ASSERT_TRUE(clear_res.value().is_ok());

  auto expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  auto expected_state = enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 512UL);
}

// Verifies that when queuing requests with unregistered VMO IDs alongside valid requests,
// requests with unregistered VMO IDs complete with ZX_ERR_NOT_FOUND without disrupting valid
// requests.
TEST_P(Dwc3EndpointsTest, UnregisteredVmoTransferCompletesWithNotFound) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  // Register a valid VMO ID 2.
  RegisterVmo(2, 4096);

  // Note: we purposely do NOT call RegisterVmo for VMO ID 1,
  // so any request with vmo_id=1 will fail `get_iter` since the VMO ID is unregistered.

  // Queue both requests before NotReady so UserEpQueueNext processes the unregistered VMO
  // followed by the valid VMO in a single pass.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  QueueRequest(2, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 2u);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });

  // The driver will process these in UserEpQueueNextSingle or UserEpQueueNextOngoing
  // depending on `enqueue_many`. The first should fail `get_iter()` and complete with an
  // error, while the second should succeed.

  // Wait for the valid endpoint transfer to complete.
  if (enqueue_many) {
    WaitForState(ep_num, TransferState::kStartingOngoing);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
    WaitForState(ep_num, TransferState::kActiveOngoing);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
    WaitForActiveCount(ep_num, 0u);
  } else {
    // For single transfer, wait for it to be active and then complete it.
    WaitForState(ep_num, TransferState::kStartingSingle);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
    WaitForState(ep_num, TransferState::kActiveSingle);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });
    WaitForState(ep_num, TransferState::kIdle);
  }

  // We should receive 2 completions: one ZX_ERR_NOT_FOUND, one ZX_OK.
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_NOT_FOUND);
  EXPECT_EQ(completions[0].transfer_size, 0UL);
  EXPECT_OK(completions[1].status);
  EXPECT_EQ(completions[1].transfer_size, 512UL);

  // Verify that the internal software queues correctly popped both requests, leaving a clean
  // state.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.server->queued_reqs.empty());
    EXPECT_TRUE(uep.server->active_reqs.empty());
  });

  auto cancel_result =
      std::make_shared<std::optional<fidl::Result<fendpoint::Endpoint::CancelAll>>>();
  auto cancel_completed = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_result, cancel_completed](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        *cancel_result = std::move(res);
        cancel_completed->Signal();
      });

  if (enqueue_many) {
    WaitForState(ep_num, TransferState::kCanceling);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
    WaitForState(ep_num, TransferState::kIdle);
  }

  dut_.runtime().RunUntil([&]() { return cancel_completed->signaled(); });
  ASSERT_TRUE(cancel_completed->signaled());
  ASSERT_TRUE(cancel_result->has_value());
  ASSERT_TRUE((*cancel_result)->is_ok());

  // There should be no stranded completions returned by CancelAll.
  EXPECT_EQ(event_handler_.completion_count(), 0UL);
}

// Verifies that queuing a request with an unregistered VMO ID immediately completes with
// ZX_ERR_NOT_FOUND and does not trigger a hardware kick or leave the endpoint in a non-idle state.
TEST_P(Dwc3EndpointsTest, UnregisteredVmoIdImmediatelyCompletesNotFound) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });

  auto depcmd_writes = std::make_shared<std::atomic<size_t>>(0);
  auto cleanup_depcmd = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, depcmd_writes](Environment& env) {
    env.reg_region()[DEPCMD::Get(ep_num).addr()].SetWriteCallback(
        [depcmd_writes](uint64_t) { depcmd_writes->fetch_add(1, std::memory_order_relaxed); });
  });

  // Queue a request with an unregistered VMO ID (e.g. 1).
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);

  // We should receive 1 completion: ZX_ERR_NOT_FOUND.
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_NOT_FOUND);
  EXPECT_EQ(completions[0].transfer_size, 0UL);

  // Synchronize with the driver dispatcher before checking DEPCMD writes and endpoint state.
  ExpectEndpointIdle(ep_num);
  EXPECT_EQ(depcmd_writes->load(std::memory_order_relaxed), 0u);
}

// Verifies that a zero-length transfer on an IN endpoint correctly generates a zero-length TRB
// and completes with ZX_OK and 0 bytes transferred.
TEST_P(Dwc3EndpointsTest, ZeroLengthInTransfer) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x82;  // IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a 0-length request (size == 0 populates an empty `data` vector, as opposed to
  // ZeroLengthTransferNoDataField which leaves the `data` field unset).
  QueueRequest(1, 0, 0, fdescriptor::EndpointType::kBulk);

  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);

  // Verify TRB length is 0.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    dwc3_trb_t* trb = uep.fifo.current_read();
    ASSERT_NE(trb, nullptr);
    EXPECT_EQ(TRB_BUFSIZ(trb->status), 0UL);
  });

  // Trigger started event to initialize rsrc_id.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  // Complete TRB.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 0UL);
}

// Verifies that a request with no data buffer regions specified is treated as a valid zero-length
// transfer on an IN endpoint and completes with ZX_OK and 0 bytes transferred.
TEST_P(Dwc3EndpointsTest, ZeroLengthTransferNoDataField) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x82;  // IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a request with no data field.
  frequest::Request req;
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
  req.short_(false);

  std::vector<frequest::Request> reqs;
  reqs.reserve(1);
  reqs.push_back(std::move(req));

  // Note: QueueRequests is a one-way FIDL method returning fit::result<fidl::OneWayError>
  // synchronously.
  fit::result result = ep_client_->QueueRequests({std::move(reqs)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                              << result.error_value().FormatDescription();

  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);

  // Verify TRB length is 0.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    dwc3_trb_t* trb = uep.fifo.current_read();
    ASSERT_NE(trb, nullptr);
    EXPECT_EQ(TRB_BUFSIZ(trb->status), 0UL);
  });

  // Trigger started event to initialize rsrc_id.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  // Complete TRB.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 0UL);
}

// Verifies that a buffer region with an omitted size field is rejected with ZX_ERR_INVALID_ARGS.
TEST_F(Dwc3EndpointsTestBase, ImplicitBufferRegionSize) {
  TriggerConnection();

  const uint8_t ep_address = 0x82;  // IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a request with explicit VMO ID but omitted region size
  frequest::BufferRegion region;
  region.vmo_id(1);
  region.offset(0);

  std::vector<frequest::BufferRegion> regions;
  regions.reserve(1);
  regions.push_back(std::move(region));

  frequest::Request req;
  req.data(std::move(regions));
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
  req.short_(false);

  std::vector<frequest::Request> reqs;
  reqs.reserve(1);
  reqs.push_back(std::move(req));
  // Note: QueueRequests is a one-way FIDL method returning fit::result<fidl::OneWayError>
  // synchronously.
  fit::result result = ep_client_->QueueRequests({std::move(reqs)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                              << result.error_value().FormatDescription();
  dut_.runtime().RunUntilIdle();

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(completions[0].transfer_size, 0UL);
  ExpectEndpointIdle(ep_num);
}

// Verifies that multi-region requests combining zero-length and non-zero-length buffer regions
// are rejected with ZX_ERR_INVALID_ARGS.
TEST_F(Dwc3EndpointsTestBase, MixedMultiRegionTransfer) {
  TriggerConnection();

  const uint8_t ep_address = 0x82;  // IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a request with [0B, 512B]
  frequest::BufferRegion region1;
  region1.vmo_id(1);
  region1.offset(0);
  region1.size(0);

  frequest::BufferRegion region2;
  region2.vmo_id(2);
  region2.offset(0);
  region2.size(512);

  std::vector<frequest::BufferRegion> regions;
  regions.reserve(2);
  regions.push_back(std::move(region1));
  regions.push_back(std::move(region2));

  frequest::Request req;
  req.data(std::move(regions));
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
  req.short_(false);

  std::vector<frequest::Request> reqs;
  reqs.reserve(1);
  reqs.push_back(std::move(req));
  // Note: QueueRequests is a one-way FIDL method returning fit::result<fidl::OneWayError>
  // synchronously.
  fit::result result = ep_client_->QueueRequests({std::move(reqs)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                              << result.error_value().FormatDescription();
  dut_.runtime().RunUntilIdle();

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_STATUS(completions[0].status, ZX_ERR_INVALID_ARGS);
}

// Verifies that OUT transfers with sizes that are not multiples of the endpoint's maximum
// packet size are rejected with ZX_ERR_INVALID_ARGS to prevent hardware short packet errors.
TEST_F(Dwc3EndpointsTestBase, InvalidOutTransferSize) {
  TriggerConnection();
  const uint8_t ep_address = 0x02;  // OUT endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  RegisterVmo(1, 4096);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue 513 bytes (not multiple of 512 max packet size)
  QueueRequest(1, 0, 513, fdescriptor::EndpointType::kBulk);
  dut_.runtime().RunUntilIdle();

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_INVALID_ARGS);
}

// Verifies that transfers requesting offsets and sizes extending beyond the registered VMO's
// bounds are rejected with ZX_ERR_OUT_OF_RANGE.
TEST_F(Dwc3EndpointsTestBase, OutOfRangeVmoTransfer) {
  TriggerConnection();
  const uint8_t ep_address = 0x82;  // IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  RegisterVmo(1, 4096);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue request with size exceeding remaining VMO space
  // Offset 4000, size 512 (4000 + 512 = 4512 > 4096)
  QueueRequest(1, 4000, 512, fdescriptor::EndpointType::kBulk);
  dut_.runtime().RunUntilIdle();

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_OUT_OF_RANGE);
  EXPECT_EQ(completions[0].transfer_size, 0UL);
  ExpectEndpointIdle(ep_num);
}

// Verifies that a scatter-gather request across multiple buffer regions successfully
// allocates chained TRBs with proper control bits and completes successfully.
TEST_P(Dwc3EndpointsTest, ScatterGatherBulkTransfer) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  const uint8_t ep_address = 0x82;  // IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue request with multiple non-zero-length regions (512B each).
  frequest::BufferRegion region1;
  region1.vmo_id(1);
  region1.offset(0);
  region1.size(512);

  frequest::BufferRegion region2;
  region2.vmo_id(2);
  region2.offset(0);
  region2.size(512);

  std::vector<frequest::BufferRegion> regions;
  regions.reserve(2);
  regions.push_back(std::move(region1));
  regions.push_back(std::move(region2));

  frequest::Request req;
  req.data(std::move(regions));
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
  req.short_(false);

  std::vector<frequest::Request> reqs;
  reqs.reserve(1);
  reqs.push_back(std::move(req));

  fit::result result = ep_client_->QueueRequests({std::move(reqs)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                              << result.error_value().FormatDescription();

  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);
  WaitForActiveCount(ep_num, 1u);

  // Verify that the FIFO allocated 2 TRBs with proper chained control bits.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);

    const std::vector<dwc3_trb_t> trbs = uep.fifo.Read(2);
    ASSERT_EQ(trbs.size(), 2u);

    // TRB 0 must have TRB_CHN set, and not TRB_IOC.
    EXPECT_TRUE(trbs[0].control & TRB_HWO);
    EXPECT_TRUE(trbs[0].control & TRB_CHN);
    EXPECT_FALSE(trbs[0].control & TRB_IOC);
    EXPECT_EQ(TRB_BUFSIZ(trbs[0].status), 512u);

    // TRB 1 must have TRB_IOC set, and not TRB_CHN.
    EXPECT_TRUE(trbs[1].control & TRB_HWO);
    EXPECT_FALSE(trbs[1].control & TRB_CHN);
    EXPECT_TRUE(trbs[1].control & TRB_IOC);
    if (!enqueue_many) {
      EXPECT_TRUE(trbs[1].control & TRB_LST);
    }
    EXPECT_EQ(TRB_BUFSIZ(trbs[1].status), 512u);
  });

  // Start the transfer.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_active_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_active_state);

  // Complete the chained TD (TRB 0 + TRB 1) in a single event at the TRB_IOC boundary.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 1024UL);
}

// Verifies scatter-gather on an interrupt endpoint which always uses single-transfer mode.
TEST_P(Dwc3EndpointsTest, ScatterGatherInterruptTransfer) {
  TriggerConnection();
  const uint8_t ep_address = 0x82;  // IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);

  RegisterVmo(1, 4096);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  frequest::BufferRegion region1;
  region1.vmo_id(1);
  region1.offset(0);
  region1.size(64);

  frequest::BufferRegion region2;
  region2.vmo_id(1);
  region2.offset(64);
  region2.size(64);

  std::vector<frequest::BufferRegion> regions;
  regions.reserve(2);
  regions.push_back(std::move(region1));
  regions.push_back(std::move(region2));

  frequest::Request req;
  req.data(std::move(regions));
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithInterrupt(frequest::InterruptRequestInfo{}));
  req.short_(false);

  std::vector<frequest::Request> reqs;
  reqs.reserve(1);
  reqs.push_back(std::move(req));

  fit::result result = ep_client_->QueueRequests({std::move(reqs)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                              << result.error_value().FormatDescription();

  WaitForState(ep_num, TransferState::kStartingSingle);
  WaitForActiveCount(ep_num, 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);

    const std::vector<dwc3_trb_t> trbs = uep.fifo.Read(2);
    ASSERT_EQ(trbs.size(), 2u);

    EXPECT_TRUE(trbs[0].control & TRB_HWO);
    EXPECT_TRUE(trbs[0].control & TRB_CHN);
    EXPECT_FALSE(trbs[0].control & TRB_IOC);
    EXPECT_EQ(TRB_BUFSIZ(trbs[0].status), 64u);

    EXPECT_TRUE(trbs[1].control & TRB_HWO);
    EXPECT_FALSE(trbs[1].control & TRB_CHN);
    EXPECT_TRUE(trbs[1].control & TRB_IOC);
    EXPECT_TRUE(trbs[1].control & TRB_LST);
    EXPECT_EQ(TRB_BUFSIZ(trbs[1].status), 64u);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveSingle);

  // Complete the chained TD (TRB 0 + TRB 1) in a single event at the TRB_IOC boundary.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 128UL);
}

// Verifies scatter-gather on an IN endpoint requiring a trailing Zero-Length Packet (ZLP).
TEST_P(Dwc3EndpointsTest, ScatterGatherWithZlp) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  const uint8_t ep_address = 0x82;  // IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  RegisterVmo(1, 4096);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Total size is 256 + 256 = 512 (multiple of MPS) with short_bit set to true.
  frequest::BufferRegion region1;
  region1.vmo_id(1);
  region1.offset(0);
  region1.size(256);

  frequest::BufferRegion region2;
  region2.vmo_id(1);
  region2.offset(256);
  region2.size(256);

  std::vector<frequest::BufferRegion> regions;
  regions.reserve(2);
  regions.push_back(std::move(region1));
  regions.push_back(std::move(region2));

  frequest::Request req;
  req.data(std::move(regions));
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
  req.short_(true);

  std::vector<frequest::Request> reqs;
  reqs.reserve(1);
  reqs.push_back(std::move(req));

  fit::result result = ep_client_->QueueRequests({std::move(reqs)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                              << result.error_value().FormatDescription();

  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);
  WaitForActiveCount(ep_num, 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 3u);

    const std::vector<dwc3_trb_t> trbs = uep.fifo.Read(3);
    ASSERT_EQ(trbs.size(), 3u);

    // TRB 0: first data chunk (chained).
    EXPECT_NE(trbs[0].control & TRB_HWO, 0u);
    EXPECT_NE(trbs[0].control & TRB_CHN, 0u);
    EXPECT_EQ(trbs[0].control & TRB_IOC, 0u);
    EXPECT_EQ(trbs[0].control & TRB_LST, 0u);
    EXPECT_EQ(TRB_BUFSIZ(trbs[0].status), 256u);

    // TRB 1: second data chunk (chained into trailing ZLP TRB).
    EXPECT_NE(trbs[1].control & TRB_HWO, 0u);
    EXPECT_NE(trbs[1].control & TRB_CHN, 0u);
    EXPECT_EQ(trbs[1].control & TRB_IOC, 0u);
    EXPECT_EQ(trbs[1].control & TRB_LST, 0u);
    EXPECT_EQ(TRB_BUFSIZ(trbs[1].status), 256u);

    // TRB 2: ZLP (zero length, unchained, with IOC and LST iff !enqueue_many).
    EXPECT_NE(trbs[2].control & TRB_HWO, 0u);
    EXPECT_EQ(trbs[2].control & TRB_CHN, 0u);
    EXPECT_NE(trbs[2].control & TRB_IOC, 0u);
    if (enqueue_many) {
      EXPECT_EQ(trbs[2].control & TRB_LST, 0u);
    } else {
      EXPECT_NE(trbs[2].control & TRB_LST, 0u);
    }
    EXPECT_EQ(TRB_BUFSIZ(trbs[2].status), 0u);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_active_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_active_state);

  // Complete all 3 chained TRBs (TRB 0 + TRB 1 + ZLP TRB 2) in a single event.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_TRUE(uep.server->active_reqs.empty());
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 512UL);
}

// Verifies that if the FIFO does not have enough available slots for a
// multi-region scatter-gather request, the FIFO is not mutated and the request
// stays in queued_reqs until space frees up.
TEST_P(Dwc3EndpointsTest, ScatterGatherRollbackOnFifoFull) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  const uint8_t ep_address = 0x82;  // IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // If enqueue_many is true, start the ongoing transfer first so that
  // UserEpQueueNextOngoing does not call uep.fifo.Reset() (which only happens
  // when start_transfer is true).
  if (enqueue_many) {
    QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
    WaitForState(ep_num, TransferState::kStartingOngoing);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
    WaitForState(ep_num, TransferState::kActiveOngoing);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
    WaitForActiveCount(ep_num, 0u);
    std::vector<CompletionResult> init_completions = event_handler_.WaitForCompletions(1);
    ASSERT_EQ(init_completions.size(), 1UL);
    EXPECT_OK(init_completions[0].status);
  }

  dwc3_trb_t* remaining_slot = nullptr;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    while (uep.fifo.AvailableSlots() > 1) {
      uep.fifo.AdvanceWrite();
    }
    EXPECT_EQ(uep.fifo.AvailableSlots(), 1u);
    dwc3_trb_t* fifo_base = uep.fifo.current_read() - uep.fifo.ReadOffset();
    remaining_slot =
        fifo_base + ((uep.fifo.ReadOffset() + uep.fifo.GetActiveCount()) % uep.fifo.TotalSlots());
    remaining_slot->control = 0u;
  });

  frequest::BufferRegion region1;
  region1.vmo_id(1);
  region1.offset(0);
  region1.size(512);

  frequest::BufferRegion region2;
  region2.vmo_id(2);
  region2.offset(0);
  region2.size(512);

  std::vector<frequest::BufferRegion> regions;
  regions.reserve(2);
  regions.push_back(std::move(region1));
  regions.push_back(std::move(region2));

  frequest::Request req;
  req.data(std::move(regions));
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
  req.short_(false);

  std::vector<frequest::Request> reqs;
  reqs.reserve(1);
  reqs.push_back(std::move(req));

  fit::result result = ep_client_->QueueRequests({std::move(reqs)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                              << result.error_value().FormatDescription();
  WaitForQueuedCount(ep_num, 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
    EXPECT_EQ(uep.server->active_reqs.size(), 0u);
    EXPECT_EQ(uep.fifo.AvailableSlots(), 1u);
    EXPECT_EQ(remaining_slot->control, 0u);
  });

  // Retire the placeholder TRBs in the FIFO to free up slots and queue the request.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    uep.fifo.SkipTrbs(uep.fifo.GetActiveCount());
    EXPECT_GE(uep.fifo.AvailableSlots(), 2u);
    Dwc3TestHelper::UserEpQueueNext(drv, uep);
  });

  if (!enqueue_many) {
    WaitForState(ep_num, TransferState::kStartingSingle);
  }
  WaitForActiveCount(ep_num, 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.server->queued_reqs.size(), 0u);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
  });

  if (!enqueue_many) {
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
    WaitForState(ep_num, TransferState::kActiveSingle);
  }

  // Complete the chained TD (TRB 0 + TRB 1) in a single event.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 1024UL);
}

// Verifies scatter-gather on a Bulk OUT endpoint where individual regions have
// non-MPS lengths whose total transfer size is a multiple of max_packet_size.
TEST_P(Dwc3EndpointsTest, ScatterGatherBulkOutTransfer) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  const uint8_t ep_address = 0x02;  // OUT endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue request with two regions (200B + 312B = 512B total).
  frequest::BufferRegion region1;
  region1.vmo_id(1);
  region1.offset(0);
  region1.size(200);

  frequest::BufferRegion region2;
  region2.vmo_id(2);
  region2.offset(0);
  region2.size(312);

  std::vector<frequest::BufferRegion> regions;
  regions.reserve(2);
  regions.push_back(std::move(region1));
  regions.push_back(std::move(region2));

  frequest::Request req;
  req.data(std::move(regions));
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
  req.short_(false);

  std::vector<frequest::Request> reqs;
  reqs.reserve(1);
  reqs.push_back(std::move(req));

  fit::result result = ep_client_->QueueRequests({std::move(reqs)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                              << result.error_value().FormatDescription();

  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);
  WaitForActiveCount(ep_num, 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);

    const std::vector<dwc3_trb_t> trbs = uep.fifo.Read(2);
    ASSERT_EQ(trbs.size(), 2u);

    // TRB 0 must have TRB_CHN set, and not TRB_IOC.
    EXPECT_TRUE(trbs[0].control & TRB_HWO);
    EXPECT_EQ(static_cast<bool>(trbs[0].control & TRB_CSP), enqueue_many);
    EXPECT_TRUE(trbs[0].control & TRB_CHN);
    EXPECT_FALSE(trbs[0].control & TRB_IOC);
    EXPECT_EQ(TRB_BUFSIZ(trbs[0].status), 200u);

    // TRB 1 must have TRB_IOC set, and not TRB_CHN.
    EXPECT_TRUE(trbs[1].control & TRB_HWO);
    EXPECT_EQ(static_cast<bool>(trbs[1].control & TRB_CSP), enqueue_many);
    EXPECT_FALSE(trbs[1].control & TRB_CHN);
    EXPECT_TRUE(trbs[1].control & TRB_IOC);
    if (!enqueue_many) {
      EXPECT_TRUE(trbs[1].control & TRB_LST);
    }
    EXPECT_EQ(TRB_BUFSIZ(trbs[1].status), 312u);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_active_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_active_state);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 512UL);
}

// Verifies that when a Bulk OUT scatter-gather transfer receives an early short
// packet on an intermediate TRB, UserEpCompleteTransfers fast-forwards the FIFO
// past trailing TRBs of the request, clears TRB_HWO, and allows subsequent
// transfers to execute cleanly.
TEST_P(Dwc3EndpointsTest, ScatterGatherBulkOutShortPacketFastForwardsFifo) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  const uint8_t ep_address = 0x02;  // OUT endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  frequest::BufferRegion region1;
  region1.vmo_id(1);
  region1.offset(0);
  region1.size(512);

  frequest::BufferRegion region2;
  region2.vmo_id(2);
  region2.offset(0);
  region2.size(512);

  std::vector<frequest::BufferRegion> regions;
  regions.reserve(2);
  regions.push_back(std::move(region1));
  regions.push_back(std::move(region2));

  frequest::Request req;
  req.data(std::move(regions));
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
  req.short_(false);

  std::vector<frequest::Request> reqs;
  reqs.reserve(1);
  reqs.push_back(std::move(req));

  fit::result result = ep_client_->QueueRequests({std::move(reqs)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                              << result.error_value().FormatDescription();

  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);
  WaitForActiveCount(ep_num, 1u);

  dwc3_trb_t* trb1 = nullptr;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
    dwc3_trb_t* fifo_base = uep.fifo.current_read() - uep.fifo.ReadOffset();
    trb1 = fifo_base + ((uep.fifo.ReadOffset() + 1) % uep.fifo.TotalSlots());
    EXPECT_NE(trb1->control & TRB_HWO, 0u);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_active_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_active_state);

  // Simulate a 256-byte short packet on TRB 0 (residual = 512 - 256 = 256).
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num, 256);
    } else {
      TriggerEpTransferComplete(drv, ep_num, 256);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions1 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions1.size(), 1UL);
  EXPECT_OK(completions1[0].status);
  EXPECT_EQ(completions1[0].transfer_size, 256UL);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_EQ(trb1->control & TRB_HWO, 0u);
  });

  // Queue and complete a subsequent 512-byte Bulk OUT request.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  if (!enqueue_many) {
    WaitForState(ep_num, TransferState::kStartingSingle);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
    WaitForState(ep_num, TransferState::kActiveSingle);
  }
  WaitForActiveCount(ep_num, 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions2 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions2.size(), 1UL);
  EXPECT_OK(completions2[0].status);
  EXPECT_EQ(completions2[0].transfer_size, 512UL);
}

// Verifies that when a Bulk OUT scatter-gather transfer receives a short packet
// whose length aligns with the exact size of an intermediate TRB (residual == 0
// with TRB_SPR set), UserEpCompleteTransfers still fast-forwards the FIFO past
// trailing TRBs of the request, clears TRB_HWO, and allows subsequent transfers
// to execute cleanly.
TEST_P(Dwc3EndpointsTest, ScatterGatherBulkOutShortPacketOnTrbBoundaryFastForwardsFifo) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  const uint8_t ep_address = 0x02;  // OUT endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  frequest::BufferRegion region1;
  region1.vmo_id(1);
  region1.offset(0);
  region1.size(200);

  frequest::BufferRegion region2;
  region2.vmo_id(2);
  region2.offset(0);
  region2.size(312);

  std::vector<frequest::BufferRegion> regions;
  regions.reserve(2);
  regions.push_back(std::move(region1));
  regions.push_back(std::move(region2));

  frequest::Request req;
  req.data(std::move(regions));
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
  req.short_(false);

  std::vector<frequest::Request> reqs;
  reqs.reserve(1);
  reqs.push_back(std::move(req));

  fit::result result = ep_client_->QueueRequests({std::move(reqs)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                              << result.error_value().FormatDescription();

  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);
  WaitForActiveCount(ep_num, 1u);

  dwc3_trb_t* trb1 = nullptr;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
    dwc3_trb_t* fifo_base = uep.fifo.current_read() - uep.fifo.ReadOffset();
    trb1 = fifo_base + ((uep.fifo.ReadOffset() + 1) % uep.fifo.TotalSlots());
    EXPECT_NE(trb1->control & TRB_HWO, 0u);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_active_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_active_state);

  // Simulate a 200-byte short packet that fills TRB 0 completely (residual = 0,
  // TRB_SPR set).
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num, /*residual=*/0, /*spr=*/true);
    } else {
      TriggerEpTransferComplete(drv, ep_num, /*residual=*/0, /*spr=*/true);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions1 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions1.size(), 1UL);
  EXPECT_OK(completions1[0].status);
  EXPECT_EQ(completions1[0].transfer_size, 200UL);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_EQ(trb1->control & TRB_HWO, 0u);
  });

  // Queue and complete a subsequent 512-byte Bulk OUT request.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  if (!enqueue_many) {
    WaitForState(ep_num, TransferState::kStartingSingle);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
    WaitForState(ep_num, TransferState::kActiveSingle);
  }
  WaitForActiveCount(ep_num, 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions2 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions2.size(), 1UL);
  EXPECT_OK(completions2[0].status);
  EXPECT_EQ(completions2[0].transfer_size, 512UL);
}

// Verifies that a scatter-gather request requiring more TRBs than the total
// FIFO capacity (TotalSlots() - 1 = 254) is immediately rejected with
// ZX_ERR_OUT_OF_RANGE and popped from queued_reqs without wedging subsequent
// requests.
TEST_P(Dwc3EndpointsTest, ScatterGatherRejectsRequestExceedingTotalFifoCapacity) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  const uint8_t ep_address = 0x82;  // IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a request with 255 regions (requiring 255 TRBs > TotalSlots() - 1).
  std::vector<frequest::BufferRegion> regions;
  regions.reserve(255);
  for (size_t i = 0; i < 255; ++i) {
    frequest::BufferRegion region;
    region.vmo_id(1);
    region.offset(0);
    region.size(512);
    regions.push_back(std::move(region));
  }

  frequest::Request req;
  req.data(std::move(regions));
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
  req.short_(false);

  std::vector<frequest::Request> reqs;
  reqs.reserve(1);
  reqs.push_back(std::move(req));

  fit::result result = ep_client_->QueueRequests({std::move(reqs)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                              << result.error_value().FormatDescription();
  dut_.runtime().RunUntilIdle();

  std::vector<CompletionResult> completions1 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions1.size(), 1UL);
  EXPECT_EQ(completions1[0].status, ZX_ERR_OUT_OF_RANGE);
  EXPECT_EQ(completions1[0].transfer_size, 0UL);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.server->queued_reqs.empty());
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
  });

  // Verify that the endpoint is not wedged by queueing and completing a valid
  // 512B request.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);
  WaitForActiveCount(ep_num, 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_active_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_active_state);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions2 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions2.size(), 1UL);
  EXPECT_OK(completions2[0].status);
  EXPECT_EQ(completions2[0].transfer_size, 512UL);
}

// Verifies that zero-length requests on OUT (Host-to-Device) endpoints are rejected with
// ZX_ERR_INVALID_ARGS to prevent hardware Babble FIFO overruns.
TEST_F(Dwc3EndpointsTestBase, RejectZeroLengthOutTransfer) {
  TriggerConnection();
  const uint8_t ep_address = 0x02;  // OUT endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  RegisterVmo(1, 4096);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue zero-length OUT transfer
  QueueRequest(1, 0, 0, fdescriptor::EndpointType::kBulk);
  dut_.runtime().RunUntilIdle();

  // 1. Verify completion status is ZX_ERR_INVALID_ARGS first (guarantees driver processed the
  // request)
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_INVALID_ARGS);

  // 2. Request should have been rejected BEFORE active_reqs or queued_reqs were populated
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });
}

// Verifies that when an early short packet terminates a multi-TRB OUT transfer, any trailing
// unexecuted TRBs are reclaimed and have TRB_HWO cleared.
TEST_P(Dwc3EndpointsTest, ReapTrailingTrbsOnShortPacket) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a 2-region scatter-gather Bulk OUT request, which generates 2 TRBs.
  {
    frequest::BufferRegion region1;
    region1.vmo_id(1);
    region1.offset(0);
    region1.size(512);

    frequest::BufferRegion region2;
    region2.vmo_id(2);
    region2.offset(0);
    region2.size(512);

    std::vector<frequest::BufferRegion> regions;
    regions.reserve(2);
    regions.push_back(std::move(region1));
    regions.push_back(std::move(region2));

    frequest::Request req;
    req.data(std::move(regions));
    req.defer_completion(false);
    req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
    req.short_(false);

    std::vector<frequest::Request> reqs;
    reqs.push_back(std::move(req));
    fit::result result = ep_client_->QueueRequests({std::move(reqs)});
    ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                                << result.error_value().FormatDescription();
  }

  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);
  WaitForActiveCount(ep_num, 1u);

  dwc3_trb_t* current_trb = nullptr;
  dwc3_trb_t* stranded_trb = nullptr;

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
    EXPECT_EQ(uep.ep.queued_trbs, 2u);
    current_trb = uep.fifo.current_read();
    dwc3_trb_t* fifo_base = current_trb - uep.fifo.ReadOffset();
    stranded_trb = fifo_base + ((uep.fifo.ReadOffset() + 1) % uep.fifo.TotalSlots());
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    // Clear ownership of the first TRB and simulate a short packet (e.g. 256 bytes residual)
    current_trb->control &= ~TRB_HWO;
    current_trb->status = TRB_BUFSIZ(256);
    EXPECT_OK(zx_cache_flush(current_trb, sizeof(*current_trb),
                             ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE));

    if (enqueue_many) {
      Dwc3TestHelper::HandleEpTransferInProgressEvent(drv, ep_num);
      uep.server->SendCompletions();
    } else {
      Dwc3TestHelper::HandleEpTransferCompleteEvent(drv, ep_num);
    }
  });
  dut_.runtime().RunUntilIdle();

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 256UL);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    // Properly flush/invalidate the stranded TRB to fetch from physical memory
    EXPECT_OK(zx_cache_flush(stranded_trb, sizeof(*stranded_trb),
                             ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE));

    // TRB_HWO must be cleared from the un-executed TRBs that were reaped back to software
    EXPECT_FALSE(stranded_trb->control & TRB_HWO);
  });
}

// Verifies that when an early short packet terminates a multi-TRB OUT transfer, any trailing
// unexecuted TRBs are reclaimed and the subsequent queued request executes and completes cleanly.
TEST_P(Dwc3EndpointsTest, ShortPacketReapsTrailingTrbsAndExecutesNextRequest) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue Request 1 (2-region scatter-gather Bulk OUT request, generating 2 TRBs)
  // and Request 2 (512B, generating 1 TRB) in a single batch.
  {
    frequest::BufferRegion region1;
    region1.vmo_id(1);
    region1.offset(0);
    region1.size(512);

    frequest::BufferRegion region2;
    region2.vmo_id(1);
    region2.offset(512);
    region2.size(512);

    std::vector<frequest::BufferRegion> regions1;
    regions1.reserve(2);
    regions1.push_back(std::move(region1));
    regions1.push_back(std::move(region2));

    frequest::Request req1;
    req1.data(std::move(regions1));
    req1.defer_completion(false);
    req1.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
    req1.short_(false);

    frequest::BufferRegion req2_region;
    req2_region.vmo_id(2);
    req2_region.offset(0);
    req2_region.size(512);

    std::vector<frequest::BufferRegion> regions2;
    regions2.push_back(std::move(req2_region));

    frequest::Request req2;
    req2.data(std::move(regions2));
    req2.defer_completion(false);
    req2.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
    req2.short_(false);

    std::vector<frequest::Request> reqs;
    reqs.reserve(2);
    reqs.push_back(std::move(req1));
    reqs.push_back(std::move(req2));
    fit::result result = ep_client_->QueueRequests({std::move(reqs)});
    ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                                << result.error_value().FormatDescription();
  }

  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);
  WaitForActiveCount(ep_num, enqueue_many ? 2u : 1u);

  dwc3_trb_t* first_trb = nullptr;
  dwc3_trb_t* stranded_trb = nullptr;
  dwc3_trb_t* second_req_trb = nullptr;

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), enqueue_many ? 3u : 2u);
    EXPECT_EQ(uep.ep.queued_trbs, enqueue_many ? 3u : 2u);
    first_trb = uep.fifo.current_read();
    dwc3_trb_t* fifo_base = first_trb - uep.fifo.ReadOffset();
    stranded_trb = fifo_base + ((uep.fifo.ReadOffset() + 1) % uep.fifo.TotalSlots());
    if (enqueue_many) {
      second_req_trb = fifo_base + ((uep.fifo.ReadOffset() + 2) % uep.fifo.TotalSlots());
    }
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  // Simulate short packet on Request 1 (256 bytes transferred).
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    first_trb->control &= ~TRB_HWO;
    first_trb->status = TRB_BUFSIZ(256);
    EXPECT_OK(zx_cache_flush(first_trb, sizeof(*first_trb),
                             ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE));

    if (enqueue_many) {
      Dwc3TestHelper::HandleEpTransferInProgressEvent(drv, ep_num);
      uep.server->SendCompletions();
    } else {
      Dwc3TestHelper::HandleEpTransferCompleteEvent(drv, ep_num);
    }
  });
  dut_.runtime().RunUntilIdle();

  // Wait for Request 1 completion.
  std::vector<CompletionResult> completions1 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions1.size(), 1UL);
  EXPECT_OK(completions1[0].status);
  EXPECT_EQ(completions1[0].transfer_size, 256UL);

  if (!enqueue_many) {
    WaitForState(ep_num, TransferState::kStartingSingle);
    dut_.RunInDriverContext(
        [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 1); });
    WaitForState(ep_num, TransferState::kActiveSingle);
    dut_.RunInDriverContext([&](Dwc3& drv) {
      auto& uep = GetUserEndpoint(drv, ep_num);
      second_req_trb = uep.fifo.current_read();
    });
  }

  // Complete Request 2 (512 bytes).
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    second_req_trb->control &= ~TRB_HWO;
    second_req_trb->status = TRB_BUFSIZ(0);
    EXPECT_OK(zx_cache_flush(second_req_trb, sizeof(*second_req_trb),
                             ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE));

    if (enqueue_many) {
      Dwc3TestHelper::HandleEpTransferInProgressEvent(drv, ep_num);
      uep.server->SendCompletions();
    } else {
      Dwc3TestHelper::HandleEpTransferCompleteEvent(drv, ep_num);
    }
  });
  dut_.runtime().RunUntilIdle();

  // Wait for Request 2 completion.
  std::vector<CompletionResult> completions2 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions2.size(), 1UL);
  EXPECT_OK(completions2[0].status);
  EXPECT_EQ(completions2[0].transfer_size, 512UL);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_OK(zx_cache_flush(stranded_trb, sizeof(*stranded_trb),
                             ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE));
    EXPECT_FALSE(stranded_trb->control & TRB_HWO);
  });
}

// Verifies that a multi-TRB OUT transfer where the host terminates with 0 bytes transferred
// reclaims all trailing TRBs and completes with ZX_OK and 0 bytes.
TEST_P(Dwc3EndpointsTest, ShortPacketZeroBytesTransferredReapsTrailingTrbs) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue Request 1 (2-region scatter-gather Bulk OUT request -> 2 TRBs).
  {
    frequest::BufferRegion region1;
    region1.vmo_id(1);
    region1.offset(0);
    region1.size(512);

    frequest::BufferRegion region2;
    region2.vmo_id(2);
    region2.offset(0);
    region2.size(512);

    std::vector<frequest::BufferRegion> regions;
    regions.reserve(2);
    regions.push_back(std::move(region1));
    regions.push_back(std::move(region2));

    frequest::Request req;
    req.data(std::move(regions));
    req.defer_completion(false);
    req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
    req.short_(false);

    std::vector<frequest::Request> reqs;
    reqs.push_back(std::move(req));
    fit::result result = ep_client_->QueueRequests({std::move(reqs)});
    ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                                << result.error_value().FormatDescription();
  }

  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);
  WaitForActiveCount(ep_num, 1u);

  dwc3_trb_t* first_trb = nullptr;
  dwc3_trb_t* stranded_trb = nullptr;

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
    EXPECT_EQ(uep.ep.queued_trbs, 2u);
    first_trb = uep.fifo.current_read();
    dwc3_trb_t* first = first_trb - uep.fifo.ReadOffset();
    stranded_trb = first + ((uep.fifo.ReadOffset() + 1) % uep.fifo.TotalSlots());
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  // Simulate 0 bytes transferred (residual = 512).
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    first_trb->control &= ~TRB_HWO;
    first_trb->status = TRB_BUFSIZ(512);
    EXPECT_OK(zx_cache_flush(first_trb, sizeof(*first_trb),
                             ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE));

    if (enqueue_many) {
      Dwc3TestHelper::HandleEpTransferInProgressEvent(drv, ep_num);
      uep.server->SendCompletions();
    } else {
      Dwc3TestHelper::HandleEpTransferCompleteEvent(drv, ep_num);
    }
  });
  dut_.runtime().RunUntilIdle();

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 0UL);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_OK(zx_cache_flush(stranded_trb, sizeof(*stranded_trb),
                             ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE));
    EXPECT_FALSE(stranded_trb->control & TRB_HWO);
  });
}

// Verifies that Bulk OUT TRBs set TRB_CSP only in ongoing multi-TRB mode and omit it in discrete
// single-transfer mode.
TEST_P(Dwc3EndpointsTest, VerifyBulkOutTrbFormatting) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;  // Bulk OUT
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);

  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_GT(uep.fifo.GetActiveCount(), 0u);
    const auto& trbs = uep.fifo.Read(uep.fifo.GetActiveCount());

    for (const auto& trb : trbs) {
      EXPECT_EQ(static_cast<bool>(trb.control & TRB_CSP), enqueue_many);
    }

    auto* fifo_base = uep.fifo.current_read() - uep.fifo.ReadOffset();
    // TrbFifo::Init decrements last_ by 1 to reserve the final slot of the buffer allocation
    // for the Link TRB, so TotalSlots() (last_ - first_) returns the number of data slots (255).
    // The Link TRB resides at index 255 (fifo_base + TotalSlots()).
    auto* link_trb = fifo_base + uep.fifo.TotalSlots();

    EXPECT_EQ(TRB_TRBCTL(link_trb->control), static_cast<uint32_t>(TRB_TRBCTL_LINK));
    EXPECT_NE(link_trb->control & TRB_CHN, 0u);
  });
}

// Tests continuous multi-request streaming on ongoing Bulk endpoints, verifying that
// TransferInProgress events safely complete individual requests in FIFO order while
// the transfer state remains kActiveOngoing.
TEST_P(Dwc3EndpointsTest, OngoingBulk_MultiRequestStreamingAndTransferInProgress) {
  const bool enqueue_many = GetParam();
  if (!enqueue_many) {
    GTEST_SKIP() << "Ongoing transfers are only applicable for enqueue_many mode.";
  }
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue 3 requests with distinct sizes (multiples of max packet size for OUT endpoints)
  // to strictly verify FIFO retirement ordering.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  QueueRequest(1, 512, 1024, fdescriptor::EndpointType::kBulk);
  QueueRequest(1, 1536, 1536, fdescriptor::EndpointType::kBulk);

  WaitForState(ep_num, TransferState::kStartingOngoing);
  WaitForQueuedCount(ep_num, 2u);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  WaitForActiveCount(ep_num, 3u);

  // Complete first request via TransferInProgress.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 2u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kActiveOngoing);
    EXPECT_EQ(uep.ep.rsrc_id, kResourceId);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
    EXPECT_EQ(uep.server->active_reqs.size(), 2u);
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });

  std::vector<CompletionResult> completions1 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions1.size(), 1u);
  EXPECT_OK(completions1[0].status);
  EXPECT_EQ(completions1[0].transfer_size, 512u);

  // Complete remaining 2 requests.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);

  std::vector<CompletionResult> completions2 = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions2.size(), 2u);
  EXPECT_OK(completions2[0].status);
  EXPECT_EQ(completions2[0].transfer_size, 1024u);
  EXPECT_OK(completions2[1].status);
  EXPECT_EQ(completions2[1].transfer_size, 1536u);

  // State remains kActiveOngoing and resource ID is preserved even when active queue drains to 0.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kActiveOngoing);
    EXPECT_EQ(uep.ep.rsrc_id, kResourceId);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });
}

// Tests that when active requests in an ongoing Bulk transfer drain to 0, subsequent requests
// are queued and updated via CmdEpUpdateTransfer without resetting to kIdle or re-starting.
// Because this driver relies on XferNotReady, Update Transfer must be issued as an acknowledged
// command (CMDACT=1) without parameters and polled until the controller clears CMDACT.
TEST_P(Dwc3EndpointsTest, OngoingBulk_ActiveQueueDrainThenRequeueWithUpdateTransfer) {
  const bool enqueue_many = GetParam();
  if (!enqueue_many) {
    GTEST_SKIP() << "Ongoing transfers are only applicable for enqueue_many mode.";
  }
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Host sends Not Ready event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  WaitForActiveCount(ep_num, 1u);

  // Drain active queue to 0.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);

  std::vector<CompletionResult> completions1 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions1.size(), 1u);
  EXPECT_OK(completions1[0].status);
  EXPECT_EQ(completions1[0].transfer_size, 512u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kActiveOngoing);
    EXPECT_EQ(uep.ep.rsrc_id, kResourceId);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });

  // Model the controller holding CMDACT set for a few reads after an acknowledged command.
  constexpr uint32_t kCmdActBusyReads = 3;
  auto probe = std::make_shared<UpdateTransferProbe>();
  auto cleanup_probe = InstallUpdateTransferProbe(ep_num, /*trb_count=*/1, kCmdActBusyReads, probe);

  // Re-queue new request while endpoint is still active.
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1u);

  ASSERT_EQ(probe->update_writes.load(), 1u);
  auto update_cmd = DEPCMD::Get(ep_num).FromValue(probe->last_update_cmd.load());
  EXPECT_EQ(update_cmd.CMDACT(), 1u);
  EXPECT_EQ(update_cmd.CMDIOC(), 0u);
  EXPECT_EQ(update_cmd.COMMANDPARAM(), kResourceId);
  // The driver polled DEPCMD until CMDACT cleared, and wrote no command parameters anywhere in the
  // requeue.
  EXPECT_EQ(probe->busy_reads_remaining.load(), 0u);
  EXPECT_GT(probe->depcmd_reads_after_update.load(), kCmdActBusyReads);
  EXPECT_EQ(probe->depcmdpar_writes.load(), 0u);

  // The request's TRB was fully written and owned by the controller when the doorbell was written.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_EQ(probe->trbs_at_doorbell.size(), 1u);
    EXPECT_EQ(TRB_BUFSIZ(probe->trbs_at_doorbell[0].status), 512u);
    ExpectTrbsCommittedAtDoorbell(*probe, uep.fifo);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kActiveOngoing);
    EXPECT_EQ(uep.ep.rsrc_id, kResourceId);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 1u);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });

  // Complete re-queued request.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);

  std::vector<CompletionResult> completions2 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions2.size(), 1u);
  EXPECT_OK(completions2[0].status);
  EXPECT_EQ(completions2[0].transfer_size, 512u);

  // Verify that the endpoint remains in kActiveOngoing with clean queues at the end.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kActiveOngoing);
    EXPECT_EQ(uep.ep.rsrc_id, kResourceId);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });
}

// A scatter-gather IN request with a trailing ZLP occupies several TRBs that straddle the end of
// the ring. When the DEPUPDXFER doorbell is written, every one of them, on both sides of the link
// TRB, must already be fully written and owned by the controller.
TEST_F(Dwc3EndpointsTestBase, OngoingBulk_UpdateTransferDoorbellSeesCommittedTrbsAcrossWrap) {
  SetEnableEnqueueManyTrbs(true);
  TriggerConnection();

  const uint8_t ep_address = 0x82;  // IN endpoint, so a short_bit request gets a trailing ZLP.
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);
  ASSERT_EQ(event_handler_.WaitForCompletions(1).size(), 1u);

  // Park the empty ring two slots before the link TRB, so the next four TRBs use the last two slots
  // and then wrap to slots 0 and 1.
  size_t total_slots = 0;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    total_slots = uep.fifo.TotalSlots();
    ASSERT_LT(uep.fifo.WriteOffset(), total_slots - 2);
    Dwc3TestHelper::AdvanceFifo(uep.fifo, total_slots - 2 - uep.fifo.WriteOffset());
    ASSERT_EQ(uep.fifo.GetActiveCount(), 0u);
    ASSERT_EQ(uep.fifo.WriteOffset(), total_slots - 2);
  });

  // Three 512-byte regions plus the ZLP for a short_bit transfer of a max-packet multiple.
  constexpr size_t kRequestTrbs = 4;
  auto probe = std::make_shared<UpdateTransferProbe>();
  auto cleanup_probe =
      InstallUpdateTransferProbe(ep_num, kRequestTrbs, /*cmdact_busy_reads=*/1, probe);
  ASSERT_EQ(probe->trb_start, total_slots - 2);

  std::vector<frequest::BufferRegion> regions;
  for (uint64_t offset : {0ul, 1024ul, 2048ul}) {
    frequest::BufferRegion region;
    region.vmo_id(1);
    region.offset(offset);
    region.size(512);
    regions.push_back(std::move(region));
  }
  frequest::Request req;
  req.data(std::move(regions));
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
  req.short_(true);
  std::vector<frequest::Request> reqs;
  reqs.push_back(std::move(req));
  ASSERT_TRUE(ep_client_->QueueRequests({std::move(reqs)}).is_ok());
  WaitForActiveCount(ep_num, 1u);

  ASSERT_EQ(probe->update_writes.load(), 1u);
  EXPECT_EQ(probe->depcmdpar_writes.load(), 0u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), kRequestTrbs);
    EXPECT_EQ(uep.fifo.WriteOffset(), kRequestTrbs - 2);

    const std::vector<dwc3_trb_t>& trbs = probe->trbs_at_doorbell;
    ASSERT_EQ(trbs.size(), kRequestTrbs);
    const uint32_t data_control = TRB_TRBCTL_NORMAL | TRB_CHN | TRB_HWO;
    const uint32_t zlp_control = TRB_TRBCTL_NORMAL | TRB_IOC | TRB_HWO;
    for (size_t i = 0; i + 1 < kRequestTrbs; i++) {
      EXPECT_EQ(trbs[i].control, data_control) << "TRB " << i;
      EXPECT_EQ(TRB_BUFSIZ(trbs[i].status), 512u) << "TRB " << i;
    }
    EXPECT_EQ(trbs[kRequestTrbs - 1].control, zlp_control);
    EXPECT_EQ(TRB_BUFSIZ(trbs[kRequestTrbs - 1].status), 0u);
    ExpectTrbsCommittedAtDoorbell(*probe, uep.fifo);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 1536u);
}

// Until DEPEVT_CMD_CMPLT for the StartTransfer supplies the transfer resource ID, a request queued
// behind the starting transfer must wait: Update Transfer has no valid resource ID to target yet.
TEST_P(Dwc3EndpointsTest, OngoingBulk_NoUpdateTransferUntilTransferStarted) {
  if (!GetParam()) {
    GTEST_SKIP() << "Ongoing transfers are only applicable for enqueue_many mode.";
  }
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingOngoing);

  auto probe = std::make_shared<UpdateTransferProbe>();
  auto cleanup_probe =
      InstallUpdateTransferProbe(ep_num, /*trb_count=*/1, /*cmdact_busy_reads=*/1, probe);

  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);
  dut_.runtime().RunUntilIdle();

  EXPECT_EQ(probe->update_writes.load(), 0u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kStartingOngoing);
    EXPECT_EQ(uep.ep.rsrc_id, Endpoint::kInvalidResourceId);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
  });

  // The transfer started: the queued request is armed and kicked with the new resource ID.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForActiveCount(ep_num, 2u);

  ASSERT_EQ(probe->update_writes.load(), 1u);
  EXPECT_EQ(DEPCMD::Get(ep_num).FromValue(probe->last_update_cmd.load()).COMMANDPARAM(),
            kResourceId);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kActiveOngoing);
    ExpectTrbsCommittedAtDoorbell(*probe, uep.fifo);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2u);
  EXPECT_OK(completions[0].status);
  EXPECT_OK(completions[1].status);
}

// An Update Transfer whose CMDACT never clears is counted as a command failure, and later kicks
// must not overwrite DEPCMD while that command may still be executing. A bus reset then ends the
// transfer, returns the requests and leaves the endpoint usable again.
TEST_P(Dwc3EndpointsTest, OngoingBulk_UpdateTransferTimeoutIsCountedAndNotOverwritten) {
  if (!GetParam()) {
    GTEST_SKIP() << "Ongoing transfers are only applicable for enqueue_many mode.";
  }
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);
  ASSERT_EQ(event_handler_.WaitForCompletions(1).size(), 1u);

  const uint64_t timeouts_before = dut_.RunInDriverContext<uint64_t>(
      [](Dwc3& drv) { return Dwc3TestHelper::GetCmdActTimeouts(drv); });

  // Make DEPCMD(ep_num) read back whatever was last written, so CMDACT stays set after the Update
  // Transfer and WaitForCmdAct() times out.
  auto depcmd_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto update_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto end_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep_depcmd_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_ep_depcmd = DeferClearDepcmdCallbacks(ep_num);
  auto install_depcmd = [&](bool cmdact_stuck) {
    dut_.RunInEnvironmentTypeContext([ep_num, cmdact_stuck, depcmd_writes, update_writes,
                                      end_writes, ep_depcmd_val](Environment& env) {
      auto& ep_depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
      if (cmdact_stuck) {
        ep_depcmd.SetReadCallback([ep_depcmd_val]() -> uint64_t { return ep_depcmd_val->load(); });
      } else {
        ep_depcmd.SetReadCallback([]() -> uint64_t { return 0; });
      }
      ep_depcmd.SetWriteCallback(
          [ep_num, depcmd_writes, update_writes, end_writes, ep_depcmd_val](uint64_t val) {
            ep_depcmd_val->store(static_cast<uint32_t>(val));
            depcmd_writes->fetch_add(1);
            const uint32_t cmd_type =
                DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val)).CMDTYP();
            if (cmd_type == DEPCMD::DEPUPDXFER) {
              update_writes->fetch_add(1);
            } else if (cmd_type == DEPCMD::DEPENDXFER) {
              end_writes->fetch_add(1);
            }
          });
    });
  };
  install_depcmd(/*cmdact_stuck=*/true);

  // The kick times out: it is counted on the endpoint and in the CMDACT timeout metric.
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1u);
  EXPECT_EQ(update_writes->load(), 1u);
  EXPECT_EQ(depcmd_writes->load(), 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.command_failures, 1u);
    EXPECT_EQ(Dwc3TestHelper::GetCmdActTimeouts(drv), timeouts_before + 1);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kActiveOngoing);
  });

  // CMDACT is still set, so the next kick is not written to DEPCMD; it fails without another wait.
  QueueRequest(1, 1024, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 2u);
  EXPECT_EQ(depcmd_writes->load(), 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.command_failures, 2u);
    EXPECT_EQ(Dwc3TestHelper::GetCmdActTimeouts(drv), timeouts_before + 1);
  });

  // A bus reset ends the transfer in software and returns both requests. Because CMDACT is still
  // set, CmdEpEndTransfer() skips writing DEPENDXFER, increments command_failures to 3 without
  // adding another CMDACT timeout, and marks deferred pinned VMOs for retention.
  dut_.RunInDriverContext([](Dwc3& drv) { Dwc3TestHelper::HandleResetEvent(drv); });
  dut_.runtime().RunUntilIdle();
  EXPECT_EQ(end_writes->load(), 0u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, ep_num));
    EXPECT_EQ(GetUserEndpoint(drv, ep_num).ep.command_failures, 3u);
    EXPECT_EQ(Dwc3TestHelper::GetCmdActTimeouts(drv), timeouts_before + 1);
    EXPECT_TRUE(GetUserEndpoint(drv, ep_num).ep.dma_quiesce_uncertain);
  });
  std::vector<CompletionResult> reset_completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(reset_completions.size(), 2u);
  EXPECT_EQ(reset_completions[0].status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(reset_completions[1].status, ZX_ERR_IO_NOT_PRESENT);

  // Commands complete normally again; after re-configuration, kicks succeed and are not counted.
  install_depcmd(/*cmdact_stuck=*/false);
  ASSERT_NO_FATAL_FAILURE(ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512));
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 2u);
  EXPECT_EQ(update_writes->load(), 2u);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { EXPECT_EQ(GetUserEndpoint(drv, ep_num).ep.command_failures, 3u); });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2u);
  EXPECT_OK(completions[0].status);
  EXPECT_OK(completions[1].status);
}

// Verifies that StopController halts active transfers and disables DALEPENA while the controller is
// still running, before ResetHw (CSFTRST) resets the core.
TEST_P(Dwc3EndpointsTest, StopControllerResetsEndpointsBeforeResettingHardware) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  TransferState expected_starting =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_active =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_active);

  auto dctl_written = std::make_shared<std::atomic<bool>>(false);
  auto dalepena_cleared_before_dctl = std::make_shared<std::atomic<bool>>(false);
  auto dalepena_written_after_dctl = std::make_shared<std::atomic<bool>>(false);

  vbus_high_.store(false);
  auto cleanup_dctl = DeferClearDctlCallback();
  SetDctlCallback([dctl_written]() { dctl_written->store(true); });

  dut_.RunInEnvironmentTypeContext([dctl_written, dalepena_cleared_before_dctl,
                                    dalepena_written_after_dctl, ep_num](Environment& env) {
    auto& dalepena = env.reg_region()[DALEPENA::Get().addr()];
    dalepena.SetWriteCallback([dctl_written, dalepena_cleared_before_dctl,
                               dalepena_written_after_dctl, ep_num](uint64_t val_raw) {
      uint32_t val = static_cast<uint32_t>(val_raw);
      if (dctl_written->load()) {
        dalepena_written_after_dctl->store(true);
      } else if ((val & (1u << ep_num)) == 0) {
        dalepena_cleared_before_dctl->store(true);
      }
    });
  });

  auto cleanup_dalepena = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  fidl::WireResult stop_res = dci_->StopController();
  ASSERT_OK(stop_res.status());
  ASSERT_TRUE(stop_res.value().is_ok());

  EXPECT_TRUE(dctl_written->load());
  EXPECT_TRUE(dalepena_cleared_before_dctl->load());
  EXPECT_FALSE(dalepena_written_after_dctl->load());

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

// Verifies that if DEPEVT_XFER_COMPLETE arrives while an endpoint is in kCanceling (waiting for
// DEPENDXFER command completion), HandleEpTransferCompleteEvent harvests the completed TRB without
// clobbering transfer_state to kIdle or starting queued requests before HandleEpTransferEndedEvent.
TEST_P(Dwc3EndpointsTest,
       TransferCompleteDuringCancelingPreservesCancelingStateUntilTransferEnded) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  TransferState expected_starting =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_active =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_active);

  auto dalepena_disabled = std::make_shared<std::atomic<bool>>(false);
  dut_.RunInEnvironmentTypeContext([dalepena_disabled, ep_num](Environment& env) {
    env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback(
        [dalepena_disabled, ep_num](uint64_t val_raw) {
          if ((static_cast<uint32_t>(val_raw) & (1u << ep_num)) == 0) {
            dalepena_disabled->store(true);
          }
        });
  });
  auto cleanup_dalepena = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  // Disable endpoint so it enters kCanceling while DEPENDXFER is in flight.
  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto disable_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce([disable_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        disable_done->Signal();
      });
  WaitForState(ep_num, TransferState::kCanceling);
  WaitForHardwareIdleCallback(ep_num);
  EXPECT_FALSE(dalepena_disabled->load());

  // Simulate DEPEVT_XFER_COMPLETE arriving in the event ring right before DEPEVT_CMD_CMPLT.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    dwc3_trb_t* trb = uep.fifo.current_read();
    trb->control &= ~TRB_HWO;
    trb->status = TRB_BUFSIZ(0);
    Dwc3TestHelper::HandleEpTransferCompleteEvent(drv, ep_num);
    uep.server->SendCompletions();

    // Endpoint must remain in kCanceling until HandleEpTransferEndedEvent arrives.
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 512u);

  // Now deliver the DEPENDXFER command completion event.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return disable_done->signaled(); });
  WaitForState(ep_num, TransferState::kIdle);
  EXPECT_TRUE(dalepena_disabled->load());
}

TEST_P(Dwc3EndpointsTest, ConfigureEndpointWhileCancelingWaitsForTransferEnded) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  // DisableEndpoint places the endpoint into kCanceling with enabled == false.
  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto disable_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce([disable_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        disable_done->Signal();
      });
  WaitForState(ep_num, TransferState::kCanceling);
  WaitForHardwareIdleCallback(ep_num);

  // Issue ConfigureEndpoint while DEPEVT_CMD_CMPLT (HandleEpTransferEndedEvent) is still in flight.
  // ConfigureEndpoint must wait for the in-flight cancellation to complete before re-initializing
  // the TRB FIFO and enabling the endpoint.
  fdescriptor::wire::UsbEndpointDescriptor desc{
      .b_length = sizeof(fdescriptor::wire::UsbEndpointDescriptor),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = ep_address,
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
      .b_interval = 0,
  };
  auto configure_done = std::make_shared<libsync::Completion>();
  async_dci->ConfigureEndpoint(desc, {}).ThenExactlyOnce(
      [configure_done](fidl::WireUnownedResult<fdci::UsbDci::ConfigureEndpoint>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        configure_done->Signal();
      });

  // Wait until ConfigureEndpoint has registered its on_idle_callbacks continuation.
  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<bool>([&](Dwc3& drv) {
      auto& uep = GetUserEndpoint(drv, ep_num);
      return !uep.on_idle_callbacks.empty();
    });
  });
  EXPECT_FALSE(disable_done->signaled());
  EXPECT_FALSE(configure_done->signaled());
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_FALSE(uep.ep.enabled);
  });

  // Deliver the DEPENDXFER completion event; this completes the canceled request and unblocks
  // ConfigureEndpoint.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return disable_done->signaled() && configure_done->signaled(); });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_TRUE(uep.ep.enabled);
  });
}

TEST_P(Dwc3EndpointsTest, RemoveRequestsWhileCancelingDrainsAndIgnoresStaleTransferEnded) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  // DisableEndpoint places the endpoint into kCanceling with enabled == false.
  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto disable1_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce(
          [disable1_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            disable1_done->Signal();
          });
  WaitForState(ep_num, TransferState::kCanceling);
  WaitForHardwareIdleCallback(ep_num);

  // Teardown (RemoveRequests, as run by StopActiveTransfers()) reaches the endpoint before
  // DEPEVT_CMD_CMPLT arrives; this returns the request immediately and increments
  // stale_cancels_to_ignore while keeping DisableEndpoint parked until the stale cancel completes.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    Dwc3TestHelper::RemoveRequests(drv, uep, ZX_ERR_IO_NOT_PRESENT);
    Dwc3TestHelper::EpReset(drv, uep.ep);
  });
  dut_.runtime().RunUntilIdle();
  EXPECT_FALSE(disable1_done->signaled());

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
  WaitForState(ep_num, TransferState::kIdle);

  // Re-configure the endpoint and start a new transfer, then begin canceling it BEFORE the stale
  // DEPEVT_CMD_CMPLT from the prior cancellation arrives.
  fdescriptor::wire::UsbEndpointDescriptor desc{
      .b_length = sizeof(fdescriptor::wire::UsbEndpointDescriptor),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = ep_address,
      .bm_attributes = static_cast<uint8_t>(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
      .b_interval = 0,
  };
  fidl::WireResult config_res = dci_->ConfigureEndpoint(desc, {});
  ASSERT_OK(config_res.status());
  ASSERT_TRUE(config_res.value().is_ok());

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();
  QueueRequest(2, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 1); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  auto disable2_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce(
          [disable2_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            disable2_done->Signal();
          });
  WaitForState(ep_num, TransferState::kCanceling);
  WaitForHardwareIdleCallback(ep_num, 2);

  // The first DEPEVT_CMD_CMPLT is the stale event from the old cancellation and must be ignored via
  // stale_cancels_to_ignore, leaving the new cancellation in kCanceling.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
  });
  dut_.runtime().RunUntilIdle();
  EXPECT_FALSE(disable1_done->signaled());
  EXPECT_FALSE(disable2_done->signaled());

  // The second DEPEVT_CMD_CMPLT completes the new cancellation.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_FALSE(uep.ep.enabled);

    // Also verify EpReset when power_on_ is false clears software flags.
    Dwc3TestHelper::SetPowerOn(drv, false);
    uep.ep.stalled = true;
    uep.ep.got_not_ready = true;
    Dwc3TestHelper::EpReset(drv, uep.ep);
    EXPECT_FALSE(uep.ep.enabled);
    EXPECT_FALSE(uep.ep.stalled);
    EXPECT_FALSE(uep.ep.got_not_ready);
    Dwc3TestHelper::SetPowerOn(drv, true);
  });
  dut_.runtime().RunUntil([&] { return disable1_done->signaled() && disable2_done->signaled(); });

  std::vector<CompletionResult> completions2 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions2.size(), 1u);
  EXPECT_EQ(completions2[0].status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_P(Dwc3EndpointsTest, HandleResetEventWhileActiveKeepsEp0EnabledWhileUserEndpointCancels) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  // Trigger HandleResetEvent while ep_num is actively transferring. EP0 stays enabled and armed
  // immediately without waiting for user endpoints to finish canceling.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleResetEvent(drv);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
  });

  // Once DEPEVT_CMD_CMPLT arrives for ep_num, it transitions to kIdle and completes its request
  // while EP0 remains enabled.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_P(Dwc3EndpointsTest, HandleResetEventWhenEndTransferTimesOutDrainsActiveRequestsAndStartsEp0) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  // Simulate DEPCMD on ep_num timing out with CMDACT (bit 10) stuck at 1 during HandleResetEvent,
  // while EP0 (0 and 1) commands succeed normally.
  auto ep_depcmd_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep_depcmd_val = std::make_shared<std::atomic<uint32_t>>(0);
  const uint32_t initial_dalepena = (1u << 0u) | (1u << 1u) | (1u << ep_num);
  auto dalepena_val = std::make_shared<std::atomic<uint32_t>>(initial_dalepena);
  auto ep_dalepena_disabled = std::make_shared<std::atomic<bool>>(false);
  dut_.RunInEnvironmentTypeContext([ep_num, ep_depcmd_writes, ep_depcmd_val, dalepena_val,
                                    ep_dalepena_disabled](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    reg.SetReadCallback([ep_depcmd_val]() -> uint64_t { return ep_depcmd_val->load(); });
    reg.SetWriteCallback([ep_depcmd_writes, ep_depcmd_val](uint64_t val) {
      ep_depcmd_writes->fetch_add(1);
      ep_depcmd_val->store(static_cast<uint32_t>(val));
    });
    auto& dalepena_reg = env.reg_region()[DALEPENA::Get().addr()];
    dalepena_reg.SetReadCallback([dalepena_val]() -> uint64_t { return dalepena_val->load(); });
    dalepena_reg.SetWriteCallback(
        [ep_num, ep_depcmd_writes, dalepena_val, ep_dalepena_disabled](uint64_t v) {
          uint32_t val = static_cast<uint32_t>(v);
          dalepena_val->store(val);
          if (ep_depcmd_writes->load() > 0 && (val & (1u << ep_num)) == 0) {
            ep_dalepena_disabled->store(true);
          }
        });
  });
  auto cleanup_depcmd = fit::defer([this, ep_num]() {
    dut_.RunInEnvironmentTypeContext([ep_num](Environment& env) {
      auto& reg = env.reg_region()[DEPCMD::Get(ep_num).addr()];
      reg.SetReadCallback([]() -> uint64_t { return 0; });
      reg.SetWriteCallback([](uint64_t) {});
      env.reg_region()[DALEPENA::Get().addr()].SetReadCallback([]() -> uint64_t { return 0; });
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  // Trigger HandleResetEvent while DEPCMD(ep_num).CMDACT stays stuck at 1.
  dut_.RunInDriverContext([](Dwc3& drv) { Dwc3TestHelper::HandleResetEvent(drv); });
  dut_.runtime().RunUntilIdle();

  // DALEPENA must not be cleared for ep_num while DEPCMD(ep_num).CMDACT is stuck at 1,
  // ep_num must immediately transition to kIdle and drain its active request in software,
  // and Ep0Start() must still proceed normally and enable EP0 (endpoints 0 and 1).
  EXPECT_EQ(ep_depcmd_writes->load(), 1u);
  EXPECT_FALSE(ep_dalepena_disabled->load());
  dut_.RunInDriverContext([ep_num](Dwc3& drv) {
    ASSERT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

// No UsbDciInterface is bound here, so there is no usb-peripheral to unconfigure the function
// owning ep_num: the disconnect must fall back to ending the transfer synchronously
// (StopActiveTransfers()) before the core is reset, and must still return the request.
TEST_P(Dwc3EndpointsTest, DisconnectWithoutDciEndsLeftoverTransferSynchronouslyAndClearsDalepena) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  auto ep_depcmd_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep_depcmd_last_val = std::make_shared<std::atomic<uint32_t>>(0);
  const uint32_t initial_dalepena = (1u << 0u) | (1u << 1u) | (1u << ep_num);
  auto dalepena_val = std::make_shared<std::atomic<uint32_t>>(initial_dalepena);
  auto ep_dalepena_disabled_after_end_transfer = std::make_shared<std::atomic<bool>>(false);
  dut_.RunInEnvironmentTypeContext([ep_num, ep_depcmd_writes, ep_depcmd_last_val, dalepena_val,
                                    ep_dalepena_disabled_after_end_transfer](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    reg.SetReadCallback([]() -> uint64_t { return 0; });
    reg.SetWriteCallback([ep_depcmd_writes, ep_depcmd_last_val](uint64_t val) {
      ep_depcmd_writes->fetch_add(1);
      ep_depcmd_last_val->store(static_cast<uint32_t>(val));
    });
    auto& dalepena_reg = env.reg_region()[DALEPENA::Get().addr()];
    dalepena_reg.SetReadCallback([dalepena_val]() -> uint64_t { return dalepena_val->load(); });
    dalepena_reg.SetWriteCallback([ep_num, ep_depcmd_writes, dalepena_val,
                                   ep_dalepena_disabled_after_end_transfer](uint64_t v) {
      uint32_t val = static_cast<uint32_t>(v);
      dalepena_val->store(val);
      if (ep_depcmd_writes->load() > 0 && (val & (1u << ep_num)) == 0) {
        ep_dalepena_disabled_after_end_transfer->store(true);
      }
    });
  });
  auto cleanup_depcmd = fit::defer([this, ep_num]() {
    dut_.RunInEnvironmentTypeContext([ep_num](Environment& env) {
      auto& reg = env.reg_region()[DEPCMD::Get(ep_num).addr()];
      reg.SetReadCallback([]() -> uint64_t { return 0; });
      reg.SetWriteCallback([](uint64_t) {});
      env.reg_region()[DALEPENA::Get().addr()].SetReadCallback([]() -> uint64_t { return 0; });
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  // Trigger disconnect while ep_num is actively transferring.
  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().TriggerConnection(false); });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  // Verify DEPCMD::DEPENDXFER was issued synchronously (CMDIOC == 0) and DALEPENA bit was
  // cleared immediately while power_on_ was still true.
  EXPECT_EQ(ep_depcmd_writes->load(), 1u);
  auto depcmd = DEPCMD::Get(ep_num).FromValue(ep_depcmd_last_val->load());
  EXPECT_EQ(depcmd.CMDTYP(), DEPCMD::DEPENDXFER);
  EXPECT_EQ(depcmd.CMDIOC(), 0u);
  EXPECT_TRUE(ep_dalepena_disabled_after_end_transfer->load());

  dut_.RunInDriverContext([ep_num](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, ep_num));
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

// Cable unplug with usb-peripheral bound while the function driver's endpoint is still
// transferring. The link is already gone, so dwc3 ends the transfer synchronously (DEPENDXFER with
// CMDIOC=0), returns the request and resets the core *before* asking usb-peripheral to disconnect.
// The core stays powered for that drain but is_active() is false, so the function driver's
// CancelAll and DisableEndpoint complete immediately against the idle endpoint instead of waiting
// for an event the dead link can no longer deliver. Only once SetConnected(false) completes is the
// core powered down, the PHY told and the connection watcher re-armed.
TEST_P(Dwc3EndpointsTest, DisconnectEndsTransferBeforeDciDrainAndCancelAllRepliesImmediately) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  // Stand in for usb-peripheral: hold SetConnected(false) until the test releases it.
  FakeUsbDciInterface fake_dci;
  fake_dci.SetDeferSetConnectedFalse(true);
  libsync::Completion set_connected_false_received;
  fake_dci.SetSetConnectedCallback([&](bool connected) {
    if (!connected) {
      set_connected_false_received.Signal();
    }
  });
  std::optional<fidl::ServerBindingRef<fdci::UsbDciInterface>> dci_binding;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto [client_end, server_end] = fidl::Endpoints<fdci::UsbDciInterface>::Create();
    dci_binding = fidl::BindServer(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                   std::move(server_end), &fake_dci);
    Dwc3TestHelper::BindDciInterface(drv, std::move(client_end));
  });
  auto unbind_dci = fit::defer([&]() {
    dut_.RunInDriverContext([&](Dwc3& drv) { dci_binding->Unbind(); });
    dut_.runtime().RunUntilIdle();
  });

  // Observe DEPENDXFER commands on ep_num and core soft resets.
  auto end_transfer_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto end_transfer_last_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto reset_count = std::make_shared<std::atomic<uint32_t>>(0);
  dut_.RunInEnvironmentTypeContext(
      [this, ep_num, end_transfer_writes, end_transfer_last_val, reset_count](Environment& env) {
        auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
        depcmd.SetReadCallback([]() -> uint64_t { return 0; });
        depcmd.SetWriteCallback([ep_num, end_transfer_writes, end_transfer_last_val](uint64_t val) {
          if (DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val)).CMDTYP() ==
              DEPCMD::DEPENDXFER) {
            end_transfer_writes->fetch_add(1);
            end_transfer_last_val->store(static_cast<uint32_t>(val));
          }
        });
        env.reg_region()[DCTL::Get().addr()].SetWriteCallback([this, reset_count](uint64_t val) {
          if (DCTL::Get().FromValue(static_cast<uint32_t>(val)).CSFTRST() == 1) {
            reset_count->fetch_add(1);
          }
          Write_DCTL(static_cast<uint32_t>(val));
        });
      });
  auto restore_regs = fit::defer([this, ep_num]() {
    dut_.RunInEnvironmentTypeContext([this, ep_num](Environment& env) {
      auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
      depcmd.SetReadCallback([]() -> uint64_t { return 0; });
      depcmd.SetWriteCallback([](uint64_t) {});
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });

  size_t disconnected_reports_before = 0;
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    disconnected_reports_before = env.usb_phy().disconnected_reports();
    env.usb_phy().completion()->Reset();
  });

  // Unplug: the PHY reports disconnected.
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().TriggerConnection(false); });
  dut_.runtime().RunUntilIdle();
  ASSERT_TRUE(dut_.runtime().RunWithTimeoutOrUntil(
      [&]() { return set_connected_false_received.signaled(); }, zx::duration::infinite()));
  dut_.runtime().RunUntilIdle();
  ASSERT_TRUE(fake_dci.has_deferred_set_connected());

  // Before usb-peripheral was even asked, the transfer was ended synchronously (CMDIOC=0), the
  // request returned and -- without an external reset controller -- the core soft-reset. The core
  // stays powered for the drain, but is_active() is false; the PHY has not been told and the
  // watcher has not been re-armed.
  EXPECT_EQ(end_transfer_writes->load(), 1u);
  EXPECT_EQ(DEPCMD::Get(ep_num).FromValue(end_transfer_last_val->load()).CMDIOC(), 0u);
  EXPECT_EQ(reset_count->load(), 1u);
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsActive(drv));
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, ep_num));
  });
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.usb_phy().disconnected_reports(), disconnected_reports_before);
    EXPECT_FALSE(env.usb_phy().has_completer());
  });

  // The function driver unconfigures during the drain: CancelAll replies at once instead of
  // parking in cancel_completers, DisableEndpoint succeeds, and no further DEPENDXFER is issued.
  auto cancel_replied = std::make_shared<std::atomic<bool>>(false);
  auto cancel_ok = std::make_shared<std::atomic<bool>>(false);
  ep_client_->CancelAll().Then(
      [cancel_replied, cancel_ok](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        cancel_ok->store(res.is_ok());
        cancel_replied->store(true);
      });
  ASSERT_TRUE(dut_.runtime().RunWithTimeoutOrUntil([&]() { return cancel_replied->load(); },
                                                   zx::duration::infinite()));
  EXPECT_TRUE(cancel_ok->load());
  fidl::WireResult disable_res = dci_->DisableEndpoint(ep_address);
  ASSERT_OK(disable_res.status());
  EXPECT_TRUE(disable_res.value().is_ok());
  EXPECT_EQ(end_transfer_writes->load(), 1u);
  EXPECT_EQ(reset_count->load(), 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_TRUE(uep.server.has_value());
    EXPECT_TRUE(uep.server->cancel_completers.empty());
  });

  // usb-peripheral is done: the core is powered down, the connection lease released, and only
  // then is the PHY told and the hanging get re-armed.
  dut_.RunInDriverContext([&](Dwc3& drv) { fake_dci.CompleteDeferredSetConnected(ZX_OK); });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  EXPECT_EQ(end_transfer_writes->load(), 1u);
  EXPECT_EQ(reset_count->load(), 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, ep_num));
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
  });
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.usb_phy().disconnected_reports(), disconnected_reports_before + 1);
  });
}

// Cable unplug while a DEPSTRTXFER is still in flight (kStartingSingle / kStartingOngoing, no
// resource id yet). There is nothing to end in hardware: the request is returned right away and
// the stale start is recorded, then cleared again by StopEvents() since the event ring is stopped
// and the core reset before the start event could ever be consumed. The function driver's
// CancelAll / DisableEndpoint during the drain still reply immediately, and -- the part that would
// hang if the stale count leaked -- the endpoint can be configured again on the next connection.
TEST_P(Dwc3EndpointsTest, DisconnectWhileStartingReturnsRequestAndClearsStaleStartForReconnect) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a request but never deliver DEPEVT_XFER_STARTED: the endpoint stays in kStarting*.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);

  FakeUsbDciInterface fake_dci;
  fake_dci.SetDeferSetConnectedFalse(true);
  libsync::Completion set_connected_false_received;
  fake_dci.SetSetConnectedCallback([&](bool connected) {
    if (!connected) {
      set_connected_false_received.Signal();
    }
  });
  std::optional<fidl::ServerBindingRef<fdci::UsbDciInterface>> dci_binding;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto [client_end, server_end] = fidl::Endpoints<fdci::UsbDciInterface>::Create();
    dci_binding = fidl::BindServer(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                   std::move(server_end), &fake_dci);
    Dwc3TestHelper::BindDciInterface(drv, std::move(client_end));
  });
  auto unbind_dci = fit::defer([&]() {
    dut_.RunInDriverContext([&](Dwc3& drv) { dci_binding->Unbind(); });
    dut_.runtime().RunUntilIdle();
  });

  auto end_transfer_writes = std::make_shared<std::atomic<uint32_t>>(0);
  dut_.RunInEnvironmentTypeContext([ep_num, end_transfer_writes](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    depcmd.SetReadCallback([]() -> uint64_t { return 0; });
    depcmd.SetWriteCallback([ep_num, end_transfer_writes](uint64_t val) {
      if (DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val)).CMDTYP() ==
          DEPCMD::DEPENDXFER) {
        end_transfer_writes->fetch_add(1);
      }
    });
  });
  auto restore_regs = fit::defer([this, ep_num]() {
    dut_.RunInEnvironmentTypeContext([ep_num](Environment& env) {
      auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
      depcmd.SetReadCallback([]() -> uint64_t { return 0; });
      depcmd.SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().TriggerConnection(false); });
  dut_.runtime().RunUntilIdle();
  ASSERT_TRUE(dut_.runtime().RunWithTimeoutOrUntil(
      [&]() { return set_connected_false_received.signaled(); }, zx::duration::infinite()));
  dut_.runtime().RunUntilIdle();
  ASSERT_TRUE(fake_dci.has_deferred_set_connected());

  // No resource id, so no DEPENDXFER: the request is simply returned, the endpoint is idle and
  // disabled, and the stale start recorded by RemoveRequests() has already been cleared by
  // StopEvents().
  EXPECT_EQ(end_transfer_writes->load(), 0u);
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsActive(drv));
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, ep_num));
    EXPECT_EQ(GetUserEndpoint(drv, ep_num).ep.stale_starts_to_end, 0u);
  });

  // The function driver unconfigures during the drain without waiting for any event.
  auto cancel_replied = std::make_shared<std::atomic<bool>>(false);
  auto cancel_ok = std::make_shared<std::atomic<bool>>(false);
  ep_client_->CancelAll().Then(
      [cancel_replied, cancel_ok](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        cancel_ok->store(res.is_ok());
        cancel_replied->store(true);
      });
  ASSERT_TRUE(dut_.runtime().RunWithTimeoutOrUntil([&]() { return cancel_replied->load(); },
                                                   zx::duration::infinite()));
  EXPECT_TRUE(cancel_ok->load());
  fidl::WireResult disable_res = dci_->DisableEndpoint(ep_address);
  ASSERT_OK(disable_res.status());
  EXPECT_TRUE(disable_res.value().is_ok());
  EXPECT_EQ(end_transfer_writes->load(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) { fake_dci.CompleteDeferredSetConnected(ZX_OK); });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  dut_.RunInDriverContext([&](Dwc3& drv) { EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv)); });

  // Plug back in: the endpoint must be configurable again, i.e. WaitForEndpointIdle() must not
  // be left waiting on a start event that was discarded with the previous connection.
  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kSuper);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::IsActive(drv));
    EXPECT_EQ(GetUserEndpoint(drv, ep_num).ep.stale_starts_to_end, 0u);
  });
  fdescriptor::wire::UsbEndpointDescriptor ep_desc{
      .b_length = sizeof(fdescriptor::wire::UsbEndpointDescriptor),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = ep_address,
      .bm_attributes = static_cast<uint8_t>(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
      .b_interval = 0,
  };
  fdescriptor::wire::UsbSsEpCompDescriptor ss_comp_desc{
      .b_length = sizeof(fdescriptor::wire::UsbSsEpCompDescriptor),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
      .b_max_burst = 0,
      .bm_attributes = 0,
      .w_bytes_per_interval = 0,
  };
  fidl::WireResult config_res = dci_->ConfigureEndpoint(ep_desc, ss_comp_desc);
  ASSERT_OK(config_res.status());
  ASSERT_TRUE(config_res.value().is_ok()) << "ConfigureEndpoint after reconnect failed: "
                                          << zx_status_get_string(config_res.value().error_value());
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, ep_num)); });
}

// DEVT_USB_RESET while a DEPSTRTXFER is still in flight on a user endpoint (kStarting*, no
// resource id yet). The graceful cancel can only be issued once the start event delivers the
// resource id, so the endpoint goes kStarting* -> kPendingCancel -> (DEPEVT_XFER_STARTED ->
// DEPENDXFER) -> kCanceling -> (DEPEVT_CMD_CMPLT) -> kIdle. Meanwhile, EP0 remains enabled and
// armed in Setup without re-issuing DEPSTRTXFER, and any caller parked behind
// WaitForAllUserEndpointsIdle stays parked across both events until kIdle.
TEST_P(Dwc3EndpointsTest, HandleResetEventWhileStartingDefersCancelUntilStartAndKeepsEp0Enabled) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  dut_.RunInDriverContext([](Dwc3& drv) { TriggerEpTransferStarted(drv, 0, 1); });

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a request but do not deliver DEPEVT_XFER_STARTED yet.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);

  // Count DEPENDXFER on ep_num and DEPSTRTXFER on EP0 OUT from here on.
  auto end_transfer_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto end_transfer_last_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_start_transfer_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_ep_depcmd = DeferClearDepcmdCallbacks(ep_num);
  auto cleanup_ep0_depcmd = DeferClearDepcmdCallbacks(0);
  dut_.RunInEnvironmentTypeContext([ep_num, end_transfer_writes, end_transfer_last_val,
                                    ep0_start_transfer_writes](Environment& env) {
    auto& ep_depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    ep_depcmd.SetReadCallback([]() -> uint64_t { return 0; });
    ep_depcmd.SetWriteCallback([ep_num, end_transfer_writes, end_transfer_last_val](uint64_t val) {
      if (DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val)).CMDTYP() ==
          DEPCMD::DEPENDXFER) {
        end_transfer_writes->fetch_add(1);
        end_transfer_last_val->store(static_cast<uint32_t>(val));
      }
    });
    auto& ep0_depcmd = env.reg_region()[DEPCMD::Get(0).addr()];
    ep0_depcmd.SetReadCallback([]() -> uint64_t { return 0; });
    ep0_depcmd.SetWriteCallback([ep0_start_transfer_writes](uint64_t val) {
      if (DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val)).CMDTYP() == DEPCMD::DEPSTRTXFER) {
        ep0_start_transfer_writes->fetch_add(1);
      }
    });
  });

  // Bus reset: there is no resource id to end yet, so the cancel is deferred to the start event
  // while EP0 stays enabled and armed. Park an idle-barrier probe to verify
  // WaitForAllUserEndpointsIdle stays parked across both kPendingCancel and kCanceling.
  auto probe_calls = std::make_shared<std::atomic<uint32_t>>(0);
  auto probe_idle = std::make_shared<std::atomic<bool>>(false);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleResetEvent(drv);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kPendingCancel);
    EXPECT_TRUE(uep.on_idle_callbacks.empty());
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    Dwc3TestHelper::WaitForAllUserEndpointsIdle(drv, [probe_calls, probe_idle](bool idle) {
      probe_calls->fetch_add(1);
      probe_idle->store(idle);
    });
    EXPECT_EQ(uep.on_idle_callbacks.size(), 1u);
  });
  EXPECT_EQ(end_transfer_writes->load(), 0u);
  EXPECT_EQ(ep0_start_transfer_writes->load(), 0u);
  EXPECT_EQ(probe_calls->load(), 0u);
  EXPECT_EQ(event_handler_.completion_count(), 0u);

  // The start event finally delivers the resource id: the deferred cancel is issued (DEPENDXFER
  // with CMDIOC=1) and the endpoint moves to kCanceling while the idle barrier stays parked.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferStarted(drv, ep_num, kResourceId);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_EQ(uep.ep.rsrc_id, kResourceId);
    EXPECT_EQ(uep.on_idle_callbacks.size(), 1u);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
  });
  EXPECT_EQ(end_transfer_writes->load(), 1u);
  EXPECT_EQ(DEPCMD::Get(ep_num).FromValue(end_transfer_last_val->load()).CMDIOC(), 1u);
  EXPECT_EQ(ep0_start_transfer_writes->load(), 0u);
  EXPECT_EQ(probe_calls->load(), 0u);
  EXPECT_EQ(event_handler_.completion_count(), 0u);

  // DEPEVT_CMD_CMPLT for the cancel: the request is returned, the endpoint is idle, and the idle
  // barrier releases without EP0 ever having needed a restart.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_TRUE(uep.on_idle_callbacks.empty());
    EXPECT_EQ(uep.ep.stale_starts_to_end, 0u);
    EXPECT_EQ(uep.ep.stale_cancels_to_ignore, 0u);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
  });
  EXPECT_EQ(end_transfer_writes->load(), 1u);
  EXPECT_EQ(ep0_start_transfer_writes->load(), 0u);
  EXPECT_EQ(probe_calls->load(), 1u);
  EXPECT_TRUE(probe_idle->load());

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

// Defensive fallback in HandleConnectionDoneEvent() when EP0 was disabled while a user endpoint is
// still canceling: multiple DEVT_CONNECTION_DONE callbacks park behind WaitForAllUserEndpointsIdle;
// when DEPEVT_CMD_CMPLT finally arrives, the first callback starts EP0 once and applies the
// negotiated max packet size, and the second does not start EP0 a second time.
TEST_P(Dwc3EndpointsTest,
       HandleConnectionDoneEventFallbackWhileEp0DisabledWaitsForIdleAndStartsEp0Once) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  dut_.RunInDriverContext([](Dwc3& drv) { TriggerEpTransferStarted(drv, 0, 1); });

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  // Count DEPSTRTXFER on EP0 OUT (one per Ep0Start()) from here on, and have DSTS report a
  // high-speed connection so the connection-done callback shrinks EP0 MPS from 512 to 64.
  auto ep0_start_transfer_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_ep0_depcmd = DeferClearDepcmdCallbacks(0);
  auto restore_dsts = DeferClearDstsCallback();
  dut_.RunInEnvironmentTypeContext([ep0_start_transfer_writes](Environment& env) {
    auto& ep0_depcmd = env.reg_region()[DEPCMD::Get(0).addr()];
    ep0_depcmd.SetReadCallback([]() -> uint64_t { return 0; });
    ep0_depcmd.SetWriteCallback([ep0_start_transfer_writes](uint64_t val) {
      if (DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val)).CMDTYP() == DEPCMD::DEPSTRTXFER) {
        ep0_start_transfer_writes->fetch_add(1);
      }
    });
    env.reg_region()[DSTS::Get().addr()].SetReadCallback([]() -> uint32_t {
      return DSTS::Get().FromValue(0).set_CONNECTSPD(DSTS::CONNECTSPD_HIGH).reg_value();
    });
  });

  // Bus reset starts canceling ep_num; explicitly disable EP0 via Ep0Reset() to exercise the
  // defensive !ep0_.out.enabled fallback in HandleConnectionDoneEvent().
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleResetEvent(drv);
    Dwc3TestHelper::Ep0Reset(drv);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 1));
  });

  // Two connection-done events while EP0 is disabled and ep_num is still canceling: both park
  // behind WaitForAllUserEndpointsIdle, so EP0 is neither started nor reconfigured yet.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerConnectionDone(drv);
    TriggerConnectionDone(drv);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_EQ(uep.on_idle_callbacks.size(), 2u);
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0OutMaxPacketSize(drv), uint16_t{512});
    EXPECT_EQ(Dwc3TestHelper::GetEp0InMaxPacketSize(drv), uint16_t{512});
  });
  EXPECT_EQ(ep0_start_transfer_writes->load(), 0u);
  EXPECT_EQ(event_handler_.completion_count(), 0u);

  // DEPEVT_CMD_CMPLT releases both callbacks in order: EP0 is started exactly once and resized for
  // the high-speed connection.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_TRUE(uep.on_idle_callbacks.empty());
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0OutMaxPacketSize(drv), uint16_t{64});
    EXPECT_EQ(Dwc3TestHelper::GetEp0InMaxPacketSize(drv), uint16_t{64});
  });
  EXPECT_EQ(ep0_start_transfer_writes->load(), 1u);

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

// Cable unplug while a fallback Ep0Start() callback is still parked behind the idle barrier.
// QuiesceCore() -> StopActiveTransfers() must abort the barrier (idle == false) before it drains
// the canceling endpoint, so reaching kIdle during the drain does not start EP0 on a dead link, and
// the canceling endpoint is drained without a second DEPENDXFER.
TEST_P(Dwc3EndpointsTest, DisconnectWhileIdleBarrierPendingAbortsBarrierWithoutStartingEp0) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  dut_.RunInDriverContext([](Dwc3& drv) { TriggerEpTransferStarted(drv, 0, 1); });

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  auto end_transfer_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_start_transfer_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_ep_depcmd = DeferClearDepcmdCallbacks(ep_num);
  auto cleanup_ep0_depcmd = DeferClearDepcmdCallbacks(0);
  dut_.RunInEnvironmentTypeContext([ep_num, end_transfer_writes,
                                    ep0_start_transfer_writes](Environment& env) {
    auto& ep_depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    ep_depcmd.SetReadCallback([]() -> uint64_t { return 0; });
    ep_depcmd.SetWriteCallback([ep_num, end_transfer_writes](uint64_t val) {
      if (DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val)).CMDTYP() ==
          DEPCMD::DEPENDXFER) {
        end_transfer_writes->fetch_add(1);
      }
    });
    auto& ep0_depcmd = env.reg_region()[DEPCMD::Get(0).addr()];
    ep0_depcmd.SetReadCallback([]() -> uint64_t { return 0; });
    ep0_depcmd.SetWriteCallback([ep0_start_transfer_writes](uint64_t val) {
      if (DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val)).CMDTYP() == DEPCMD::DEPSTRTXFER) {
        ep0_start_transfer_writes->fetch_add(1);
      }
    });
  });

  // Bus reset puts ep_num in kCanceling (DEPENDXFER with CMDIOC=1). Disable EP0 and trigger
  // ConnectionDone so the defensive fallback parks Ep0Start() behind the idle barrier, plus park a
  // probe behind the same barrier to observe how it is released.
  auto probe_calls = std::make_shared<std::atomic<uint32_t>>(0);
  auto probe_idle = std::make_shared<std::atomic<bool>>(true);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleResetEvent(drv);
    Dwc3TestHelper::Ep0Reset(drv);
    TriggerConnectionDone(drv);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_EQ(uep.on_idle_callbacks.size(), 1u);
    Dwc3TestHelper::WaitForAllUserEndpointsIdle(drv, [probe_calls, probe_idle](bool idle) {
      probe_calls->fetch_add(1);
      probe_idle->store(idle);
    });
    EXPECT_EQ(uep.on_idle_callbacks.size(), 2u);
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 0));
  });
  EXPECT_EQ(end_transfer_writes->load(), 1u);
  EXPECT_EQ(probe_calls->load(), 0u);

  // Unplug before DEPEVT_CMD_CMPLT arrives. No UsbDciInterface is bound, so the disconnect runs to
  // completion (core reset and powered down) without a DCI drain.
  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().TriggerConnection(false); });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  // The barrier was aborted (idle == false) exactly once, EP0 was never started, the canceling
  // endpoint was drained in software (no second DEPENDXFER) and the stale cancel it recorded was
  // cleared again when events were stopped.
  EXPECT_EQ(probe_calls->load(), 1u);
  EXPECT_FALSE(probe_idle->load());
  EXPECT_EQ(ep0_start_transfer_writes->load(), 0u);
  EXPECT_EQ(end_transfer_writes->load(), 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, ep_num));
    EXPECT_TRUE(uep.on_idle_callbacks.empty());
    EXPECT_EQ(uep.ep.stale_cancels_to_ignore, 0u);
    EXPECT_EQ(uep.ep.stale_starts_to_end, 0u);
    ASSERT_TRUE(uep.server.has_value());
    EXPECT_TRUE(uep.server->cancel_completers.empty());
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

// A DEPENDXFER that times out (DEPCMD.CMDACT stuck) during DEVT_USB_RESET owes no DEPEVT_CMD_CMPLT,
// so it must not be recorded as a stale cancel. Otherwise the next real cancel on the endpoint
// would have its completion swallowed, leaving it stuck in kCanceling with the function driver's
// CancelAll parked forever. Re-configure the endpoint after the reset, run a second transfer and
// cancel it over the Endpoint protocol: its DEPEVT_CMD_CMPLT must retire the transfer and reply.
TEST_P(Dwc3EndpointsTest, CancelAllAfterEndTransferTimeoutDoesNotSwallowNextCancelCompletion) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  // Make DEPCMD(ep_num) read back whatever was last written, so CMDACT stays set and
  // WaitForCmdAct() times out on the DEPENDXFER issued by the reset.
  auto end_transfer_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto end_transfer_last_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep_depcmd_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_ep_depcmd = DeferClearDepcmdCallbacks(ep_num);
  auto install_depcmd = [&](bool cmdact_stuck) {
    dut_.RunInEnvironmentTypeContext([ep_num, cmdact_stuck, end_transfer_writes,
                                      end_transfer_last_val, ep_depcmd_val](Environment& env) {
      auto& ep_depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
      if (cmdact_stuck) {
        ep_depcmd.SetReadCallback([ep_depcmd_val]() -> uint64_t { return ep_depcmd_val->load(); });
      } else {
        ep_depcmd.SetReadCallback([]() -> uint64_t { return 0; });
      }
      ep_depcmd.SetWriteCallback(
          [ep_num, end_transfer_writes, end_transfer_last_val, ep_depcmd_val](uint64_t val) {
            ep_depcmd_val->store(static_cast<uint32_t>(val));
            if (DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val)).CMDTYP() ==
                DEPCMD::DEPENDXFER) {
              end_transfer_writes->fetch_add(1);
              end_transfer_last_val->store(static_cast<uint32_t>(val));
            }
          });
    });
  };
  install_depcmd(/*cmdact_stuck=*/true);

  // Bus reset: the DEPENDXFER times out, the endpoint is drained in software, no stale cancel is
  // recorded and EP0 starts right away.
  dut_.RunInDriverContext([](Dwc3& drv) { Dwc3TestHelper::HandleResetEvent(drv); });
  dut_.runtime().RunUntilIdle();
  EXPECT_EQ(end_transfer_writes->load(), 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, ep_num));
    EXPECT_EQ(uep.ep.stale_cancels_to_ignore, 0u);
    EXPECT_EQ(uep.ep.stale_starts_to_end, 0u);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
  });
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);

  // Commands complete normally again; the function driver re-configures the endpoint after the
  // reset and queues a new transfer.
  install_depcmd(/*cmdact_stuck=*/false);
  ASSERT_NO_FATAL_FAILURE(ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512));
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, ep_num));
    TriggerEpTransferNotReady(drv, ep_num, 0);
  });
  dut_.runtime().RunUntilIdle();
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  // A real cancel over the Endpoint protocol: DEPENDXFER with CMDIOC=1, reply parked until the
  // completion event.
  auto cancel_replied = std::make_shared<std::atomic<bool>>(false);
  auto cancel_ok = std::make_shared<std::atomic<bool>>(false);
  ep_client_->CancelAll().Then(
      [cancel_replied, cancel_ok](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        cancel_ok->store(res.is_ok());
        cancel_replied->store(true);
      });
  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_EQ(end_transfer_writes->load(), 2u);
  EXPECT_EQ(DEPCMD::Get(ep_num).FromValue(end_transfer_last_val->load()).CMDIOC(), 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_TRUE(uep.server.has_value());
    EXPECT_EQ(uep.server->cancel_completers.size(), 1u);
  });
  EXPECT_FALSE(cancel_replied->load());

  // Its DEPEVT_CMD_CMPLT must be consumed as the real cancel completion, not ignored as a stale one
  // leaked by the earlier timeout: the endpoint goes idle, the request is returned and the parked
  // CancelAll replies.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_TRUE(uep.server->cancel_completers.empty());
    EXPECT_EQ(uep.ep.stale_cancels_to_ignore, 0u);
  });
  ASSERT_TRUE(dut_.runtime().RunWithTimeoutOrUntil([&]() { return cancel_replied->load(); },
                                                   zx::duration::infinite()));
  EXPECT_TRUE(cancel_ok->load());
  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_CANCELED);
}

// usb-peripheral does not answer SetConnected(false) for longer than the drain watchdog allows.
// Nothing recovers from that yet: the stall is only reported (log + Inspect counter) while the
// drain keeps holding the core powered, the PHY untold and the watcher disarmed. Once the late
// reply does arrive the normal power-down still happens and the stall is not reported again.
TEST_F(Dwc3EndpointsTestBase, DisconnectDrainStallIsReportedAndLateReplyStillPowersDown) {
  TriggerConnection();

  FakeUsbDciInterface fake_dci;
  fake_dci.SetDeferSetConnectedFalse(true);
  libsync::Completion set_connected_false_received;
  fake_dci.SetSetConnectedCallback([&](bool connected) {
    if (!connected) {
      set_connected_false_received.Signal();
    }
  });
  std::optional<fidl::ServerBindingRef<fdci::UsbDciInterface>> dci_binding;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto [client_end, server_end] = fidl::Endpoints<fdci::UsbDciInterface>::Create();
    dci_binding = fidl::BindServer(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                   std::move(server_end), &fake_dci);
    Dwc3TestHelper::BindDciInterface(drv, std::move(client_end));
    // Make the watchdog fire almost immediately instead of after the production delay.
    Dwc3TestHelper::SetDciDisconnectDrainStallDelay(drv, zx::msec(1));
    EXPECT_EQ(Dwc3TestHelper::GetDciDisconnectStallCount(drv), 0u);
  });
  auto unbind_dci = fit::defer([&]() {
    dut_.RunInDriverContext([&](Dwc3& drv) { dci_binding->Unbind(); });
    dut_.runtime().RunUntilIdle();
  });

  size_t disconnected_reports_before = 0;
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    disconnected_reports_before = env.usb_phy().disconnected_reports();
    env.usb_phy().completion()->Reset();
  });

  // Unplug; usb-peripheral holds the reply.
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().TriggerConnection(false); });
  dut_.runtime().RunUntilIdle();
  ASSERT_TRUE(dut_.runtime().RunWithTimeoutOrUntil(
      [&]() { return set_connected_false_received.signaled(); }, zx::duration::infinite()));
  dut_.runtime().RunUntilIdle();
  ASSERT_TRUE(fake_dci.has_deferred_set_connected());

  // The watchdog reports the stall exactly once while the drain is still held.
  ASSERT_TRUE(dut_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        return dut_.RunInDriverContext<bool>(
            [](Dwc3& drv) { return Dwc3TestHelper::GetDciDisconnectStallCount(drv) == 1; });
      },
      zx::duration::infinite()));
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsActive(drv));
  });
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.usb_phy().disconnected_reports(), disconnected_reports_before);
    EXPECT_FALSE(env.usb_phy().has_completer());
  });

  // The late reply still completes the drain: core powered down, PHY told, watcher re-armed, and
  // the stall is not counted a second time.
  dut_.RunInDriverContext([&](Dwc3& drv) { fake_dci.CompleteDeferredSetConnected(ZX_OK); });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_EQ(Dwc3TestHelper::GetDciDisconnectStallCount(drv), 1u);
  });
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.usb_phy().disconnected_reports(), disconnected_reports_before + 1);
  });
}

TEST_F(Dwc3EndpointsTestBase, Ep0ResetWhileStartingSingleEndsStaleStartAndActivatesNewSetup) {
  TriggerConnection();

  // TriggerConnection() calls StartController() -> StartPeripheralMode() -> Ep0Start() ->
  // Ep0QueueSetup(), leaving EP0 OUT (ep_num = 0) in kStartingSingle waiting for its
  // DEPEVT_CMD_CMPLT(DEPSTRTXFER) event.
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kStartingSingle);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_FALSE(Dwc3TestHelper::IsFifoEmpty(drv));
  });

  // Reset and restart EP0 directly before the first DEPSTRTXFER completion arrives. Ep0Reset()
  // records the in-flight start in stale_starts_to_end, preserves `ep0_.shared_fifo` while
  // hardware is still fetching the live TRB, and Ep0Start() defers issuing the new SETUP
  // DEPSTRTXFER until the stale start completion arrives and is ended.
  dut_.RunInDriverContext([](Dwc3& drv) {
    Dwc3TestHelper::Ep0Reset(drv);
    Dwc3TestHelper::Ep0Start(drv);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kIdle);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_FALSE(Dwc3TestHelper::IsFifoEmpty(drv));
  });

  auto ep0_end_xfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_start_xfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_last_end_xfer_cmd = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_depcmd = DeferClearDepcmdCallbacks(0);
  dut_.RunInEnvironmentTypeContext(
      [ep0_end_xfer_count, ep0_start_xfer_count, ep0_last_end_xfer_cmd](Environment& env) {
        auto& reg = env.reg_region()[DEPCMD::Get(0).addr()];
        reg.SetReadCallback([]() -> uint64_t { return 0; });
        reg.SetWriteCallback(
            [ep0_end_xfer_count, ep0_start_xfer_count, ep0_last_end_xfer_cmd](uint64_t val) {
              uint32_t cmd_val = static_cast<uint32_t>(val);
              uint32_t cmd_typ = DEPCMD::Get(0).FromValue(cmd_val).CMDTYP();
              if (cmd_typ == DEPCMD::DEPENDXFER) {
                ep0_end_xfer_count->fetch_add(1);
                ep0_last_end_xfer_cmd->store(cmd_val);
              } else if (cmd_typ == DEPCMD::DEPSTRTXFER) {
                // The new SETUP DEPSTRTXFER must only be issued after the stale transfer is ended.
                EXPECT_EQ(ep0_end_xfer_count->load(), 1u);
                ep0_start_xfer_count->fetch_add(1);
              }
            });
      });

  // Deliver the stale DEPSTRTXFER completion (rsrc_id = 3) from before the reset. It must be
  // ended synchronously (CMDIOC == 0) and then start the new SETUP transfer (kStartingSingle).
  constexpr uint32_t kStaleRsrcId = 3;
  constexpr uint32_t kNewRsrcId = 4;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferStarted(drv, 0, kStaleRsrcId);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kStartingSingle);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
  });
  EXPECT_EQ(ep0_end_xfer_count->load(), 1u);
  EXPECT_EQ(ep0_start_xfer_count->load(), 1u);
  auto stale_end_cmd = DEPCMD::Get(0).FromValue(ep0_last_end_xfer_cmd->load());
  EXPECT_EQ(stale_end_cmd.COMMANDPARAM(), kStaleRsrcId);
  EXPECT_EQ(stale_end_cmd.CMDIOC(), 0u);

  // Deliver the new DEPSTRTXFER completion (rsrc_id = 4) for the post-reset SETUP transfer.
  // It must transition EP0 OUT to kActiveSingle with kNewRsrcId without issuing DEPENDXFER.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferStarted(drv, 0, kNewRsrcId);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kActiveSingle);
    EXPECT_EQ(Dwc3TestHelper::GetEpRsrcId(drv, 0), kNewRsrcId);
  });
  EXPECT_EQ(ep0_end_xfer_count->load(), 1u);
}

TEST_F(Dwc3EndpointsTestBase, HandleResetEventMidControlStartingSingleDefersRearmCleanly) {
  auto dalepena_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto track_ep0_dalepena_clear = std::make_shared<std::atomic<bool>>(false);
  auto ep0_dalepena_cleared = std::make_shared<std::atomic<bool>>(false);
  auto cleanup_dalepena = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetReadCallback([]() -> uint64_t { return 0; });
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });
  dut_.RunInEnvironmentTypeContext(
      [dalepena_val, track_ep0_dalepena_clear, ep0_dalepena_cleared](Environment& env) {
        auto& reg = env.reg_region()[DALEPENA::Get().addr()];
        reg.SetReadCallback([dalepena_val]() -> uint64_t { return dalepena_val->load(); });
        reg.SetWriteCallback(
            [dalepena_val, track_ep0_dalepena_clear, ep0_dalepena_cleared](uint64_t raw) {
              uint32_t val = static_cast<uint32_t>(raw);
              dalepena_val->store(val);
              if (track_ep0_dalepena_clear->load() && (val & 0x3u) != 0x3u) {
                ep0_dalepena_cleared->store(true);
              }
            });
      });

  TriggerConnection();
  dut_.RunInDriverContext([](Dwc3& drv) { TriggerEpTransferStarted(drv, 0, 1); });
  ASSERT_EQ(dalepena_val->load() & 0x3u, 0x3u);
  track_ep0_dalepena_clear->store(true);

  auto ep0_depstartcfg_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_out_end_xfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_out_last_end_xfer_cmd = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_out_start_xfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_in_end_xfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_in_last_end_xfer_cmd = std::make_shared<std::atomic<uint32_t>>(0);
  auto assert_ended_before_start = std::make_shared<std::atomic<bool>>(false);
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  auto cleanup_depcmd1 = DeferClearDepcmdCallbacks(1);
  dut_.RunInEnvironmentTypeContext([ep0_depstartcfg_count, ep0_out_end_xfer_count,
                                    ep0_out_last_end_xfer_cmd, ep0_out_start_xfer_count,
                                    ep0_in_end_xfer_count, ep0_in_last_end_xfer_cmd,
                                    assert_ended_before_start](Environment& env) {
    auto& reg0 = env.reg_region()[DEPCMD::Get(0).addr()];
    reg0.SetReadCallback([]() -> uint64_t { return 0; });
    reg0.SetWriteCallback([ep0_depstartcfg_count, ep0_out_end_xfer_count, ep0_out_last_end_xfer_cmd,
                           ep0_out_start_xfer_count, ep0_in_end_xfer_count,
                           assert_ended_before_start](uint64_t val) {
      uint32_t cmd_val = static_cast<uint32_t>(val);
      uint32_t cmd_typ = DEPCMD::Get(0).FromValue(cmd_val).CMDTYP();
      if (cmd_typ == DEPCMD::DEPSTARTCFG) {
        ep0_depstartcfg_count->fetch_add(1);
      } else if (cmd_typ == DEPCMD::DEPENDXFER) {
        ep0_out_end_xfer_count->fetch_add(1);
        ep0_out_last_end_xfer_cmd->store(cmd_val);
      } else if (cmd_typ == DEPCMD::DEPSTRTXFER) {
        if (assert_ended_before_start->load()) {
          EXPECT_EQ(ep0_out_end_xfer_count->load() + ep0_in_end_xfer_count->load(), 1u);
        }
        ep0_out_start_xfer_count->fetch_add(1);
      }
    });
    auto& reg1 = env.reg_region()[DEPCMD::Get(1).addr()];
    reg1.SetReadCallback([]() -> uint64_t { return 0; });
    reg1.SetWriteCallback(
        [ep0_depstartcfg_count, ep0_in_end_xfer_count, ep0_in_last_end_xfer_cmd](uint64_t val) {
          uint32_t cmd_val = static_cast<uint32_t>(val);
          uint32_t cmd_typ = DEPCMD::Get(1).FromValue(cmd_val).CMDTYP();
          if (cmd_typ == DEPCMD::DEPSTARTCFG) {
            ep0_depstartcfg_count->fetch_add(1);
          } else if (cmd_typ == DEPCMD::DEPENDXFER) {
            ep0_in_end_xfer_count->fetch_add(1);
            ep0_in_last_end_xfer_cmd->store(cmd_val);
          }
        });
  });

  // Case 1: EP0 OUT in DataOut (kStartingSingle, awaiting DEPEVT_CMD_CMPLT(DEPSTRTXFER)).
  dut_.RunInDriverContext([](Dwc3& drv) {
    fdescriptor::wire::UsbSetup data_out_setup{
        .bm_request_type = 0x40,  // Host-to-device vendor request
        .b_request = 0x01,
        .w_value = 0,
        .w_index = 0,
        .w_length = 64,
    };
    Dwc3TestHelper::SimulateSetupReceived(drv, data_out_setup);
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::DataOut);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kStartingSingle);
    EXPECT_EQ(Dwc3TestHelper::GetEpStaleStartsToEnd(drv, 0), 0u);
    EXPECT_FALSE(Dwc3TestHelper::IsFifoEmpty(drv));
  });

  ep0_depstartcfg_count->store(0);
  ep0_out_end_xfer_count->store(0);
  ep0_out_start_xfer_count->store(0);
  ep0_in_end_xfer_count->store(0);
  assert_ended_before_start->store(true);

  dut_.RunInDriverContext([](Dwc3& drv) {
    Dwc3TestHelper::HandleResetEvent(drv);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kIdle);
    EXPECT_EQ(Dwc3TestHelper::GetEpStaleStartsToEnd(drv, 0), 1u);
    EXPECT_EQ(Dwc3TestHelper::GetEpStaleStartsToEnd(drv, 1), 0u);
    EXPECT_FALSE(Dwc3TestHelper::IsFifoEmpty(drv));
  });
  EXPECT_FALSE(ep0_dalepena_cleared->load());
  EXPECT_EQ(dalepena_val->load() & 0x3u, 0x3u);
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);
  EXPECT_EQ(ep0_out_end_xfer_count->load(), 0u);
  EXPECT_EQ(ep0_out_start_xfer_count->load(), 0u);

  constexpr uint32_t kStaleOutRsrcId = 3;
  constexpr uint32_t kNewSetupRsrcId1 = 4;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferStarted(drv, 0, kStaleOutRsrcId);
    EXPECT_EQ(Dwc3TestHelper::GetEpStaleStartsToEnd(drv, 0), 0u);
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kStartingSingle);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    dwc3_trb_t* trb = Dwc3TestHelper::GetCurrentReadTrb(drv);
    ASSERT_NE(trb, nullptr);
    EXPECT_EQ(TRB_TRBCTL(trb->control), static_cast<uint32_t>(TRB_TRBCTL_SETUP));
    EXPECT_NE(trb->control & TRB_HWO, 0u);
    EXPECT_EQ(Dwc3TestHelper::GetEpQueuedTrbs(drv, 0), 1u);
  });
  EXPECT_EQ(ep0_out_end_xfer_count->load(), 1u);
  EXPECT_EQ(ep0_out_start_xfer_count->load(), 1u);
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);
  auto stale_out_end = DEPCMD::Get(0).FromValue(ep0_out_last_end_xfer_cmd->load());
  EXPECT_EQ(stale_out_end.COMMANDPARAM(), kStaleOutRsrcId);
  EXPECT_EQ(stale_out_end.CMDIOC(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferStarted(drv, 0, kNewSetupRsrcId1);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kActiveSingle);
    EXPECT_EQ(Dwc3TestHelper::GetEpRsrcId(drv, 0), kNewSetupRsrcId1);
  });
  EXPECT_EQ(ep0_out_end_xfer_count->load(), 1u);

  // Case 2: EP0 IN in Status (kStartingSingle, awaiting DEPEVT_CMD_CMPLT(DEPSTRTXFER)).
  assert_ended_before_start->store(false);
  dut_.RunInDriverContext([](Dwc3& drv) {
    fdescriptor::wire::UsbSetup set_addr_setup{
        .bm_request_type = kStandardDeviceOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetAddress),
        .w_value = 5,
        .w_index = 0,
        .w_length = 0,
    };
    Dwc3TestHelper::SimulateSetupReceived(drv, set_addr_setup);
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::WaitHost);
    Dwc3TestHelper::HandleEp0TransferNotReadyEvent(drv, 1, DEPEVT_XFER_NOT_READY_STAGE_STATUS);
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Status);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 1), TransferState::kStartingSingle);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kIdle);
    EXPECT_FALSE(Dwc3TestHelper::IsFifoEmpty(drv));
  });

  ep0_depstartcfg_count->store(0);
  ep0_out_end_xfer_count->store(0);
  ep0_out_start_xfer_count->store(0);
  ep0_in_end_xfer_count->store(0);
  assert_ended_before_start->store(true);

  dut_.RunInDriverContext([](Dwc3& drv) {
    Dwc3TestHelper::HandleResetEvent(drv);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kIdle);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 1), TransferState::kIdle);
    EXPECT_EQ(Dwc3TestHelper::GetEpStaleStartsToEnd(drv, 0), 0u);
    EXPECT_EQ(Dwc3TestHelper::GetEpStaleStartsToEnd(drv, 1), 1u);
    EXPECT_FALSE(Dwc3TestHelper::IsFifoEmpty(drv));
  });
  EXPECT_FALSE(ep0_dalepena_cleared->load());
  EXPECT_EQ(dalepena_val->load() & 0x3u, 0x3u);
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);
  EXPECT_EQ(ep0_in_end_xfer_count->load(), 0u);
  EXPECT_EQ(ep0_out_start_xfer_count->load(), 0u);

  constexpr uint32_t kStaleInRsrcId = 5;
  constexpr uint32_t kNewSetupRsrcId2 = 6;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferStarted(drv, 1, kStaleInRsrcId);
    EXPECT_EQ(Dwc3TestHelper::GetEpStaleStartsToEnd(drv, 1), 0u);
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kStartingSingle);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 1), TransferState::kIdle);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    dwc3_trb_t* trb = Dwc3TestHelper::GetCurrentReadTrb(drv);
    ASSERT_NE(trb, nullptr);
    EXPECT_EQ(TRB_TRBCTL(trb->control), static_cast<uint32_t>(TRB_TRBCTL_SETUP));
    EXPECT_NE(trb->control & TRB_HWO, 0u);
    EXPECT_EQ(Dwc3TestHelper::GetEpQueuedTrbs(drv, 0), 1u);
  });
  EXPECT_EQ(ep0_in_end_xfer_count->load(), 1u);
  EXPECT_EQ(ep0_out_start_xfer_count->load(), 1u);
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);
  auto stale_in_end = DEPCMD::Get(1).FromValue(ep0_in_last_end_xfer_cmd->load());
  EXPECT_EQ(stale_in_end.COMMANDPARAM(), kStaleInRsrcId);
  EXPECT_EQ(stale_in_end.CMDIOC(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferStarted(drv, 0, kNewSetupRsrcId2);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kActiveSingle);
    EXPECT_EQ(Dwc3TestHelper::GetEpRsrcId(drv, 0), kNewSetupRsrcId2);
  });
  EXPECT_EQ(ep0_in_end_xfer_count->load(), 1u);
  EXPECT_FALSE(ep0_dalepena_cleared->load());
}

TEST_F(Dwc3EndpointsTestBase, Ep0ResetDefersSharedFifoSkipUntilStaleStartEnds) {
  TriggerConnection();

  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kStartingSingle);
    EXPECT_FALSE(Dwc3TestHelper::IsFifoEmpty(drv));

    // Resetting EP0 while DEPSTRTXFER is still in flight must NOT retire `shared_fifo` TRBs until
    // hardware delivers DEPEVT_XFER_STARTED and `CmdEpEndTransfer` halts DMA.
    Dwc3TestHelper::Ep0Reset(drv);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kIdle);
    EXPECT_FALSE(Dwc3TestHelper::IsFifoEmpty(drv));

    TriggerEpTransferStarted(drv, 0, 3);
    EXPECT_TRUE(Dwc3TestHelper::IsFifoEmpty(drv));
  });
}

TEST_F(Dwc3EndpointsTestBase, Ep0UnexpectedTransferStartedInNonSetupEndsSynchronously) {
  TriggerConnection();

  // Place EP0 OUT into kIdle in DataOut so an incoming DEPSTRTXFER event is unexpected.
  dut_.RunInDriverContext([](Dwc3& drv) {
    Dwc3TestHelper::SetEpTransferState(drv, 0, TransferState::kIdle);
    Dwc3TestHelper::SetEp0State(drv, Dwc3TestHelper::State::DataOut);
  });

  auto ep0_end_xfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_last_end_xfer_cmd = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_depcmd = DeferClearDepcmdCallbacks(0);
  dut_.RunInEnvironmentTypeContext([ep0_end_xfer_count, ep0_last_end_xfer_cmd](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(0).addr()];
    reg.SetReadCallback([]() -> uint64_t { return 0; });
    reg.SetWriteCallback([ep0_end_xfer_count, ep0_last_end_xfer_cmd](uint64_t val) {
      uint32_t cmd_val = static_cast<uint32_t>(val);
      if (DEPCMD::Get(0).FromValue(cmd_val).CMDTYP() == DEPCMD::DEPENDXFER) {
        ep0_end_xfer_count->fetch_add(1);
        ep0_last_end_xfer_cmd->store(cmd_val);
      }
    });
  });

  constexpr uint32_t kStaleRsrcId = 3;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferStarted(drv, 0, kStaleRsrcId);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kIdle);
  });
  EXPECT_EQ(ep0_end_xfer_count->load(), 1u);
  auto stale_end_cmd = DEPCMD::Get(0).FromValue(ep0_last_end_xfer_cmd->load());
  EXPECT_EQ(stale_end_cmd.COMMANDPARAM(), kStaleRsrcId);
  EXPECT_EQ(stale_end_cmd.CMDIOC(), 0u);
}

TEST_P(Dwc3EndpointsTest, InputEndpointBabbleUnderflow) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  TransferState expected_starting_state =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  WaitForState(ep_num, expected_starting_state);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  TransferState expected_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, expected_state);

  // Complete the TRB with residual (600) > expected (512) to simulate a babble/underflow condition.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num, 600);
    } else {
      TriggerEpTransferComplete(drv, ep_num, 600);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 0UL);
}

TEST_P(Dwc3EndpointsTest, CancelAndRestartPreservesRingPositionWithoutReset) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 8192);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  std::optional<zx_paddr_t> first_start_trb_phys;
  std::optional<zx_paddr_t> second_start_trb_phys;
  uint64_t last_par0 = 0;
  uint64_t last_par1 = 0;
  auto cleanup = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    env.reg_region()[DEPCMDPAR0::Get(ep_num).addr()].SetWriteCallback(
        [&](uint64_t val) { last_par0 = val; });
    env.reg_region()[DEPCMDPAR1::Get(ep_num).addr()].SetWriteCallback(
        [&](uint64_t val) { last_par1 = val; });
    env.reg_region()[DEPCMD::Get(ep_num).addr()].SetWriteCallback([&](uint64_t val_raw) {
      DEPCMD cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
      if (cmd.CMDTYP() == DEPCMD::DEPSTRTXFER) {
        const zx_paddr_t addr = (static_cast<zx_paddr_t>(last_par0) << 32) | last_par1;
        if (!first_start_trb_phys.has_value()) {
          first_start_trb_phys = addr;
        } else {
          second_start_trb_phys = addr;
        }
      }
    });
  });

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  ep_client_->CancelAll().Then([](auto&) {});
  WaitForState(ep_num, TransferState::kCanceling);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { Dwc3TestHelper::HandleEpTransferEndedEvent(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);

  std::vector<CompletionResult> canceled = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(canceled.size(), 1UL);
  EXPECT_EQ(canceled[0].status, ZX_ERR_CANCELED);

  // Starting the next transfer after cancellation must continue monotonically at the next ring
  // slot (+sizeof(dwc3_trb_t)) instead of resetting back to the base address of the TRB buffer.
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);

  ASSERT_TRUE(first_start_trb_phys.has_value());
  ASSERT_TRUE(second_start_trb_phys.has_value());
  EXPECT_EQ(*second_start_trb_phys, *first_start_trb_phys + sizeof(dwc3_trb_t));
}

TEST_P(Dwc3EndpointsTest, MultiTrbRequestCancelSkipsAllTrbsAndAdvancesRing) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x82;  // Bulk IN endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 8192);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  std::optional<zx_paddr_t> first_start_trb_phys;
  std::optional<zx_paddr_t> second_start_trb_phys;
  uint64_t last_par0 = 0;
  uint64_t last_par1 = 0;
  auto cleanup = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    env.reg_region()[DEPCMDPAR0::Get(ep_num).addr()].SetWriteCallback(
        [&](uint64_t val) { last_par0 = val; });
    env.reg_region()[DEPCMDPAR1::Get(ep_num).addr()].SetWriteCallback(
        [&](uint64_t val) { last_par1 = val; });
    env.reg_region()[DEPCMD::Get(ep_num).addr()].SetWriteCallback([&](uint64_t val_raw) {
      DEPCMD cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
      if (cmd.CMDTYP() == DEPCMD::DEPSTRTXFER) {
        const zx_paddr_t addr = (static_cast<zx_paddr_t>(last_par0) << 32) | last_par1;
        if (!first_start_trb_phys.has_value()) {
          first_start_trb_phys = addr;
        } else {
          second_start_trb_phys = addr;
        }
      }
    });
  });

  // Queue a 512-byte MPS-aligned Bulk IN request with short_bit = true so QueueNextRequest
  // appends a ZLP TRB (total_trbs == 2).
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk, /*short_bit=*/true);
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);

  dwc3_trb_t* trb0 = nullptr;
  dwc3_trb_t* trb1 = nullptr;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.queued_trbs, 2u);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
    trb0 = uep.fifo.current_read();
    trb1 = trb0 + 1;
    EXPECT_NE(trb0->control & TRB_HWO, 0u);
    EXPECT_NE(trb1->control & TRB_HWO, 0u);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  ep_client_->CancelAll().Then([](auto&) {});
  WaitForState(ep_num, TransferState::kCanceling);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { Dwc3TestHelper::HandleEpTransferEndedEvent(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);

  std::vector<CompletionResult> canceled = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(canceled.size(), 1UL);
  EXPECT_EQ(canceled[0].status, ZX_ERR_CANCELED);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_TRUE(uep.fifo.IsEmpty());
    EXPECT_EQ(trb0->control & TRB_HWO, 0u);
    EXPECT_EQ(trb1->control & TRB_HWO, 0u);
  });

  // The next transfer must start at first_start_trb_phys + 2 * sizeof(dwc3_trb_t).
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);

  ASSERT_TRUE(first_start_trb_phys.has_value());
  ASSERT_TRUE(second_start_trb_phys.has_value());
  EXPECT_EQ(*second_start_trb_phys, *first_start_trb_phys + (2 * sizeof(dwc3_trb_t)));
}

TEST_P(Dwc3EndpointsTest, MultiTrbOutShortPacketCompletesAndRetiresTrailingTrbs) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;  // Bulk OUT endpoint
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  frequest::BufferRegion region1;
  region1.vmo_id(1);
  region1.offset(0);
  region1.size(512);

  frequest::BufferRegion region2;
  region2.vmo_id(2);
  region2.offset(0);
  region2.size(512);

  std::vector<frequest::BufferRegion> regions;
  regions.reserve(2);
  regions.push_back(std::move(region1));
  regions.push_back(std::move(region2));

  frequest::Request req;
  req.data(std::move(regions));
  req.defer_completion(false);
  req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
  req.short_(false);

  std::vector<frequest::Request> reqs;
  reqs.reserve(1);
  reqs.push_back(std::move(req));

  fit::result result = ep_client_->QueueRequests({std::move(reqs)});
  ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                              << result.error_value().FormatDescription();

  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);
  WaitForActiveCount(ep_num, 1u);

  dwc3_trb_t* trb0 = nullptr;
  dwc3_trb_t* trb1 = nullptr;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.queued_trbs, 2u);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
    trb0 = uep.fifo.current_read();
    trb1 = trb0 + 1;
    EXPECT_NE(trb0->control & TRB_HWO, 0u);
    EXPECT_NE(trb1->control & TRB_HWO, 0u);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  // Complete the first TRB early with a 256-byte short packet (residual = 256).
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num, /*residual=*/256);
    } else {
      TriggerEpTransferComplete(drv, ep_num, /*residual=*/256);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 256UL);

  // Verify the trailing unread TRB was retired via SkipTrbs(1) and queued_trbs is now 0.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_TRUE(uep.fifo.IsEmpty());
    EXPECT_EQ(trb0->control & TRB_HWO, 0u);
    EXPECT_EQ(trb1->control & TRB_HWO, 0u);
  });

  // Subsequent CancelAll() / RemoveRequests() must see queued_trbs == 0 without over-skipping.
  if (enqueue_many) {
    ep_client_->CancelAll().Then([](auto&) {});
    WaitForState(ep_num, TransferState::kCanceling);
    dut_.RunInDriverContext(
        [&](Dwc3& drv) { Dwc3TestHelper::HandleEpTransferEndedEvent(drv, ep_num); });
    WaitForState(ep_num, TransferState::kIdle);
  }
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    Dwc3TestHelper::RemoveRequests(drv, uep, ZX_ERR_CANCELED);
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_TRUE(uep.fifo.IsEmpty());
    EXPECT_EQ(uep.fifo.ReadOffset(), 2u);
    EXPECT_EQ(uep.fifo.WriteOffset(), 2u);
  });
}

TEST_F(Dwc3EndpointsTestBase, OutEndpointShortPacketCompletesOneRequestPerEvent) {
  SetEnableEnqueueManyTrbs(true);
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 32768);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue two 16384-byte Bulk OUT requests (4 page-sized 4096-byte TRBs each = 8 TRBs total).
  QueueRequests(2, 1, 0, 16384, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  WaitForActiveCount(ep_num, 2u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_EQ(uep.fifo.GetActiveCount(), 8u);
    dwc3_trb_t* trbs = uep.fifo.current_read();

    // Request 1 receives a 512-byte short packet on its first TRB (trbs[0]), while hardware
    // fast-forwards over trbs[1..3].
    trbs[0].status = TRB_BUFSIZ(4096 - 512) | TRB_SPR;
    trbs[0].control &= ~TRB_HWO;
    dwc3_trb_t* trb0 = &trbs[0];
    uep.fifo.Write(trb0);

    // Before the driver processes Request 1's DEPEVT_XFER_IN_PROGRESS event, hardware also
    // receives a 256-byte short packet into Request 2's first TRB (trbs[4]) and is still
    // mid-fast-forward on Request 2's remaining chained TRBs (trbs[5..7] still have TRB_HWO=1).
    trbs[4].status = TRB_BUFSIZ(4096 - 256) | TRB_SPR;
    trbs[4].control &= ~TRB_HWO;
    dwc3_trb_t* trb4 = &trbs[4];
    uep.fifo.Write(trb4);

    // Deliver Request 1's DEPEVT_XFER_IN_PROGRESS event. UserEpCompleteTransfers must complete
    // only Request 1 and NOT race into Request 2's TRBs.
    Dwc3TestHelper::HandleEpTransferInProgressEvent(drv, ep_num);

    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 4u);
    EXPECT_NE(trbs[5].control & TRB_HWO, 0u);
    EXPECT_NE(trbs[6].control & TRB_HWO, 0u);
    EXPECT_NE(trbs[7].control & TRB_HWO, 0u);
  });

  std::vector<CompletionResult> completions1 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions1.size(), 1UL);
  EXPECT_OK(completions1[0].status);
  EXPECT_EQ(completions1[0].transfer_size, 512UL);

  // Now deliver Request 2's DEPEVT_XFER_IN_PROGRESS event after hardware finishes fast-forwarding.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    dwc3_trb_t* req2_trbs = uep.fifo.current_read();
    Dwc3TestHelper::HandleEpTransferInProgressEvent(drv, ep_num);
    EXPECT_EQ(uep.server->active_reqs.size(), 0u);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_EQ(req2_trbs[1].control & TRB_HWO, 0u);
    EXPECT_EQ(req2_trbs[2].control & TRB_HWO, 0u);
    EXPECT_EQ(req2_trbs[3].control & TRB_HWO, 0u);
  });

  std::vector<CompletionResult> completions2 = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions2.size(), 1UL);
  EXPECT_OK(completions2[0].status);
  EXPECT_EQ(completions2[0].transfer_size, 256UL);
}

TEST_F(Dwc3EndpointsTestBase, SingleTransferInZlpReclaimsBothTrbsOnSingleTransferCompleteEvent) {
  SetEnableEnqueueManyTrbs(false);
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue a 512-byte IN request with short_bit=true in single-transfer mode:
  // trbs[0] is the data TRB (TRB_CHN | TRB_HWO, no TRB_IOC or TRB_LST) and trbs[1] is the ZLP TRB
  // (TRB_IOC | TRB_LST | TRB_HWO). Hardware executes the chained pair and emits a single
  // DEPEVT_XFER_COMPLETE at TRB_LST.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk, /*short_bit=*/true);
  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveSingle);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_EQ(uep.fifo.GetActiveCount(), 2u);
    dwc3_trb_t* trbs = uep.fifo.current_read();
    EXPECT_NE(trbs[0].control & TRB_CHN, 0u);
    EXPECT_EQ(trbs[0].control & TRB_IOC, 0u);
    EXPECT_EQ(trbs[0].control & TRB_LST, 0u);
    EXPECT_EQ(trbs[1].control & TRB_CHN, 0u);
    EXPECT_NE(trbs[1].control & TRB_IOC, 0u);
    EXPECT_NE(trbs[1].control & TRB_LST, 0u);

    // Hardware completes both the data TRB and the ZLP TRB and emits a single DEPEVT_XFER_COMPLETE.
    trbs[0].status = TRB_BUFSIZ(0);
    trbs[0].control &= ~TRB_HWO;
    dwc3_trb_t* trb0 = &trbs[0];
    uep.fifo.Write(trb0);

    trbs[1].status = TRB_BUFSIZ(0);
    trbs[1].control &= ~TRB_HWO;
    dwc3_trb_t* trb1 = &trbs[1];
    uep.fifo.Write(trb1);

    Dwc3TestHelper::HandleEpTransferCompleteEvent(drv, ep_num);

    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
    EXPECT_TRUE(uep.server->active_reqs.empty());
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 512UL);
}

TEST_F(Dwc3EndpointsTestBase, OngoingInZlpRequestCompletesOneRequestPerEvent) {
  SetEnableEnqueueManyTrbs(true);
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // (a) Normal chained hardware progress: queue two 512-byte IN requests that each need a ZLP. In
  // ongoing mode each request is a chained data TRB (TRB_CHN, no TRB_IOC) followed by an unchained
  // ZLP TRB (TRB_IOC), so each request raises a single DEPEVT_XFER_IN_PROGRESS event.
  QueueRequests(2, 1, 0, 512, fdescriptor::EndpointType::kBulk, /*short_bit=*/true);
  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  WaitForActiveCount(ep_num, 2u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_EQ(uep.fifo.GetActiveCount(), 4u);
    dwc3_trb_t* trbs = uep.fifo.current_read();
    for (size_t idx : {0u, 2u}) {
      EXPECT_NE(trbs[idx].control & TRB_CHN, 0u);
      EXPECT_EQ(trbs[idx].control & TRB_IOC, 0u);
      EXPECT_EQ(trbs[idx].control & TRB_LST, 0u);
    }
    for (size_t idx : {1u, 3u}) {
      EXPECT_EQ(trbs[idx].control & TRB_CHN, 0u);
      EXPECT_NE(trbs[idx].control & TRB_IOC, 0u);
      EXPECT_EQ(trbs[idx].control & TRB_LST, 0u);
    }

    // Event 1 clears TRB_HWO on Request 1's chained trbs[0..1] only.
    TriggerEpTransferInProgress(drv, ep_num);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);
  });

  std::vector<CompletionResult> req1_completion = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(req1_completion.size(), 1UL);
  EXPECT_OK(req1_completion[0].status);
  EXPECT_EQ(req1_completion[0].transfer_size, 512UL);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    // Event 2 clears TRB_HWO on Request 2's chained trbs[2..3].
    TriggerEpTransferInProgress(drv, ep_num);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
  });

  std::vector<CompletionResult> req2_completion = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(req2_completion.size(), 1UL);
  EXPECT_OK(req2_completion[0].status);
  EXPECT_EQ(req2_completion[0].transfer_size, 512UL);

  // (b) Coalesced DMA progress: queue two more 512-byte IN+ZLP requests.
  QueueRequests(2, 1, 0, 512, fdescriptor::EndpointType::kBulk, /*short_bit=*/true);
  WaitForActiveCount(ep_num, 2u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_EQ(uep.fifo.GetActiveCount(), 4u);
    dwc3_trb_t* trbs = uep.fifo.current_read();

    // If only trbs[0] has TRB_HWO cleared while trbs[1] (ZLP) is still owned by hardware, a
    // spurious transfer-in-progress event must not complete Request 1 prematurely.
    trbs[0].status = TRB_BUFSIZ(0);
    trbs[0].control &= ~TRB_HWO;
    dwc3_trb_t* trb0 = &trbs[0];
    uep.fifo.Write(trb0);
    Dwc3TestHelper::HandleEpTransferInProgressEvent(drv, ep_num);
    EXPECT_EQ(uep.server->active_reqs.size(), 2u);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 3u);
  });
  dut_.runtime().RunUntilIdle();
  EXPECT_EQ(event_handler_.completion_count(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    dwc3_trb_t* trbs = uep.fifo.current_read();
    ASSERT_EQ(uep.fifo.GetActiveCount(), 3u);

    // Hardware finishes the remaining ZLP TRB of Request 1 and both TRBs of Request 2 before the
    // IRQ is serviced. Event #1 must complete only Request 1.
    for (size_t i = 0; i < 3; i++) {
      trbs[i].status = TRB_BUFSIZ(0);
      trbs[i].control &= ~TRB_HWO;
      dwc3_trb_t* trb = &trbs[i];
      uep.fifo.Write(trb);
    }
    Dwc3TestHelper::HandleEpTransferInProgressEvent(drv, ep_num);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);

    // Event #2 completes Request 2.
    Dwc3TestHelper::HandleEpTransferInProgressEvent(drv, ep_num);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_EQ(uep.fifo.GetActiveCount(), 0u);
  });

  std::vector<CompletionResult> coalesced_completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(coalesced_completions.size(), 2UL);
  EXPECT_OK(coalesced_completions[0].status);
  EXPECT_EQ(coalesced_completions[0].transfer_size, 512UL);
  EXPECT_OK(coalesced_completions[1].status);
  EXPECT_EQ(coalesced_completions[1].transfer_size, 512UL);
}

TEST_F(Dwc3EndpointsTestBase, DisableEndpointCoalescesActiveAndQueuedCompletions) {
  SetEnableEnqueueManyTrbs(false);
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  // Queue two 512-byte requests with enqueue_many=false so Request 1 (offset 0) is in active_reqs
  // and Request 2 (offset 512) remains in queued_reqs.
  QueueRequests(2, 1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingSingle);
  WaitForQueuedCount(ep_num, 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveSingle);

  // DisableEndpoint calls CancelAll(ZX_ERR_IO_NOT_PRESENT) while the transfer is active and waits
  // for hardware idle before replying. Because reason == ZX_ERR_IO_NOT_PRESENT and
  // transfer_state != kIdle, queued_reqs must NOT be completed prematurely before the hardware
  // EndTransfer completes.
  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto disable_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce([disable_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        disable_done->Signal();
      });
  WaitForState(ep_num, TransferState::kCanceling);
  WaitForHardwareIdleCallback(ep_num);
  dut_.runtime().RunUntilIdle();

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
  });
  EXPECT_EQ(event_handler_.completion_count(), 0u);

  // When DEPEVT_CMD_CMPLT(DEPENDXFER) arrives, HandleEpTransferEndedEvent completes both
  // active_reqs and queued_reqs in FIFO order in a single SendCompletions() batch.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil([&] { return disable_done->signaled(); });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(completions[0].offset, 0UL);
  EXPECT_EQ(completions[1].status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(completions[1].offset, 512UL);
}

TEST_F(Dwc3EndpointsTestBase, DisableEndpointWhileCancelingUpgradesPendingCancelReason) {
  SetEnableEnqueueManyTrbs(true);
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  WaitForActiveCount(ep_num, 1u);

  // Client initiates CancelAll (ZX_ERR_CANCELED), placing the endpoint in kCanceling.
  auto cancel_completed = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_completed](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        EXPECT_TRUE(res.is_ok());
        cancel_completed->Signal();
      });
  WaitForState(ep_num, TransferState::kCanceling);

  // Before DEPEVT_CMD_CMPLT arrives, DisableEndpoint (ZX_ERR_IO_NOT_PRESENT) is called;
  // pending_cancel_reason must upgrade to ZX_ERR_IO_NOT_PRESENT while DisableEndpoint waits for
  // hardware idle.
  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto disable_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce([disable_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        disable_done->Signal();
      });
  WaitForHardwareIdleCallback(ep_num);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil(
      [&]() { return disable_done->signaled() && cancel_completed->signaled(); });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(Dwc3EndpointsTestBase, EndpointClearStallResetsUnstalledAndPreservesParkedWhenStalled) {
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  fidl::WireSharedClient<fdci::UsbDci> async_dci;
  ASSERT_NO_FATAL_FAILURE(SetupBulkEndpointForActiveTransfer(ep_address, async_dci, 1024,
                                                             fdescriptor::UsbSpeed::kSuper));
  dut_.RunInDriverContext([](Dwc3& drv) { Dwc3TestHelper::SetSupportsClearPendIn(drv, true); });

  auto clear_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto set_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto last_clear_stall_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto end_xfer_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto update_xfer_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup = DeferClearDepcmdCallbacks(ep_num);

  dut_.RunInEnvironmentTypeContext([ep_num, clear_stall_cmds, set_stall_cmds, last_clear_stall_val,
                                    end_xfer_cmds, update_xfer_cmds](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    depcmd.SetReadCallback([] -> uint32_t { return 0; });
    depcmd.SetWriteCallback([ep_num, clear_stall_cmds, set_stall_cmds, last_clear_stall_val,
                             end_xfer_cmds, update_xfer_cmds](uint64_t val_raw) {
      const auto cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
      if (cmd.CMDTYP() == DEPCMD::DEPCSTALL) {
        last_clear_stall_val->store(cmd.reg_value(), std::memory_order_relaxed);
        clear_stall_cmds->fetch_add(1, std::memory_order_relaxed);
      } else if (cmd.CMDTYP() == DEPCMD::DEPSSTALL) {
        set_stall_cmds->fetch_add(1, std::memory_order_relaxed);
      } else if (cmd.CMDTYP() == DEPCMD::DEPENDXFER) {
        end_xfer_cmds->fetch_add(1, std::memory_order_relaxed);
      } else if (cmd.CMDTYP() == DEPCMD::DEPUPDXFER) {
        update_xfer_cmds->fetch_add(1, std::memory_order_relaxed);
      }
    });
  });

  // 1. Even when !ep.stalled, EndpointClearStall ends an active transfer (ZX_ERR_IO_REFUSED) and
  // issues DEPCSTALL (with CLEARPENDIN on SuperSpeed+ IN) to reset the hardware data toggle.
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address, 1024));

  auto clear_unstalled_done = std::make_shared<libsync::Completion>();
  async_dci->EndpointClearStall(ep_address)
      .ThenExactlyOnce(
          [clear_unstalled_done](fidl::WireUnownedResult<fdci::UsbDci::EndpointClearStall>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            clear_unstalled_done->Signal();
          });

  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_EQ(end_xfer_cmds->load(), 1u);
  EXPECT_EQ(clear_stall_cmds->load(), 0u);
  EXPECT_FALSE(clear_unstalled_done->signaled());

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil([&] { return clear_unstalled_done->signaled(); });

  EXPECT_EQ(clear_stall_cmds->load(), 1u);
  EXPECT_EQ(DEPCMD::Get(ep_num).FromValue(last_clear_stall_val->load()).CLEARPENDIN(), 1u);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { EXPECT_FALSE(GetUserEndpoint(drv, ep_num).ep.stalled); });
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);

  // 2. When stalled while a transfer is active, EndpointSetStall holds the active request and
  // parks newly queued requests; EndpointClearStall aborts ONLY the pre-halt active request with
  // ZX_ERR_IO_REFUSED, issues DEPCSTALL, and starts the preserved parked request.
  QueueRequest(1, 0, 1024, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 1); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  WaitForActiveCount(ep_num, 1u);

  fidl::WireResult stall_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_res.status());
  ASSERT_TRUE(stall_res.value().is_ok());
  EXPECT_EQ(set_stall_cmds->load(), 1u);
  EXPECT_EQ(end_xfer_cmds->load(), 1u);  // No DEPENDXFER on EndpointSetStall.
  EXPECT_EQ(event_handler_.completion_count(), 0u);

  // Queue a post-halt request while stalled; it must stay parked in queued_reqs without issuing
  // DEPUPDXFER.
  QueueRequest(1, 1024, 1024, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);
  EXPECT_EQ(update_xfer_cmds->load(), 0u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.stalled);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kActiveOngoing);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
  });

  auto clear_active_done = std::make_shared<libsync::Completion>();
  async_dci->EndpointClearStall(ep_address)
      .ThenExactlyOnce(
          [clear_active_done](fidl::WireUnownedResult<fdci::UsbDci::EndpointClearStall>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            clear_active_done->Signal();
          });

  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_EQ(end_xfer_cmds->load(), 2u);
  EXPECT_EQ(clear_stall_cmds->load(), 1u);
  EXPECT_FALSE(clear_active_done->signaled());
  // Parked post-halt request must NOT be drained by EndpointClearStall.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&]() { return clear_active_done->signaled(); });

  EXPECT_EQ(clear_stall_cmds->load(), 2u);
  EXPECT_EQ(DEPCMD::Get(ep_num).FromValue(last_clear_stall_val->load()).CLEARPENDIN(), 1u);

  // Pre-halt active request (offset 0) completed with ZX_ERR_IO_REFUSED; parked post-halt request
  // (offset 1024) immediately started after DEPCSTALL.
  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[0].offset, 0UL);

  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.stalled);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });

  dut_.RunInDriverContext(
      [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 2); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);

  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].offset, 1024UL);
  EXPECT_EQ(completions[0].transfer_size, 1024UL);
}

TEST_F(Dwc3EndpointsTestBase, DciCancelAllWaitsForActiveTransferEnd) {
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  fidl::WireSharedClient<fdci::UsbDci> async_dci;
  ASSERT_NO_FATAL_FAILURE(SetupBulkEndpointForActiveTransfer(ep_address, async_dci));
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address));

  auto cancel_done = std::make_shared<libsync::Completion>();
  async_dci->CancelAll(ep_address)
      .ThenExactlyOnce([cancel_done](fidl::WireUnownedResult<fdci::UsbDci::CancelAll>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        cancel_done->Signal();
      });

  // UsbDci::CancelAll must wait for DEPENDXFER completion before replying so callers do not race
  // subsequent endpoint commands or EP0 Status stage completion against an active hardware
  // transfer.
  WaitForState(ep_num, TransferState::kCanceling);
  dut_.runtime().RunUntilIdle();
  EXPECT_FALSE(cancel_done->signaled());

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil([&]() { return cancel_done->signaled(); });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);
}

TEST_F(Dwc3EndpointsTestBase, EndpointSetStallIsSynchronousWhileTransferStartingOrActive) {
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  fidl::WireSharedClient<fdci::UsbDci> async_dci;
  ASSERT_NO_FATAL_FAILURE(SetupBulkEndpointForActiveTransfer(ep_address, async_dci));

  auto set_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto clear_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto end_xfer_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto update_xfer_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup = DeferClearDepcmdCallbacks(ep_num);

  dut_.RunInEnvironmentTypeContext([ep_num, set_stall_cmds, clear_stall_cmds, end_xfer_cmds,
                                    update_xfer_cmds](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    depcmd.SetReadCallback([]() -> uint32_t { return 0; });
    depcmd.SetWriteCallback([ep_num, set_stall_cmds, clear_stall_cmds, end_xfer_cmds,
                             update_xfer_cmds](uint64_t val_raw) {
      const auto cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
      if (cmd.CMDTYP() == DEPCMD::DEPSSTALL) {
        set_stall_cmds->fetch_add(1, std::memory_order_relaxed);
      } else if (cmd.CMDTYP() == DEPCMD::DEPCSTALL) {
        clear_stall_cmds->fetch_add(1, std::memory_order_relaxed);
      } else if (cmd.CMDTYP() == DEPCMD::DEPENDXFER) {
        end_xfer_cmds->fetch_add(1, std::memory_order_relaxed);
      } else if (cmd.CMDTYP() == DEPCMD::DEPUPDXFER) {
        update_xfer_cmds->fetch_add(1, std::memory_order_relaxed);
      }
    });
  });

  // Start a transfer so the endpoint is in kStartingOngoing (DEPSTRTXFER issued, no
  // DEPEVT_XFER_STARTED yet).
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingOngoing);

  // EndpointSetStall must issue DEPSSTALL synchronously without DEPENDXFER or completions.
  fidl::WireResult stall_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_res.status());
  ASSERT_TRUE(stall_res.value().is_ok());
  EXPECT_EQ(set_stall_cmds->load(), 1u);
  EXPECT_EQ(end_xfer_cmds->load(), 0u);
  EXPECT_EQ(event_handler_.completion_count(), 0u);

  // Queue another request while stalled; it must park in queued_reqs and remain parked even when
  // the pre-halt DEPEVT_XFER_STARTED arrives.
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  EXPECT_EQ(update_xfer_cmds->load(), 0u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.stalled);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kActiveOngoing);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
  });

  // Calling EndpointSetStall again while already stalled and active is an idempotent no-op.
  fidl::WireResult stall_again_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_again_res.status());
  ASSERT_TRUE(stall_again_res.value().is_ok());
  EXPECT_EQ(set_stall_cmds->load(), 1u);
  EXPECT_EQ(end_xfer_cmds->load(), 0u);

  // EndpointClearStall ends ONLY the pre-halt active request (offset 0) with ZX_ERR_IO_REFUSED,
  // issues DEPCSTALL, and starts the parked request (offset 512).
  auto clear_done = std::make_shared<libsync::Completion>();
  async_dci->EndpointClearStall(ep_address)
      .ThenExactlyOnce(
          [clear_done](fidl::WireUnownedResult<fdci::UsbDci::EndpointClearStall>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            clear_done->Signal();
          });
  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_EQ(end_xfer_cmds->load(), 1u);
  EXPECT_EQ(clear_stall_cmds->load(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return clear_done->signaled(); });
  EXPECT_EQ(clear_stall_cmds->load(), 1u);

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[0].offset, 0UL);

  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.stalled);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });
}

TEST_F(Dwc3EndpointsTestBase, PipelinedClearStallAndSetStallWhileCancelingKeepsEndpointHalted) {
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  fidl::WireSharedClient<fdci::UsbDci> async_dci;
  ASSERT_NO_FATAL_FAILURE(SetupBulkEndpointForActiveTransfer(ep_address, async_dci));

  auto clear_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto set_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto start_xfer_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto stall_cmd_order = std::make_shared<std::vector<uint32_t>>();
  auto cleanup = DeferClearDepcmdCallbacks(ep_num);

  dut_.RunInEnvironmentTypeContext([ep_num, clear_stall_cmds, set_stall_cmds, start_xfer_cmds,
                                    stall_cmd_order](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    depcmd.SetReadCallback([] -> uint32_t { return 0; });
    depcmd.SetWriteCallback([ep_num, clear_stall_cmds, set_stall_cmds, start_xfer_cmds,
                             stall_cmd_order](uint64_t val_raw) {
      const auto cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
      if (cmd.CMDTYP() == DEPCMD::DEPCSTALL) {
        clear_stall_cmds->fetch_add(1, std::memory_order_relaxed);
        stall_cmd_order->push_back(DEPCMD::DEPCSTALL);
      } else if (cmd.CMDTYP() == DEPCMD::DEPSSTALL) {
        set_stall_cmds->fetch_add(1, std::memory_order_relaxed);
        stall_cmd_order->push_back(DEPCMD::DEPSSTALL);
      } else if (cmd.CMDTYP() == DEPCMD::DEPSTRTXFER) {
        start_xfer_cmds->fetch_add(1, std::memory_order_relaxed);
      }
    });
  });

  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address));
  EXPECT_EQ(start_xfer_cmds->load(), 1u);

  fidl::WireResult initial_stall_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(initial_stall_res.status());
  ASSERT_TRUE(initial_stall_res.value().is_ok());
  EXPECT_EQ(set_stall_cmds->load(), 1u);
  set_stall_cmds->store(0, std::memory_order_relaxed);
  dut_.RunInDriverContext([stall_cmd_order](Dwc3&) { stall_cmd_order->clear(); });

  // Park Request 2 (offset 512) while stalled; it is post-halt relative to the first stall, but
  // pre-halt relative to the pipelined EndpointSetStall below.
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  auto clear_done = std::make_shared<libsync::Completion>();
  async_dci->EndpointClearStall(ep_address)
      .ThenExactlyOnce(
          [clear_done](fidl::WireUnownedResult<fdci::UsbDci::EndpointClearStall>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            clear_done->Signal();
          });

  WaitForState(ep_num, TransferState::kCanceling);

  // Pipeline EndpointSetStall and then queue Request 3 (offset 1024) while DEPENDXFER is still in
  // flight. EndpointSetStall must defer behind the in-flight EndpointClearStall in issue order,
  // EndpointClearStall's NotifyEndpointIdle callback must not start a transfer mid-batch before
  // EndpointSetStall's callback runs, and EndpointSetStall must move Request 2 (queued before it)
  // into halted_reqs while keeping Request 3 (queued after it) parked in queued_reqs.
  auto set_done = std::make_shared<libsync::Completion>();
  async_dci->EndpointSetStall(ep_address)
      .ThenExactlyOnce([set_done](fidl::WireUnownedResult<fdci::UsbDci::EndpointSetStall>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        set_done->Signal();
      });
  dut_.runtime().RunUntil([&] {
    return dut_.RunInDriverContext<bool>(
        [&](Dwc3& drv) { return GetUserEndpoint(drv, ep_num).on_idle_callbacks.size() == 2u; });
  });
  EXPECT_EQ(clear_stall_cmds->load(), 0u);
  EXPECT_EQ(set_stall_cmds->load(), 0u);

  QueueRequest(1, 1024, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 2u);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil([&] { return clear_done->signaled() && set_done->signaled(); });

  EXPECT_EQ(clear_stall_cmds->load(), 1u);
  EXPECT_EQ(set_stall_cmds->load(), 1u);
  EXPECT_EQ(start_xfer_cmds->load(), 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    ASSERT_EQ(stall_cmd_order->size(), 2u);
    EXPECT_EQ((*stall_cmd_order)[0], DEPCMD::DEPCSTALL);
    EXPECT_EQ((*stall_cmd_order)[1], DEPCMD::DEPSSTALL);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.stalled);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_EQ(uep.server->halted_reqs.size(), 1u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[0].offset, 0UL);

  // Clearing the second stall must abort Request 2 (pre-halt for the pipelined stall) with
  // ZX_ERR_IO_REFUSED and start Request 3 (post-halt for the pipelined stall).
  fidl::WireResult clear2_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(clear2_res.status());
  ASSERT_TRUE(clear2_res.value().is_ok());

  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[0].offset, 512UL);

  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 1); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);

  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].offset, 1024UL);
}

TEST_F(Dwc3EndpointsTestBase, PendingStallAndCancelCallbacksAbortOnDisableOrBusReset) {
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  fidl::WireSharedClient<fdci::UsbDci> async_dci;
  ASSERT_NO_FATAL_FAILURE(SetupBulkEndpointForActiveTransfer(ep_address, async_dci));

  auto clear_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto set_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup = DeferClearDepcmdCallbacks(ep_num);

  dut_.RunInEnvironmentTypeContext([ep_num, clear_stall_cmds, set_stall_cmds](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    depcmd.SetReadCallback([]() -> uint32_t { return 0; });
    depcmd.SetWriteCallback([ep_num, clear_stall_cmds, set_stall_cmds](uint64_t val_raw) {
      const auto cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
      if (cmd.CMDTYP() == DEPCMD::DEPCSTALL) {
        clear_stall_cmds->fetch_add(1, std::memory_order_relaxed);
      } else if (cmd.CMDTYP() == DEPCMD::DEPSSTALL) {
        set_stall_cmds->fetch_add(1, std::memory_order_relaxed);
      }
    });
  });

  // 1. DisableEndpoint invalidates configure_generation while DEPENDXFER is in flight; pending
  // EndpointClearStall and EndpointSetStall callbacks must fail with ZX_ERR_IO_NOT_PRESENT, and
  // DisableEndpoint itself must defer DEPCSTALL until DEPENDXFER completes before disabling
  // DALEPENA.
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address));
  fidl::WireResult stall_res1 = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_res1.status());
  ASSERT_TRUE(stall_res1.value().is_ok());
  set_stall_cmds->store(0, std::memory_order_relaxed);

  auto clear_disabled_done = std::make_shared<libsync::Completion>();
  async_dci->EndpointClearStall(ep_address)
      .ThenExactlyOnce(
          [clear_disabled_done](fidl::WireUnownedResult<fdci::UsbDci::EndpointClearStall>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              ASSERT_TRUE(res.value().is_error());
              EXPECT_STATUS(res.value().error_value(), ZX_ERR_IO_NOT_PRESENT);
            }
            clear_disabled_done->Signal();
          });
  auto set_disabled_done = std::make_shared<libsync::Completion>();
  async_dci->EndpointSetStall(ep_address)
      .ThenExactlyOnce(
          [set_disabled_done](fidl::WireUnownedResult<fdci::UsbDci::EndpointSetStall>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              ASSERT_TRUE(res.value().is_error());
              EXPECT_STATUS(res.value().error_value(), ZX_ERR_IO_NOT_PRESENT);
            }
            set_disabled_done->Signal();
          });
  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<bool>(
        [&](Dwc3& drv) { return GetUserEndpoint(drv, ep_num).on_idle_callbacks.size() == 2u; });
  });

  auto disable_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce([disable_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        disable_done->Signal();
      });
  WaitForHardwareIdleCallback(ep_num);
  // DisableEndpoint must not issue DEPCSTALL while DEPENDXFER is still in flight.
  EXPECT_EQ(clear_stall_cmds->load(), 0u);
  EXPECT_EQ(set_stall_cmds->load(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil([&] {
    return disable_done->signaled() && clear_disabled_done->signaled() &&
           set_disabled_done->signaled();
  });
  // Exactly one DEPCSTALL from deferred EpEnable(false); zero DEPSSTALL from aborted callbacks.
  EXPECT_EQ(clear_stall_cmds->load(), 1u);
  EXPECT_EQ(set_stall_cmds->load(), 0u);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { EXPECT_FALSE(GetUserEndpoint(drv, ep_num).ep.stalled); });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);

  // 2. Bus reset (CancelAllEndpointIdleCallbacks with idle=false) aborts pending
  // EndpointClearStall, EndpointSetStall, and CancelAll callbacks with ZX_ERR_IO_NOT_PRESENT, and
  // EpReset defers DEPCSTALL until DEPENDXFER completes.
  clear_stall_cmds->store(0, std::memory_order_relaxed);
  ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address));
  fidl::WireResult stall_res2 = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_res2.status());
  ASSERT_TRUE(stall_res2.value().is_ok());
  set_stall_cmds->store(0, std::memory_order_relaxed);

  auto clear_reset_done = std::make_shared<libsync::Completion>();
  async_dci->EndpointClearStall(ep_address)
      .ThenExactlyOnce(
          [clear_reset_done](fidl::WireUnownedResult<fdci::UsbDci::EndpointClearStall>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              ASSERT_TRUE(res.value().is_error());
              EXPECT_STATUS(res.value().error_value(), ZX_ERR_IO_NOT_PRESENT);
            }
            clear_reset_done->Signal();
          });
  auto set_reset_done = std::make_shared<libsync::Completion>();
  async_dci->EndpointSetStall(ep_address)
      .ThenExactlyOnce(
          [set_reset_done](fidl::WireUnownedResult<fdci::UsbDci::EndpointSetStall>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              ASSERT_TRUE(res.value().is_error());
              EXPECT_STATUS(res.value().error_value(), ZX_ERR_IO_NOT_PRESENT);
            }
            set_reset_done->Signal();
          });
  auto cancel_reset_done = std::make_shared<libsync::Completion>();
  async_dci->CancelAll(ep_address)
      .ThenExactlyOnce([cancel_reset_done](fidl::WireUnownedResult<fdci::UsbDci::CancelAll>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          ASSERT_TRUE(res.value().is_error());
          EXPECT_STATUS(res.value().error_value(), ZX_ERR_IO_NOT_PRESENT);
        }
        cancel_reset_done->Signal();
      });
  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<bool>(
        [&](Dwc3& drv) { return GetUserEndpoint(drv, ep_num).on_idle_callbacks.size() == 3u; });
  });

  auto ep0_cleanup = DeferClearDepcmdCallbacks(0);
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.reg_region()[DEPCMD::Get(0).addr()].SetReadCallback([]() -> uint32_t { return 0; });
  });
  dut_.RunInDriverContext(
      [](Dwc3& drv) { Dwc3TestHelper::HandleEvent(drv, (DEVT_USB_RESET << 8) | DEPEVT_NON_EP); });

  dut_.runtime().RunUntil([&]() {
    return clear_reset_done->signaled() && set_reset_done->signaled() &&
           cancel_reset_done->signaled();
  });
  // EpReset during HandleResetEvent must defer DEPCSTALL while DEPENDXFER is still in flight.
  EXPECT_EQ(clear_stall_cmds->load(), 0u);
  EXPECT_EQ(set_stall_cmds->load(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  // Exactly one DEPCSTALL from deferred EpEnable(false) once DEPENDXFER ends; zero DEPSSTALL.
  EXPECT_EQ(clear_stall_cmds->load(), 1u);
  EXPECT_EQ(set_stall_cmds->load(), 0u);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { EXPECT_FALSE(GetUserEndpoint(drv, ep_num).ep.stalled); });

  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(Dwc3EndpointsTestBase, CancelAllAndDisableOnStalledEndpointWithActiveAndParkedRequests) {
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  fidl::WireSharedClient<fdci::UsbDci> async_dci;
  ASSERT_NO_FATAL_FAILURE(SetupBulkEndpointForActiveTransfer(ep_address, async_dci));

  auto clear_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, clear_stall_cmds](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    depcmd.SetReadCallback([] -> uint32_t { return 0; });
    depcmd.SetWriteCallback([ep_num, clear_stall_cmds](uint64_t val_raw) {
      const auto cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
      if (cmd.CMDTYP() == DEPCMD::DEPCSTALL) {
        clear_stall_cmds->fetch_add(1, std::memory_order_relaxed);
      }
    });
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  auto setup_stalled_with_three_reqs = [&](uint32_t resource_id) {
    QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
    WaitForState(ep_num, TransferState::kStartingOngoing);
    QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
    WaitForQueuedCount(ep_num, 1u);
    fidl::WireResult stall_res = dci_->EndpointSetStall(ep_address);
    ASSERT_OK(stall_res.status());
    ASSERT_TRUE(stall_res.value().is_ok());
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, resource_id); });
    WaitForState(ep_num, TransferState::kActiveOngoing);
    QueueRequest(1, 1024, 512, fdescriptor::EndpointType::kBulk);
    WaitForQueuedCount(ep_num, 1u);
    dut_.RunInDriverContext([&](Dwc3& drv) {
      const auto& uep = GetUserEndpoint(drv, ep_num);
      EXPECT_EQ(uep.server->active_reqs.size(), 1u);
      EXPECT_EQ(uep.server->halted_reqs.size(), 1u);
      EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
    });
  };

  // 1. Endpoint.CancelAll on a stalled endpoint drains active (offset 0), pre-halt halted
  // (offset 512), and post-halt parked (offset 1024) requests with ZX_ERR_CANCELED while keeping
  // ep.stalled == true. Non-teardown CancelTransfer drains halted_reqs and queued_reqs immediately
  // in FIFO order before DEPENDXFER completes active_reqs.
  ASSERT_NO_FATAL_FAILURE(setup_stalled_with_three_reqs(kResourceId));

  auto ep_cancel_done = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then([ep_cancel_done](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
    EXPECT_TRUE(res.is_ok());
    ep_cancel_done->Signal();
  });
  WaitForState(ep_num, TransferState::kCanceling);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.server->halted_reqs.empty());
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_CANCELED);
  EXPECT_EQ(completions[0].offset, 512UL);
  EXPECT_EQ(completions[1].status, ZX_ERR_CANCELED);
  EXPECT_EQ(completions[1].offset, 1024UL);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil([&] { return ep_cancel_done->signaled(); });

  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_CANCELED);
  EXPECT_EQ(completions[0].offset, 0UL);
  dut_.RunInDriverContext([&](Dwc3& drv) { EXPECT_TRUE(GetUserEndpoint(drv, ep_num).ep.stalled); });

  // Clear stall synchronously now that the endpoint is idle.
  fidl::WireResult clear1_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(clear1_res.status());
  ASSERT_TRUE(clear1_res.value().is_ok());
  EXPECT_EQ(clear_stall_cmds->load(), 1u);

  // 2. UsbDci.CancelAll on a stalled endpoint drains active (offset 0), pre-halt halted
  // (offset 512), and post-halt parked (offset 1024) requests with ZX_ERR_IO_REFUSED while keeping
  // ep.stalled == true.
  ASSERT_NO_FATAL_FAILURE(setup_stalled_with_three_reqs(kResourceId + 1));

  auto dci_cancel_done = std::make_shared<libsync::Completion>();
  async_dci->CancelAll(ep_address)
      .ThenExactlyOnce([dci_cancel_done](fidl::WireUnownedResult<fdci::UsbDci::CancelAll>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        dci_cancel_done->Signal();
      });
  WaitForState(ep_num, TransferState::kCanceling);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.server->halted_reqs.empty());
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });
  completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[0].offset, 512UL);
  EXPECT_EQ(completions[1].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[1].offset, 1024UL);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil([&] { return dci_cancel_done->signaled(); });

  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[0].offset, 0UL);
  dut_.RunInDriverContext([&](Dwc3& drv) { EXPECT_TRUE(GetUserEndpoint(drv, ep_num).ep.stalled); });

  fidl::WireResult clear2_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(clear2_res.status());
  ASSERT_TRUE(clear2_res.value().is_ok());
  EXPECT_EQ(clear_stall_cmds->load(), 2u);

  // 3. DisableEndpoint on a stalled endpoint with active (offset 0), pre-halt queued/halted
  // (offset 512, queued during kStartingOngoing), and post-halt parked (offset 1024) requests
  // defers DEPCSTALL until DEPENDXFER completes and completes all three in FIFO order with
  // ZX_ERR_IO_NOT_PRESENT.
  ASSERT_NO_FATAL_FAILURE(setup_stalled_with_three_reqs(kResourceId + 2));

  auto disable_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce([disable_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        disable_done->Signal();
      });
  WaitForState(ep_num, TransferState::kCanceling);
  WaitForHardwareIdleCallback(ep_num);
  EXPECT_EQ(clear_stall_cmds->load(), 2u);
  EXPECT_EQ(event_handler_.completion_count(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil([&] { return disable_done->signaled(); });
  EXPECT_EQ(clear_stall_cmds->load(), 3u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.enabled);
    EXPECT_FALSE(uep.ep.stalled);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_TRUE(uep.server->halted_reqs.empty());
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });

  completions = event_handler_.WaitForCompletions(3);
  ASSERT_EQ(completions.size(), 3UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(completions[0].offset, 0UL);
  EXPECT_EQ(completions[1].status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(completions[1].offset, 512UL);
  EXPECT_EQ(completions[2].status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(completions[2].offset, 1024UL);
}

TEST_F(Dwc3EndpointsTestBase,
       EndpointClearStallOnOngoingEndpointWithNoActiveRequestsEndsTransferAndStartsParked) {
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  fidl::WireSharedClient<fdci::UsbDci> async_dci;
  ASSERT_NO_FATAL_FAILURE(SetupBulkEndpointForActiveTransfer(ep_address, async_dci));

  auto clear_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto end_xfer_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, clear_stall_cmds, end_xfer_cmds](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    depcmd.SetReadCallback([] -> uint32_t { return 0; });
    depcmd.SetWriteCallback([ep_num, clear_stall_cmds, end_xfer_cmds](uint64_t val_raw) {
      const auto cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
      if (cmd.CMDTYP() == DEPCMD::DEPCSTALL) {
        clear_stall_cmds->fetch_add(1, std::memory_order_relaxed);
      } else if (cmd.CMDTYP() == DEPCMD::DEPENDXFER) {
        end_xfer_cmds->fetch_add(1, std::memory_order_relaxed);
      }
    });
  });

  // Start and complete Request 1 via XferInProgress so the endpoint stays in kActiveOngoing with
  // active_reqs empty (an open ongoing transfer resource with no armed TRBs).
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address));
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);

  // Stall synchronously, then park Request 2.
  fidl::WireResult stall_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_res.status());
  ASSERT_TRUE(stall_res.value().is_ok());
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  // EndpointClearStall must end the open ongoing transfer resource (DEPENDXFER), emit no spurious
  // error completions, issue DEPCSTALL, and start Request 2.
  auto clear_done = std::make_shared<libsync::Completion>();
  async_dci->EndpointClearStall(ep_address)
      .ThenExactlyOnce(
          [clear_done](fidl::WireUnownedResult<fdci::UsbDci::EndpointClearStall>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            clear_done->Signal();
          });
  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_EQ(end_xfer_cmds->load(), 1u);
  EXPECT_EQ(clear_stall_cmds->load(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return clear_done->signaled(); });
  EXPECT_EQ(clear_stall_cmds->load(), 1u);
  EXPECT_EQ(event_handler_.completion_count(), 0u);

  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 1); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);

  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].offset, 512UL);
}

TEST_F(Dwc3EndpointsTestBase,
       PreHaltQueuedRequestsBeforeNotReadyAbortOnClearStallWhilePostHaltStayParked) {
  TriggerConnection();

  // Before first XferNotReady (got_not_ready == false), pre-halt requests sit in queued_reqs on
  // an idle endpoint. EndpointSetStall must move them to halted_reqs; duplicate EndpointSetStall
  // must not reclassify post-halt requests; EndpointClearStall must abort only pre-halt requests
  // with ZX_ERR_IO_REFUSED while preserving post-halt requests.
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  fidl::WireResult stall_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_res.status());
  ASSERT_TRUE(stall_res.value().is_ok());

  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  // Idempotent duplicate EndpointSetStall must keep the post-halt request in queued_reqs.
  fidl::WireResult stall_dup_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_dup_res.status());
  ASSERT_TRUE(stall_dup_res.value().is_ok());

  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.stalled);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_EQ(uep.server->halted_reqs.size(), 1u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
  });

  fidl::WireResult clear_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(clear_res.status());
  ASSERT_TRUE(clear_res.value().is_ok());

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[0].offset, 0UL);

  // Post-halt request (offset 512) remains queued until XferNotReady arrives, then starts.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);

  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].offset, 512UL);
}

TEST_F(Dwc3EndpointsTestBase,
       PreHaltQueuedRequestsOnInterruptEndpointAbortInFifoOrderOnClearStall) {
  TriggerConnection();

  // Single-transfer Interrupt endpoint: Request 1 is active, Request 2 is pre-halt queued, and
  // Request 3 is queued while stalled. EndpointClearStall must abort Requests 1 and 2 in FIFO
  // order with ZX_ERR_IO_REFUSED and start Request 3 after DEPCSTALL.
  const uint8_t ep_address = 0x83;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kInterrupt, 64);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(2, 0, 64, fdescriptor::EndpointType::kInterrupt);
  WaitForState(ep_num, TransferState::kStartingSingle);
  QueueRequest(2, 64, 64, fdescriptor::EndpointType::kInterrupt);
  WaitForQueuedCount(ep_num, 1u);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 1); });
  WaitForState(ep_num, TransferState::kActiveSingle);

  fidl::WireResult stall_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_res.status());
  ASSERT_TRUE(stall_res.value().is_ok());

  QueueRequest(2, 128, 64, fdescriptor::EndpointType::kInterrupt);
  WaitForQueuedCount(ep_num, 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.server->halted_reqs.size(), 1u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
  });

  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto clear_done = std::make_shared<libsync::Completion>();
  async_dci->EndpointClearStall(ep_address)
      .ThenExactlyOnce(
          [clear_done](fidl::WireUnownedResult<fdci::UsbDci::EndpointClearStall>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            clear_done->Signal();
          });
  WaitForState(ep_num, TransferState::kCanceling);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return clear_done->signaled(); });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[0].offset, 0UL);
  EXPECT_EQ(completions[1].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[1].offset, 64UL);

  WaitForState(ep_num, TransferState::kStartingSingle);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 2); });
  WaitForState(ep_num, TransferState::kActiveSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);

  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].offset, 128UL);
}

TEST_F(Dwc3EndpointsTestBase,
       DeferredDisableClearsStallBeforeDalepenaAndHandlesTimeoutOrStuckCmdAct) {
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  fidl::WireSharedClient<fdci::UsbDci> async_dci;
  ASSERT_NO_FATAL_FAILURE(SetupBulkEndpointForActiveTransfer(ep_address, async_dci));

  enum class RegEvent : uint8_t { kClearStall, kDalepenaDisable };
  auto events = std::make_shared<std::vector<RegEvent>>();
  auto dalepena_val = std::make_shared<std::atomic<uint32_t>>(1u << ep_num);
  auto cmdact_stuck = std::make_shared<std::atomic<bool>>(false);
  auto latch_on_clear_stall = std::make_shared<std::atomic<bool>>(false);
  auto fail_clear_stall = std::make_shared<std::atomic<bool>>(false);
  auto last_cmd_status = std::make_shared<std::atomic<uint32_t>>(0u);

  auto cleanup_depcmd = DeferClearDepcmdCallbacks(ep_num);
  auto cleanup_dalepena = fit::defer([this] {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetReadCallback([] -> uint64_t { return 0; });
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([ep_num, events, dalepena_val, cmdact_stuck,
                                    latch_on_clear_stall, fail_clear_stall,
                                    last_cmd_status](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    depcmd.SetReadCallback([ep_num, cmdact_stuck, last_cmd_status] -> uint32_t {
      return DEPCMD::Get(ep_num)
          .FromValue(0)
          .set_CMDACT(cmdact_stuck->load() ? 1 : 0)
          .set_CMDSTATUS(last_cmd_status->load())
          .reg_value();
    });
    depcmd.SetWriteCallback([ep_num, events, cmdact_stuck, latch_on_clear_stall, fail_clear_stall,
                             last_cmd_status](uint64_t val_raw) {
      const auto cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
      if (cmd.CMDTYP() == DEPCMD::DEPCSTALL) {
        events->push_back(RegEvent::kClearStall);
        last_cmd_status->store(fail_clear_stall->load() ? 3u : 0u);
        if (latch_on_clear_stall->load()) {
          cmdact_stuck->store(true);
        }
      } else {
        last_cmd_status->store(0u);
      }
    });

    auto& dalepena = env.reg_region()[DALEPENA::Get().addr()];
    dalepena.SetReadCallback([dalepena_val] -> uint64_t { return dalepena_val->load(); });
    dalepena.SetWriteCallback([ep_num, events, dalepena_val](uint64_t val_raw) {
      const uint32_t prev = dalepena_val->exchange(static_cast<uint32_t>(val_raw));
      if ((prev & (1u << ep_num)) != 0 && (static_cast<uint32_t>(val_raw) & (1u << ep_num)) == 0) {
        events->push_back(RegEvent::kDalepenaDisable);
      }
    });
  });

  // 1. Deferred DisableEndpoint on an active stalled endpoint must issue DEPCSTALL strictly
  // before clearing the DALEPENA bit once DEPENDXFER completes.
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address));
  fidl::WireResult stall1_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall1_res.status());
  ASSERT_TRUE(stall1_res.value().is_ok());

  auto disable1_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce(
          [disable1_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            disable1_done->Signal();
          });
  WaitForState(ep_num, TransferState::kCanceling);
  WaitForHardwareIdleCallback(ep_num);
  dut_.RunInDriverContext([events](Dwc3&) { EXPECT_TRUE(events->empty()); });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil([&] { return disable1_done->signaled(); });
  dut_.RunInDriverContext([&](Dwc3& drv) {
    ASSERT_EQ(events->size(), 2u);
    EXPECT_EQ((*events)[0], RegEvent::kClearStall);
    EXPECT_EQ((*events)[1], RegEvent::kDalepenaDisable);
    EXPECT_FALSE(GetUserEndpoint(drv, ep_num).ep.stalled);
  });
  ASSERT_EQ(event_handler_.WaitForCompletions(1).size(), 1UL);

  // 2. When deferred DEPCSTALL times out (CMDACT stays latched), EpEnable(ep, false) must NOT
  // clear DALEPENA while CMDACT is active, and must still clear ep.stalled.
  dut_.RunInDriverContext([events](Dwc3&) { events->clear(); });
  ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address));
  fidl::WireResult stall2_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall2_res.status());
  ASSERT_TRUE(stall2_res.value().is_ok());

  latch_on_clear_stall->store(true);
  auto disable2_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce(
          [disable2_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            disable2_done->Signal();
          });
  WaitForState(ep_num, TransferState::kCanceling);
  WaitForHardwareIdleCallback(ep_num);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil([&] { return disable2_done->signaled(); });
  dut_.RunInDriverContext([&](Dwc3& drv) {
    ASSERT_EQ(events->size(), 1u);
    EXPECT_EQ((*events)[0], RegEvent::kClearStall);
    EXPECT_NE(dalepena_val->load() & (1u << ep_num), 0u);
    EXPECT_FALSE(GetUserEndpoint(drv, ep_num).ep.stalled);
  });
  ASSERT_EQ(event_handler_.WaitForCompletions(1).size(), 1UL);

  // 3. When deferred DEPCSTALL fails with non-zero CMDSTATUS (not a timeout), EpEnable(ep, false)
  // must still clear ep.stalled and disable DALEPENA.
  latch_on_clear_stall->store(false);
  cmdact_stuck->store(false);
  fail_clear_stall->store(false);
  last_cmd_status->store(0u);
  dut_.RunInDriverContext([events](Dwc3&) { events->clear(); });
  ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address));
  fidl::WireResult stall3_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall3_res.status());
  ASSERT_TRUE(stall3_res.value().is_ok());

  fail_clear_stall->store(true);
  auto disable3_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce(
          [disable3_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            disable3_done->Signal();
          });
  WaitForState(ep_num, TransferState::kCanceling);
  WaitForHardwareIdleCallback(ep_num);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  dut_.runtime().RunUntil([&] { return disable3_done->signaled(); });
  dut_.RunInDriverContext([&](Dwc3& drv) {
    ASSERT_EQ(events->size(), 2u);
    EXPECT_EQ((*events)[0], RegEvent::kClearStall);
    EXPECT_EQ((*events)[1], RegEvent::kDalepenaDisable);
    EXPECT_EQ(dalepena_val->load() & (1u << ep_num), 0u);
    EXPECT_FALSE(GetUserEndpoint(drv, ep_num).ep.stalled);
  });
  ASSERT_EQ(event_handler_.WaitForCompletions(1).size(), 1UL);

  // 4. When CMDACT is already stuck before EpReset on an idle stalled endpoint, EpEnable(ep,
  // false) must skip MMIO writes AND clear ep.stalled so a subsequent EpReset after CMDACT clears
  // does not issue a stray DEPCSTALL to the unconfigured endpoint.
  fail_clear_stall->store(false);
  last_cmd_status->store(0u);
  dut_.RunInDriverContext([events](Dwc3&) { events->clear(); });
  ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  fidl::WireResult stall4_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall4_res.status());
  ASSERT_TRUE(stall4_res.value().is_ok());

  cmdact_stuck->store(true);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    Dwc3TestHelper::EpReset(drv, uep.ep);
    EXPECT_FALSE(uep.ep.enabled);
    EXPECT_FALSE(uep.ep.stalled);
    EXPECT_TRUE(events->empty());
  });

  // Once CMDACT clears, a follow-up EpReset must disable DALEPENA without issuing DEPCSTALL.
  cmdact_stuck->store(false);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    Dwc3TestHelper::EpReset(drv, uep.ep);
    ASSERT_EQ(events->size(), 1u);
    EXPECT_EQ((*events)[0], RegEvent::kDalepenaDisable);
  });
}

TEST_F(Dwc3EndpointsTestBase,
       EndpointClearStallWhileIdleUnpinsDeferredVmosAndUpdatesInspectHaltedCount) {
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Queue a pre-halt request before XferNotReady and stall while idle so it moves into halted_reqs.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  fidl::WireResult stall_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_res.status());
  ASSERT_TRUE(stall_res.value().is_ok());

  // UnregisterVmos() while halted_reqs is non-empty must defer unpinning because
  // HasPendingRequests() includes halted_reqs.
  {
    uint64_t id = 1;
    fidl::WireResult unreg_res =
        ep_client_.wire_sync()->UnregisterVmos(fidl::VectorView<uint64_t>::FromExternal(&id, 1));
    ASSERT_OK(unreg_res.status());
    EXPECT_TRUE(unreg_res->failed_vmo_ids.empty());
  }

  const std::string ep_node_name = std::format("endpoint-0x{:02x}", ep_num);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.server->halted_reqs.size(), 1u);
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
    EXPECT_GT(uep.server->GetTotalPinnedBytes(), 0u);

    inspect::Inspector inspector = Dwc3TestHelper::RecordMetrics(drv);
    auto hierarchy = inspect::ReadFromVmo(inspector.DuplicateVmo()).take_value();
    const auto* ep_node = hierarchy.GetByPath({"endpoints", ep_node_name});
    ASSERT_NE(ep_node, nullptr);
    const auto* halted =
        ep_node->node().get_property<inspect::UintPropertyValue>("halted_reqs_count");
    ASSERT_NE(halted, nullptr);
    EXPECT_EQ(halted->value(), 1u);
  });

  // Clearing stall while idle must abort halted_reqs, update Inspect to 0, and call
  // OnEndpointIdle() to unpin the deferred VMO.
  fidl::WireResult clear_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(clear_res.status());
  ASSERT_TRUE(clear_res.value().is_ok());

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[0].offset, 0UL);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.server->halted_reqs.empty());
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(), 0u);

    inspect::Inspector inspector = Dwc3TestHelper::RecordMetrics(drv);
    auto hierarchy = inspect::ReadFromVmo(inspector.DuplicateVmo()).take_value();
    const auto* ep_node = hierarchy.GetByPath({"endpoints", ep_node_name});
    ASSERT_NE(ep_node, nullptr);
    const auto* halted =
        ep_node->node().get_property<inspect::UintPropertyValue>("halted_reqs_count");
    ASSERT_NE(halted, nullptr);
    EXPECT_EQ(halted->value(), 0u);
  });

  // Endpoint.CancelAll on an idle stalled endpoint takes the CancelTransfer idle path and must
  // also release deferred VMO pins and update Inspect once halted_reqs empties.
  auto stall_and_defer_vmo = [&](uint8_t vmo_id) {
    RegisterVmo(vmo_id, 4096);
    QueueRequest(vmo_id, 0, 512, fdescriptor::EndpointType::kBulk);
    WaitForQueuedCount(ep_num, 1u);

    fidl::WireResult s_res = dci_->EndpointSetStall(ep_address);
    ASSERT_OK(s_res.status());
    ASSERT_TRUE(s_res.value().is_ok());

    uint64_t id = vmo_id;
    fidl::WireResult unreg_res =
        ep_client_.wire_sync()->UnregisterVmos(fidl::VectorView<uint64_t>::FromExternal(&id, 1));
    ASSERT_OK(unreg_res.status());
    EXPECT_TRUE(unreg_res->failed_vmo_ids.empty());

    dut_.RunInDriverContext([&](Dwc3& drv) {
      const auto& uep = GetUserEndpoint(drv, ep_num);
      EXPECT_EQ(uep.server->halted_reqs.size(), 1u);
      EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
      EXPECT_GT(uep.server->GetTotalPinnedBytes(), 0u);
    });
  };

  ASSERT_NO_FATAL_FAILURE(stall_and_defer_vmo(2));
  auto ep_cancel_done = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then([ep_cancel_done](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
    EXPECT_TRUE(res.is_ok());
    ep_cancel_done->Signal();
  });
  dut_.runtime().RunUntil([&] { return ep_cancel_done->signaled(); });
  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_CANCELED);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.stalled);
    EXPECT_TRUE(uep.server->halted_reqs.empty());
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(), 0u);
  });

  // Clear stall and verify UsbDci.CancelAll on an idle stalled endpoint also unpins deferred VMOs.
  fidl::WireResult clear2_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(clear2_res.status());
  ASSERT_TRUE(clear2_res.value().is_ok());
  ASSERT_NO_FATAL_FAILURE(stall_and_defer_vmo(3));
  fidl::WireResult dci_cancel_res = dci_->CancelAll(ep_address);
  ASSERT_OK(dci_cancel_res.status());
  ASSERT_TRUE(dci_cancel_res.value().is_ok());
  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.stalled);
    EXPECT_TRUE(uep.server->halted_reqs.empty());
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(), 0u);
  });
}

TEST_F(Dwc3EndpointsTestBase,
       EndpointClearStallDuringInFlightStartWaitsForStartAndEndBeforeClearStall) {
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  fidl::WireSharedClient<fdci::UsbDci> async_dci;
  ASSERT_NO_FATAL_FAILURE(SetupBulkEndpointForActiveTransfer(ep_address, async_dci));

  auto clear_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto end_xfer_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, clear_stall_cmds, end_xfer_cmds](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    depcmd.SetReadCallback([] -> uint32_t { return 0; });
    depcmd.SetWriteCallback([ep_num, clear_stall_cmds, end_xfer_cmds](uint64_t val_raw) {
      const auto cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
      if (cmd.CMDTYP() == DEPCMD::DEPCSTALL) {
        clear_stall_cmds->fetch_add(1, std::memory_order_relaxed);
      } else if (cmd.CMDTYP() == DEPCMD::DEPENDXFER) {
        end_xfer_cmds->fetch_add(1, std::memory_order_relaxed);
      }
    });
  });

  // Queue Request 1 (starts kStartingOngoing) and pre-halt Request 2, stall synchronously, then
  // park post-halt Request 3 while DEPSTRTXFER has not yet completed.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingOngoing);
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  fidl::WireResult stall_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall_res.status());
  ASSERT_TRUE(stall_res.value().is_ok());

  QueueRequest(1, 1024, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  // EndpointClearStall during kStartingOngoing must transition to kPendingCancel without issuing
  // DEPENDXFER or DEPCSTALL yet.
  auto clear_done = std::make_shared<libsync::Completion>();
  async_dci->EndpointClearStall(ep_address)
      .ThenExactlyOnce(
          [clear_done](fidl::WireUnownedResult<fdci::UsbDci::EndpointClearStall>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            clear_done->Signal();
          });
  WaitForState(ep_num, TransferState::kPendingCancel);
  EXPECT_EQ(end_xfer_cmds->load(), 0u);
  EXPECT_EQ(clear_stall_cmds->load(), 0u);
  EXPECT_FALSE(clear_done->signaled());

  // Completing DEPSTRTXFER must issue DEPENDXFER (kCanceling) and still defer DEPCSTALL.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_EQ(end_xfer_cmds->load(), 1u);
  EXPECT_EQ(clear_stall_cmds->load(), 0u);
  EXPECT_FALSE(clear_done->signaled());

  // Completing DEPENDXFER must abort Requests 1 & 2 in FIFO order with ZX_ERR_IO_REFUSED, issue
  // DEPCSTALL, reply ZX_OK, and start parked Request 3.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return clear_done->signaled(); });
  EXPECT_EQ(clear_stall_cmds->load(), 1u);

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[0].offset, 0UL);
  EXPECT_EQ(completions[1].status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(completions[1].offset, 512UL);

  WaitForState(ep_num, TransferState::kStartingOngoing);
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId + 1); });
  WaitForState(ep_num, TransferState::kActiveOngoing);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
  WaitForActiveCount(ep_num, 0u);

  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].offset, 1024UL);
}

TEST_F(Dwc3EndpointsTestBase, QuiesceCoreSkipsClearStallOnStalledEndpointsWithUnconfirmedTransfer) {
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  fidl::WireSharedClient<fdci::UsbDci> async_dci;
  ASSERT_NO_FATAL_FAILURE(SetupBulkEndpointForActiveTransfer(ep_address, async_dci));

  auto clear_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto end_xfer_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  const uint32_t initial_dalepena = (1u << 0u) | (1u << 1u) | (1u << ep_num);
  auto dalepena_val = std::make_shared<std::atomic<uint32_t>>(initial_dalepena);
  auto pending_evntcount = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_depcmd = DeferClearDepcmdCallbacks(ep_num);
  auto cleanup_ep0 = DeferClearDepcmdCallbacks(0);
  auto cleanup_ep1 = DeferClearDepcmdCallbacks(1);
  auto cleanup_regs = fit::defer([this] {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetReadCallback([] -> uint64_t { return 0; });
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
      env.reg_region()[GEVNTCOUNT::Get(0).addr()].SetReadCallback([] -> uint64_t { return 0; });
      env.reg_region()[GEVNTCOUNT::Get(0).addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([ep_num, clear_stall_cmds, end_xfer_cmds, dalepena_val,
                                    pending_evntcount](Environment& env) {
    for (uint8_t ep : {uint8_t{0}, uint8_t{1}}) {
      env.reg_region()[DEPCMD::Get(ep).addr()].SetReadCallback([] -> uint32_t { return 0; });
    }
    auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    depcmd.SetReadCallback([] -> uint32_t { return 0; });
    depcmd.SetWriteCallback([ep_num, clear_stall_cmds, end_xfer_cmds](uint64_t val_raw) {
      const auto cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
      if (cmd.CMDTYP() == DEPCMD::DEPCSTALL) {
        clear_stall_cmds->fetch_add(1, std::memory_order_relaxed);
      } else if (cmd.CMDTYP() == DEPCMD::DEPENDXFER) {
        end_xfer_cmds->fetch_add(1, std::memory_order_relaxed);
      }
    });

    auto& dalepena = env.reg_region()[DALEPENA::Get().addr()];
    dalepena.SetReadCallback([dalepena_val] -> uint64_t { return dalepena_val->load(); });
    dalepena.SetWriteCallback(
        [dalepena_val](uint64_t val_raw) { dalepena_val->store(static_cast<uint32_t>(val_raw)); });

    auto& gevntcount = env.reg_region()[GEVNTCOUNT::Get(0).addr()];
    gevntcount.SetReadCallback(
        [pending_evntcount] -> uint64_t { return pending_evntcount->load(); });
    gevntcount.SetWriteCallback([pending_evntcount](uint64_t val_raw) {
      const uint32_t ack = GEVNTCOUNT::Get(0).FromValue(static_cast<uint32_t>(val_raw)).EVNTCOUNT();
      uint32_t cur = pending_evntcount->load();
      pending_evntcount->store(ack >= cur ? 0u : cur - ack);
    });
  });

  // 1. Stalled endpoint with unconfirmed start (kStartingOngoing), a held pre-halt request in
  // halted_reqs, and empty event ring: QuiesceCore() -> StopEvents() latches
  // dma_quiesce_uncertain, skips DEPCSTALL, clears ep.stalled, disables DALEPENA, and returns the
  // active request (offset 0) followed by the held pre-halt request (offset 512), both with
  // ZX_ERR_IO_NOT_PRESENT.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingOngoing);
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);
  fidl::WireResult stall1_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall1_res.status());
  ASSERT_TRUE(stall1_res.value().is_ok());
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.server->halted_reqs.size(), 1u);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::QuiesceCore(drv);
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.enabled);
    EXPECT_FALSE(uep.ep.stalled);
    EXPECT_TRUE(uep.ep.dma_quiesce_uncertain);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_TRUE(uep.server->halted_reqs.empty());
    EXPECT_EQ(clear_stall_cmds->load(), 0u);
    EXPECT_EQ(dalepena_val->load() & (1u << ep_num), 0u);
  });
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(2);
  ASSERT_EQ(completions.size(), 2UL);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(completions[0].offset, 0UL);
  EXPECT_EQ(completions[1].status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(completions[1].offset, 512UL);

  // 2. Stalled endpoint with unconfirmed cancel (kCanceling): QuiesceCore() -> StopEvents()
  // skips DEPCSTALL, clears ep.stalled, sets dma_quiesce_uncertain, and disables DALEPENA.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    GetUserEndpoint(drv, ep_num).ep.dma_quiesce_uncertain = false;
    Dwc3TestHelper::SetControllerStarted(drv, true);
  });
  ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address));
  fidl::WireResult stall2_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall2_res.status());
  ASSERT_TRUE(stall2_res.value().is_ok());

  auto cancel_done = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_done](fidl::Result<fendpoint::Endpoint::CancelAll>&) { cancel_done->Signal(); });
  WaitForState(ep_num, TransferState::kCanceling);
  dalepena_val->store(initial_dalepena);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::QuiesceCore(drv);
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.enabled);
    EXPECT_FALSE(uep.ep.stalled);
    EXPECT_TRUE(uep.ep.dma_quiesce_uncertain);
    EXPECT_EQ(clear_stall_cmds->load(), 0u);
    EXPECT_EQ(dalepena_val->load() & (1u << ep_num), 0u);
  });
  dut_.runtime().RunUntil([&] { return cancel_done->signaled(); });
  ASSERT_EQ(event_handler_.WaitForCompletions(1).size(), 1UL);

  // 3. Stalled endpoint with pending DEPSTRTXFER completion in the event ring during StopEvents():
  // StopEvents() issues DEPENDXFER (CMDIOC=0), clears ep.stalled without issuing DEPCSTALL, and
  // disables DALEPENA.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    GetUserEndpoint(drv, ep_num).ep.dma_quiesce_uncertain = false;
    Dwc3TestHelper::SetControllerStarted(drv, true);
  });
  ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, TransferState::kStartingOngoing);
  fidl::WireResult stall3_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall3_res.status());
  ASSERT_TRUE(stall3_res.value().is_ok());

  end_xfer_cmds->store(0);
  dalepena_val->store(initial_dalepena);
  const uint32_t start_cmplt_event =
      Dwc3TestHelper::MakeDepCmdCmpltEvent(ep_num, DEPCMD::DEPSTRTXFER, 0, kResourceId);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::PushEventToEventFifo(drv, start_cmplt_event);
    pending_evntcount->store(sizeof(uint32_t));
    Dwc3TestHelper::QuiesceCore(drv);
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.enabled);
    EXPECT_FALSE(uep.ep.stalled);
    EXPECT_EQ(end_xfer_cmds->load(), 1u);
    EXPECT_EQ(clear_stall_cmds->load(), 0u);
    EXPECT_EQ(dalepena_val->load() & (1u << ep_num), 0u);
  });
  ASSERT_EQ(event_handler_.WaitForCompletions(1).size(), 1UL);
}

TEST_F(Dwc3EndpointsTestBase, FailedEndTransferSkipsClearStallInDisableAndEndpointClearStall) {
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  fidl::WireSharedClient<fdci::UsbDci> async_dci;
  ASSERT_NO_FATAL_FAILURE(SetupBulkEndpointForActiveTransfer(ep_address, async_dci));

  auto clear_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto fail_end_xfer = std::make_shared<std::atomic<bool>>(false);
  auto last_cmd_status = std::make_shared<std::atomic<uint32_t>>(0);
  auto dalepena_val = std::make_shared<std::atomic<uint32_t>>(1u << ep_num);

  auto cleanup_depcmd = DeferClearDepcmdCallbacks(ep_num);
  auto cleanup_dalepena = fit::defer([this] {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetReadCallback([] -> uint64_t { return 0; });
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext(
      [ep_num, clear_stall_cmds, fail_end_xfer, last_cmd_status, dalepena_val](Environment& env) {
        auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
        depcmd.SetReadCallback([ep_num, last_cmd_status] -> uint32_t {
          return DEPCMD::Get(ep_num)
              .FromValue(0)
              .set_CMDACT(0)
              .set_CMDSTATUS(last_cmd_status->load())
              .reg_value();
        });
        depcmd.SetWriteCallback(
            [ep_num, clear_stall_cmds, fail_end_xfer, last_cmd_status](uint64_t val_raw) {
              const auto cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
              if (cmd.CMDTYP() == DEPCMD::DEPENDXFER && fail_end_xfer->load()) {
                last_cmd_status->store(3);
              } else {
                last_cmd_status->store(0);
              }
              if (cmd.CMDTYP() == DEPCMD::DEPCSTALL) {
                clear_stall_cmds->fetch_add(1, std::memory_order_relaxed);
              }
            });

        auto& dalepena = env.reg_region()[DALEPENA::Get().addr()];
        dalepena.SetReadCallback([dalepena_val] -> uint64_t { return dalepena_val->load(); });
        dalepena.SetWriteCallback([dalepena_val](uint64_t val_raw) {
          dalepena_val->store(static_cast<uint32_t>(val_raw));
        });
      });

  // 1. When DEPENDXFER fails with non-zero CMDSTATUS during EndpointClearStall,
  // dma_quiesce_uncertain is set and EndpointClearStall must return ZX_ERR_IO without issuing
  // DEPCSTALL.
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address));
  fidl::WireResult stall1_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall1_res.status());
  ASSERT_TRUE(stall1_res.value().is_ok());

  fail_end_xfer->store(true);
  fidl::WireResult clear_fail_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(clear_fail_res.status());
  ASSERT_TRUE(clear_fail_res.value().is_error());
  EXPECT_STATUS(clear_fail_res.value().error_value(), ZX_ERR_IO);
  EXPECT_EQ(clear_stall_cmds->load(), 0u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.dma_quiesce_uncertain);
    EXPECT_TRUE(uep.ep.stalled);
  });
  ASSERT_EQ(event_handler_.WaitForCompletions(1).size(), 1UL);

  // A follow-up EndpointClearStall while idle with dma_quiesce_uncertain still set must also
  // return ZX_ERR_IO without issuing DEPCSTALL.
  fidl::WireResult clear_idle_fail_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(clear_idle_fail_res.status());
  ASSERT_TRUE(clear_idle_fail_res.value().is_error());
  EXPECT_STATUS(clear_idle_fail_res.value().error_value(), ZX_ERR_IO);
  EXPECT_EQ(clear_stall_cmds->load(), 0u);

  // 2. DisableEndpoint on that stalled endpoint while dma_quiesce_uncertain is set must skip
  // DEPCSTALL, clear ep.stalled, and disable DALEPENA.
  fidl::WireResult disable1_res = dci_->DisableEndpoint(ep_address);
  ASSERT_OK(disable1_res.status());
  ASSERT_TRUE(disable1_res.value().is_ok());
  EXPECT_EQ(clear_stall_cmds->load(), 0u);
  EXPECT_EQ(dalepena_val->load() & (1u << ep_num), 0u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.enabled);
    EXPECT_FALSE(uep.ep.stalled);
  });

  // 3. When DEPENDXFER fails directly during DisableEndpoint on an active stalled endpoint,
  // EpEnable(ep, false) must skip DEPCSTALL, clear ep.stalled, and disable DALEPENA.
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { GetUserEndpoint(drv, ep_num).ep.dma_quiesce_uncertain = false; });
  fail_end_xfer->store(false);
  dalepena_val->store(1u << ep_num);
  ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address));
  fidl::WireResult stall2_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall2_res.status());
  ASSERT_TRUE(stall2_res.value().is_ok());

  fail_end_xfer->store(true);
  fidl::WireResult disable2_res = dci_->DisableEndpoint(ep_address);
  ASSERT_OK(disable2_res.status());
  ASSERT_TRUE(disable2_res.value().is_ok());
  EXPECT_EQ(clear_stall_cmds->load(), 0u);
  EXPECT_EQ(dalepena_val->load() & (1u << ep_num), 0u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.dma_quiesce_uncertain);
    EXPECT_FALSE(uep.ep.enabled);
    EXPECT_FALSE(uep.ep.stalled);
  });
  ASSERT_EQ(event_handler_.WaitForCompletions(1).size(), 1UL);
}

TEST_F(Dwc3EndpointsTestBase, DeferredClearStallPreservesClearPendInAcrossBusResetAndDisconnect) {
  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  fidl::WireSharedClient<fdci::UsbDci> async_dci;
  ASSERT_NO_FATAL_FAILURE(SetupBulkEndpointForActiveTransfer(ep_address, async_dci));

  auto clear_stall_cmds = std::make_shared<std::atomic<uint32_t>>(0);
  auto last_clear_stall_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup = DeferClearDepcmdCallbacks(ep_num);
  auto cleanup_ep0 = DeferClearDepcmdCallbacks(0);
  dut_.RunInEnvironmentTypeContext(
      [ep_num, clear_stall_cmds, last_clear_stall_val](Environment& env) {
        env.reg_region()[DEPCMD::Get(0).addr()].SetReadCallback([] -> uint32_t { return 0; });
        auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
        depcmd.SetReadCallback([] -> uint32_t { return 0; });
        depcmd.SetWriteCallback([ep_num, clear_stall_cmds, last_clear_stall_val](uint64_t val_raw) {
          const auto cmd = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw));
          if (cmd.CMDTYP() == DEPCMD::DEPCSTALL) {
            clear_stall_cmds->fetch_add(1, std::memory_order_relaxed);
            last_clear_stall_val->store(static_cast<uint32_t>(val_raw), std::memory_order_relaxed);
          }
        });
      });

  // 1. Bus reset while a stalled SuperSpeed IN endpoint has an active transfer on a core that
  // supports CLEARPENDIN (DWC_usb3 >= 2.60a / DWC_usb31): HandleResetEvent() clears
  // connection_speed_ before DEPENDXFER completes, so deferred DEPCSTALL must preserve
  // CLEARPENDIN=1 via the latched SuperSpeed flag.
  dut_.RunInDriverContext([](Dwc3& drv) {
    Dwc3TestHelper::SetSupportsClearPendIn(drv, true);
    Dwc3TestHelper::SetConnectionSpeed(drv, fdescriptor::UsbSpeed::kSuper);
  });
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address));
  fidl::WireResult stall1_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall1_res.status());
  ASSERT_TRUE(stall1_res.value().is_ok());

  dut_.RunInDriverContext([](Dwc3& drv) { Dwc3TestHelper::HandleResetEvent(drv); });
  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_EQ(clear_stall_cmds->load(), 0u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_EQ(Dwc3TestHelper::GetConnectionSpeed(drv), fdescriptor::UsbSpeed::kUndefined);
    EXPECT_TRUE(GetUserEndpoint(drv, ep_num).ep.deferred_clear_pend_in);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  EXPECT_EQ(clear_stall_cmds->load(), 1u);
  EXPECT_EQ(DEPCMD::Get(ep_num).FromValue(last_clear_stall_val->load()).CLEARPENDIN(), 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.stalled);
    EXPECT_FALSE(uep.ep.deferred_clear_pend_in);
  });
  ASSERT_EQ(event_handler_.WaitForCompletions(1).size(), 1UL);

  // 2. Disconnect event while a stalled EnhancedSuperSpeed IN endpoint has an active transfer:
  // HandleDisconnectedEvent() clears connection_speed_ before DEPENDXFER completes, so deferred
  // DEPCSTALL must also preserve CLEARPENDIN=1.
  ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 1024);
  dut_.RunInDriverContext([](Dwc3& drv) {
    Dwc3TestHelper::SetConnectionSpeed(drv, fdescriptor::UsbSpeed::kEnhancedSuper);
  });
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address, 1024));
  fidl::WireResult stall2_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall2_res.status());
  ASSERT_TRUE(stall2_res.value().is_ok());

  last_clear_stall_val->store(0);
  dut_.RunInDriverContext([](Dwc3& drv) { Dwc3TestHelper::HandleDisconnectedEvent(drv); });
  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_EQ(clear_stall_cmds->load(), 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_EQ(Dwc3TestHelper::GetConnectionSpeed(drv), fdescriptor::UsbSpeed::kUndefined);
    EXPECT_TRUE(GetUserEndpoint(drv, ep_num).ep.deferred_clear_pend_in);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  EXPECT_EQ(clear_stall_cmds->load(), 2u);
  EXPECT_EQ(DEPCMD::Get(ep_num).FromValue(last_clear_stall_val->load()).CLEARPENDIN(), 1u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.stalled);
    EXPECT_FALSE(uep.ep.deferred_clear_pend_in);
  });
  ASSERT_EQ(event_handler_.WaitForCompletions(1).size(), 1UL);

  // 3. On DWC_usb3 < 2.60a (!supports_clear_pend_in), deferred DEPCSTALL across a bus reset must
  // neither latch deferred_clear_pend_in nor set CLEARPENDIN=1.
  ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 1024);
  dut_.RunInDriverContext([](Dwc3& drv) {
    Dwc3TestHelper::SetSupportsClearPendIn(drv, false);
    Dwc3TestHelper::SetConnectionSpeed(drv, fdescriptor::UsbSpeed::kSuper);
  });
  ASSERT_NO_FATAL_FAILURE(StartActiveBulkTransfer(ep_address, 1024));
  fidl::WireResult stall3_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(stall3_res.status());
  ASSERT_TRUE(stall3_res.value().is_ok());

  last_clear_stall_val->store(0);
  dut_.RunInDriverContext([](Dwc3& drv) { Dwc3TestHelper::HandleResetEvent(drv); });
  WaitForState(ep_num, TransferState::kCanceling);
  EXPECT_EQ(clear_stall_cmds->load(), 2u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_EQ(Dwc3TestHelper::GetConnectionSpeed(drv), fdescriptor::UsbSpeed::kUndefined);
    EXPECT_FALSE(GetUserEndpoint(drv, ep_num).ep.deferred_clear_pend_in);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  WaitForState(ep_num, TransferState::kIdle);
  EXPECT_EQ(clear_stall_cmds->load(), 3u);
  EXPECT_EQ(DEPCMD::Get(ep_num).FromValue(last_clear_stall_val->load()).CLEARPENDIN(), 0u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.stalled);
    EXPECT_FALSE(uep.ep.deferred_clear_pend_in);
  });
  ASSERT_EQ(event_handler_.WaitForCompletions(1).size(), 1UL);
}

TEST_F(Dwc3EndpointsTestBase, QueueRequestsValidationRejectsOverflow) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  // Queue an OUT request whose region sizes overflow size_t into an MPS-aligned sum
  // (ZX_ERR_INVALID_ARGS).
  std::vector<frequest::Request> reqs;
  {
    frequest::BufferRegion r1;
    r1.vmo_id(1);
    r1.offset(0);
    r1.size(std::numeric_limits<size_t>::max() - 511);

    frequest::BufferRegion r2;
    r2.vmo_id(1);
    r2.offset(0);
    r2.size(1024);

    std::vector<frequest::BufferRegion> regions;
    regions.push_back(std::move(r1));
    regions.push_back(std::move(r2));

    frequest::Request req;
    req.data(std::move(regions));
    req.defer_completion(false);
    req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
    reqs.push_back(std::move(req));
  }

  ASSERT_TRUE(ep_client_->QueueRequests({std::move(reqs)}).is_ok());

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_INVALID_ARGS);
}

// Verifies that a Bulk OUT request at a non-MPS-aligned offset crossing a page boundary
// (splitting into 3996B + 100B physical segments whose total is MPS-aligned) succeeds.
TEST_P(Dwc3EndpointsTest, BulkOutUnalignedOffsetCrossPageSucceeds) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 8192);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 100, 4096, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);
  WaitForActiveCount(ep_num, 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 2u);

    const std::vector<dwc3_trb_t> trbs = uep.fifo.Read(2);
    ASSERT_EQ(trbs.size(), 2u);
    EXPECT_TRUE(trbs[0].control & TRB_HWO);
    EXPECT_TRUE(trbs[0].control & TRB_CHN);
    EXPECT_FALSE(trbs[0].control & TRB_IOC);
    EXPECT_EQ(TRB_BUFSIZ(trbs[0].status), 3996u);

    EXPECT_TRUE(trbs[1].control & TRB_HWO);
    EXPECT_FALSE(trbs[1].control & TRB_CHN);
    EXPECT_TRUE(trbs[1].control & TRB_IOC);
    EXPECT_EQ(TRB_BUFSIZ(trbs[1].status), 100u);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  if (enqueue_many) {
    WaitForActiveCount(ep_num, 0u);
  } else {
    WaitForState(ep_num, TransferState::kIdle);
  }

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 4096UL);
}

TEST_F(Dwc3EndpointsTestBase, EndpointSetAndClearStallPropagatesCommandError) {
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  auto mock_cmd_status = std::make_shared<std::atomic<uint32_t>>(1);
  auto cleanup_depcmd = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, mock_cmd_status](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    reg.SetReadCallback([ep_num, mock_cmd_status]() -> uint32_t {
      return DEPCMD::Get(ep_num)
          .FromValue(0)
          .set_CMDACT(0)
          .set_CMDSTATUS(mock_cmd_status->load())
          .reg_value();
    });
  });

  // DEPSSTALL failure must return the command error, leave ep.stalled == false, and leave queued
  // requests unheld in queued_reqs (not moved to halted_reqs).
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  fidl::WireResult fail_set_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(fail_set_res.status());
  ASSERT_TRUE(fail_set_res.value().is_error());
  EXPECT_STATUS(fail_set_res.value().error_value(), ZX_ERR_NO_RESOURCES);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.stalled);
    EXPECT_TRUE(uep.server->halted_reqs.empty());
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
  });

  // A subsequent DEPSSTALL succeeds, marks ep.stalled == true, and moves the pre-halt queued
  // request into halted_reqs.
  mock_cmd_status->store(0);
  fidl::WireResult set_res = dci_->EndpointSetStall(ep_address);
  ASSERT_OK(set_res.status());
  ASSERT_TRUE(set_res.value().is_ok());
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.stalled);
    EXPECT_EQ(uep.server->halted_reqs.size(), 1u);
    EXPECT_TRUE(uep.server->queued_reqs.empty());
  });

  // DEPCSTALL failure must return the command error, keep ep.stalled == true, leave halted_reqs
  // un-aborted, and not start queued transfers onto the still-stalled endpoint.
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  mock_cmd_status->store(3);
  fidl::WireResult fail_clear_res = dci_->EndpointClearStall(ep_address);
  ASSERT_OK(fail_clear_res.status());
  ASSERT_TRUE(fail_clear_res.value().is_error());
  EXPECT_STATUS(fail_clear_res.value().error_value(), ZX_ERR_IO);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.stalled);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_EQ(uep.server->halted_reqs.size(), 1u);
    EXPECT_EQ(uep.server->queued_reqs.size(), 1u);
    EXPECT_TRUE(uep.ep.command_failures > 0);
  });
}

TEST_P(Dwc3EndpointsTest, HandleResetEventKeepsEp0EnabledAndArmedWhenAlreadyInSetup) {
  const bool enqueue_many = GetParam();

  auto dalepena_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto track_ep0_dalepena_clear = std::make_shared<std::atomic<bool>>(false);
  auto ep0_dalepena_cleared = std::make_shared<std::atomic<bool>>(false);
  auto cleanup_dalepena = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetReadCallback([]() -> uint64_t { return 0; });
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });
  dut_.RunInEnvironmentTypeContext(
      [dalepena_val, track_ep0_dalepena_clear, ep0_dalepena_cleared](Environment& env) {
        auto& reg = env.reg_region()[DALEPENA::Get().addr()];
        reg.SetReadCallback([dalepena_val]() -> uint64_t { return dalepena_val->load(); });
        reg.SetWriteCallback(
            [dalepena_val, track_ep0_dalepena_clear, ep0_dalepena_cleared](uint64_t raw) {
              uint32_t val = static_cast<uint32_t>(raw);
              dalepena_val->store(val);
              if (track_ep0_dalepena_clear->load() && (val & 0x3u) != 0x3u) {
                ep0_dalepena_cleared->store(true);
              }
            });
      });

  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  auto start_user_bulk_transfer = [&]() {
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
    dut_.runtime().RunUntilIdle();
    QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
    WaitForActiveCount(ep_num, 1);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
    WaitForState(ep_num,
                 enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);
  };

  start_user_bulk_transfer();
  ASSERT_EQ(dalepena_val->load() & ((1u << 0) | (1u << 1) | (1u << ep_num)),
            (1u << 0) | (1u << 1) | (1u << ep_num));
  track_ep0_dalepena_clear->store(true);

  auto ep0_depstartcfg_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_dependxfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_depstrtxfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_depcstall_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  auto cleanup_depcmd1 = DeferClearDepcmdCallbacks(1);
  dut_.RunInEnvironmentTypeContext([ep0_depstartcfg_count, ep0_dependxfer_count,
                                    ep0_depstrtxfer_count, ep0_depcstall_count](Environment& env) {
    for (uint8_t ep : {uint8_t{0}, uint8_t{1}}) {
      auto& reg = env.reg_region()[DEPCMD::Get(ep).addr()];
      reg.SetReadCallback([]() -> uint64_t { return 0; });
      reg.SetWriteCallback([ep, ep0_depstartcfg_count, ep0_dependxfer_count, ep0_depstrtxfer_count,
                            ep0_depcstall_count](uint64_t raw) {
        uint32_t cmd_typ = DEPCMD::Get(ep).FromValue(static_cast<uint32_t>(raw)).CMDTYP();
        if (cmd_typ == DEPCMD::DEPSTARTCFG) {
          ep0_depstartcfg_count->fetch_add(1);
        } else if (cmd_typ == DEPCMD::DEPENDXFER) {
          ep0_dependxfer_count->fetch_add(1);
        } else if (cmd_typ == DEPCMD::DEPSTRTXFER) {
          ep0_depstrtxfer_count->fetch_add(1);
        } else if (cmd_typ == DEPCMD::DEPCSTALL) {
          ep0_depcstall_count->fetch_add(1);
        }
      });
    }
  });

  // Phase 1: EP0 already armed in Setup with kStartingSingle while user bulk EP is active.
  dwc3_trb_t* setup_trb_before = nullptr;
  uint64_t gen_before = 0;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    ASSERT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    ASSERT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kStartingSingle);
    setup_trb_before = Dwc3TestHelper::GetCurrentReadTrb(drv);
    ASSERT_NE(setup_trb_before, nullptr);
    EXPECT_EQ(TRB_TRBCTL(setup_trb_before->control), static_cast<uint32_t>(TRB_TRBCTL_SETUP));
    EXPECT_NE(setup_trb_before->control & TRB_HWO, 0u);
    EXPECT_EQ(Dwc3TestHelper::GetEpQueuedTrbs(drv, 0), 1u);

    // Stall ep0_.out in Setup state (simulating unexpected XferNotReady(Data)).
    Dwc3TestHelper::HandleEp0TransferNotReadyEvent(drv, 0, DEPEVT_XFER_NOT_READY_STAGE_DATA);
    ASSERT_TRUE(Dwc3TestHelper::IsEp0OutStalled(drv));
    gen_before = Dwc3TestHelper::GetEp0SetupGeneration(drv);

    Dwc3TestHelper::HandleResetEvent(drv);

    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kStartingSingle);
    EXPECT_EQ(Dwc3TestHelper::GetCurrentReadTrb(drv), setup_trb_before);
    EXPECT_EQ(TRB_TRBCTL(setup_trb_before->control), static_cast<uint32_t>(TRB_TRBCTL_SETUP));
    EXPECT_NE(setup_trb_before->control & TRB_HWO, 0u);
    EXPECT_EQ(Dwc3TestHelper::GetEpQueuedTrbs(drv, 0), 1u);
    EXPECT_GT(Dwc3TestHelper::GetEp0SetupGeneration(drv), gen_before);
    EXPECT_FALSE(Dwc3TestHelper::IsEp0OutStalled(drv));
  });
  EXPECT_FALSE(ep0_dalepena_cleared->load());
  EXPECT_EQ(dalepena_val->load() & 0x3u, 0x3u);
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);
  EXPECT_EQ(ep0_dependxfer_count->load(), 0u);
  EXPECT_EQ(ep0_depstrtxfer_count->load(), 0u);
  EXPECT_EQ(ep0_depcstall_count->load(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);

  // Phase 2: EP0 armed in Setup with kActiveSingle while user bulk EP is active.
  dut_.RunInDriverContext([](Dwc3& drv) { TriggerEpTransferStarted(drv, 0, 1); });
  ASSERT_NO_FATAL_FAILURE(ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512));
  start_user_bulk_transfer();

  dut_.RunInDriverContext([&](Dwc3& drv) {
    ASSERT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    ASSERT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kActiveSingle);
    ASSERT_EQ(Dwc3TestHelper::GetEpRsrcId(drv, 0), 1u);
    Dwc3TestHelper::HandleEp0TransferNotReadyEvent(drv, 0, DEPEVT_XFER_NOT_READY_STAGE_DATA);
    ASSERT_TRUE(Dwc3TestHelper::IsEp0OutStalled(drv));
    const uint64_t gen_before_2 = Dwc3TestHelper::GetEp0SetupGeneration(drv);

    Dwc3TestHelper::HandleResetEvent(drv);

    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kActiveSingle);
    EXPECT_EQ(Dwc3TestHelper::GetEpRsrcId(drv, 0), 1u);
    EXPECT_EQ(Dwc3TestHelper::GetCurrentReadTrb(drv), setup_trb_before);
    EXPECT_EQ(TRB_TRBCTL(setup_trb_before->control), static_cast<uint32_t>(TRB_TRBCTL_SETUP));
    EXPECT_NE(setup_trb_before->control & TRB_HWO, 0u);
    EXPECT_EQ(Dwc3TestHelper::GetEpQueuedTrbs(drv, 0), 1u);
    EXPECT_GT(Dwc3TestHelper::GetEp0SetupGeneration(drv), gen_before_2);
    EXPECT_FALSE(Dwc3TestHelper::IsEp0OutStalled(drv));
  });
  EXPECT_FALSE(ep0_dalepena_cleared->load());
  EXPECT_EQ(dalepena_val->load() & 0x3u, 0x3u);
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);
  EXPECT_EQ(ep0_dependxfer_count->load(), 0u);
  EXPECT_EQ(ep0_depstrtxfer_count->load(), 0u);
  EXPECT_EQ(ep0_depcstall_count->load(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_P(Dwc3EndpointsTest, HandleResetEventMidControlTransferImmediatelyRearmsEp0WhileUserEpBusy) {
  const bool enqueue_many = GetParam();

  auto dalepena_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto track_ep0_dalepena_clear = std::make_shared<std::atomic<bool>>(false);
  auto ep0_dalepena_cleared = std::make_shared<std::atomic<bool>>(false);
  auto cleanup_dalepena = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetReadCallback([]() -> uint64_t { return 0; });
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });
  dut_.RunInEnvironmentTypeContext(
      [dalepena_val, track_ep0_dalepena_clear, ep0_dalepena_cleared](Environment& env) {
        auto& reg = env.reg_region()[DALEPENA::Get().addr()];
        reg.SetReadCallback([dalepena_val]() -> uint64_t { return dalepena_val->load(); });
        reg.SetWriteCallback(
            [dalepena_val, track_ep0_dalepena_clear, ep0_dalepena_cleared](uint64_t raw) {
              uint32_t val = static_cast<uint32_t>(raw);
              dalepena_val->store(val);
              if (track_ep0_dalepena_clear->load() && (val & 0x3u) != 0x3u) {
                ep0_dalepena_cleared->store(true);
              }
            });
      });

  TriggerConnection();
  dut_.RunInDriverContext([](Dwc3& drv) { TriggerEpTransferStarted(drv, 0, 1); });

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  auto start_user_bulk_transfer = [&]() {
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
    dut_.runtime().RunUntilIdle();
    QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
    WaitForActiveCount(ep_num, 1);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
    WaitForState(ep_num,
                 enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);
  };

  ASSERT_EQ(dalepena_val->load() & 0x3u, 0x3u);
  track_ep0_dalepena_clear->store(true);

  auto ep0_depstartcfg_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_out_end_xfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_out_last_end_xfer_cmd = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_out_start_xfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_in_end_xfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_in_last_end_xfer_cmd = std::make_shared<std::atomic<uint32_t>>(0);
  auto user_ep_end_xfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto assert_ended_before_start = std::make_shared<std::atomic<bool>>(false);
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  auto cleanup_depcmd1 = DeferClearDepcmdCallbacks(1);
  auto cleanup_depcmd_user = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, ep0_depstartcfg_count, ep0_out_end_xfer_count,
                                    ep0_out_last_end_xfer_cmd, ep0_out_start_xfer_count,
                                    ep0_in_end_xfer_count, ep0_in_last_end_xfer_cmd,
                                    user_ep_end_xfer_count,
                                    assert_ended_before_start](Environment& env) {
    auto& reg0 = env.reg_region()[DEPCMD::Get(0).addr()];
    reg0.SetReadCallback([]() -> uint64_t { return 0; });
    reg0.SetWriteCallback([ep0_depstartcfg_count, ep0_out_end_xfer_count, ep0_out_last_end_xfer_cmd,
                           ep0_out_start_xfer_count, ep0_in_end_xfer_count, user_ep_end_xfer_count,
                           assert_ended_before_start](uint64_t val) {
      uint32_t cmd_val = static_cast<uint32_t>(val);
      uint32_t cmd_typ = DEPCMD::Get(0).FromValue(cmd_val).CMDTYP();
      if (cmd_typ == DEPCMD::DEPSTARTCFG) {
        ep0_depstartcfg_count->fetch_add(1);
      } else if (cmd_typ == DEPCMD::DEPENDXFER) {
        ep0_out_end_xfer_count->fetch_add(1);
        ep0_out_last_end_xfer_cmd->store(cmd_val);
      } else if (cmd_typ == DEPCMD::DEPSTRTXFER) {
        if (assert_ended_before_start->load()) {
          EXPECT_EQ(ep0_out_end_xfer_count->load() + ep0_in_end_xfer_count->load(), 1u);
          EXPECT_EQ(user_ep_end_xfer_count->load(), 0u);
        }
        ep0_out_start_xfer_count->fetch_add(1);
      }
    });
    auto& reg1 = env.reg_region()[DEPCMD::Get(1).addr()];
    reg1.SetReadCallback([]() -> uint64_t { return 0; });
    reg1.SetWriteCallback(
        [ep0_depstartcfg_count, ep0_in_end_xfer_count, ep0_in_last_end_xfer_cmd](uint64_t val) {
          uint32_t cmd_val = static_cast<uint32_t>(val);
          uint32_t cmd_typ = DEPCMD::Get(1).FromValue(cmd_val).CMDTYP();
          if (cmd_typ == DEPCMD::DEPSTARTCFG) {
            ep0_depstartcfg_count->fetch_add(1);
          } else if (cmd_typ == DEPCMD::DEPENDXFER) {
            ep0_in_end_xfer_count->fetch_add(1);
            ep0_in_last_end_xfer_cmd->store(cmd_val);
          }
        });
    auto& reg_user = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    reg_user.SetReadCallback([]() -> uint64_t { return 0; });
    reg_user.SetWriteCallback([ep_num, ep0_out_start_xfer_count, user_ep_end_xfer_count,
                               assert_ended_before_start](uint64_t val) {
      uint32_t cmd_typ = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val)).CMDTYP();
      if (cmd_typ == DEPCMD::DEPENDXFER && assert_ended_before_start->load()) {
        EXPECT_EQ(ep0_out_start_xfer_count->load(), 1u);
        user_ep_end_xfer_count->fetch_add(1);
      }
    });
  });

  // Phase 1: EP0 mid-control DataOut active on EP0 OUT while user bulk EP is active.
  start_user_bulk_transfer();
  constexpr uint32_t kDataOutRsrcId = 5;
  constexpr uint32_t kNewSetupRsrcId1 = 6;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    fdescriptor::wire::UsbSetup data_out_setup{
        .bm_request_type = 0x40,
        .b_request = 0x01,
        .w_value = 0,
        .w_index = 0,
        .w_length = 64,
    };
    Dwc3TestHelper::SimulateSetupReceived(drv, data_out_setup);
    TriggerEpTransferStarted(drv, 0, kDataOutRsrcId);
    ASSERT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::DataOut);
    ASSERT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kActiveSingle);
    ASSERT_EQ(Dwc3TestHelper::GetEpRsrcId(drv, 0), kDataOutRsrcId);
  });

  ep0_depstartcfg_count->store(0);
  ep0_out_end_xfer_count->store(0);
  ep0_out_start_xfer_count->store(0);
  ep0_in_end_xfer_count->store(0);
  user_ep_end_xfer_count->store(0);
  assert_ended_before_start->store(true);

  // Fire HandleResetEvent(): EP0 must cancel DataOut and immediately arm a new SETUP TRB BEFORE
  // the user bulk endpoint finishes its DEPENDXFER.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleResetEvent(drv);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kStartingSingle);
    dwc3_trb_t* trb = Dwc3TestHelper::GetCurrentReadTrb(drv);
    ASSERT_NE(trb, nullptr);
    EXPECT_EQ(TRB_TRBCTL(trb->control), static_cast<uint32_t>(TRB_TRBCTL_SETUP));
    EXPECT_NE(trb->control & TRB_HWO, 0u);
    EXPECT_EQ(Dwc3TestHelper::GetEpQueuedTrbs(drv, 0), 1u);
  });
  EXPECT_FALSE(ep0_dalepena_cleared->load());
  EXPECT_EQ(dalepena_val->load() & 0x3u, 0x3u);
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);
  EXPECT_EQ(ep0_out_end_xfer_count->load(), 1u);
  EXPECT_EQ(ep0_out_start_xfer_count->load(), 1u);
  EXPECT_EQ(user_ep_end_xfer_count->load(), 1u);
  auto data_out_end = DEPCMD::Get(0).FromValue(ep0_out_last_end_xfer_cmd->load());
  EXPECT_EQ(data_out_end.COMMANDPARAM(), kDataOutRsrcId);
  EXPECT_EQ(data_out_end.CMDIOC(), 0u);

  // New SETUP transfer can become active even while the user endpoint is still canceling.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferStarted(drv, 0, kNewSetupRsrcId1);
    EXPECT_EQ(GetUserEndpoint(drv, ep_num).ep.transfer_state, TransferState::kCanceling);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kActiveSingle);
    EXPECT_EQ(Dwc3TestHelper::GetEpRsrcId(drv, 0), kNewSetupRsrcId1);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);

  // Phase 2: EP0 mid-control Status active on EP0 IN while user bulk EP is active.
  assert_ended_before_start->store(false);
  ASSERT_NO_FATAL_FAILURE(ConfigureEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512));
  start_user_bulk_transfer();
  constexpr uint32_t kStatusInRsrcId = 7;
  constexpr uint32_t kNewSetupRsrcId2 = 8;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    fdescriptor::wire::UsbSetup set_addr_setup{
        .bm_request_type = kStandardDeviceOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetAddress),
        .w_value = 7,
        .w_index = 0,
        .w_length = 0,
    };
    Dwc3TestHelper::SimulateSetupReceived(drv, set_addr_setup);
    Dwc3TestHelper::HandleEp0TransferNotReadyEvent(drv, 1, DEPEVT_XFER_NOT_READY_STAGE_STATUS);
    TriggerEpTransferStarted(drv, 1, kStatusInRsrcId);
    ASSERT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Status);
    ASSERT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 1), TransferState::kActiveSingle);
    ASSERT_EQ(Dwc3TestHelper::GetEpRsrcId(drv, 1), kStatusInRsrcId);
  });

  ep0_depstartcfg_count->store(0);
  ep0_out_end_xfer_count->store(0);
  ep0_out_start_xfer_count->store(0);
  ep0_in_end_xfer_count->store(0);
  user_ep_end_xfer_count->store(0);
  assert_ended_before_start->store(true);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleResetEvent(drv);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kStartingSingle);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 1), TransferState::kIdle);
    dwc3_trb_t* trb = Dwc3TestHelper::GetCurrentReadTrb(drv);
    ASSERT_NE(trb, nullptr);
    EXPECT_EQ(TRB_TRBCTL(trb->control), static_cast<uint32_t>(TRB_TRBCTL_SETUP));
    EXPECT_NE(trb->control & TRB_HWO, 0u);
    EXPECT_EQ(Dwc3TestHelper::GetEpQueuedTrbs(drv, 0), 1u);
  });
  EXPECT_FALSE(ep0_dalepena_cleared->load());
  EXPECT_EQ(dalepena_val->load() & 0x3u, 0x3u);
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);
  EXPECT_EQ(ep0_out_end_xfer_count->load(), 0u);
  EXPECT_EQ(ep0_in_end_xfer_count->load(), 1u);
  EXPECT_EQ(ep0_out_start_xfer_count->load(), 1u);
  EXPECT_EQ(user_ep_end_xfer_count->load(), 1u);
  auto status_in_end = DEPCMD::Get(1).FromValue(ep0_in_last_end_xfer_cmd->load());
  EXPECT_EQ(status_in_end.COMMANDPARAM(), kStatusInRsrcId);
  EXPECT_EQ(status_in_end.CMDIOC(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferStarted(drv, 0, kNewSetupRsrcId2);
    TriggerEpTransferEnded(drv, ep_num);
  });
  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_P(Dwc3EndpointsTest, HandleConnectionDoneUpdatesEp0MpsImmediatelyWhileUserEpBusy) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  dut_.RunInDriverContext([](Dwc3& drv) {
    TriggerEpTransferStarted(drv, 0, 1);
    ASSERT_EQ(Dwc3TestHelper::GetEp0OutMaxPacketSize(drv), uint16_t{512});
    ASSERT_EQ(Dwc3TestHelper::GetEp0InMaxPacketSize(drv), uint16_t{512});
  });

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  auto last_par0 = std::make_shared<std::array<std::atomic<uint32_t>, 2>>();
  auto depcfg_par0 = std::make_shared<std::array<std::atomic<uint32_t>, 2>>();
  auto depcfg_count = std::make_shared<std::array<std::atomic<uint32_t>, 2>>();
  auto ep0_depstartcfg_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_depstrtxfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  auto cleanup_depcmd1 = DeferClearDepcmdCallbacks(1);
  auto cleanup_par0 = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DEPCMDPAR0::Get(0).addr()].SetWriteCallback([](uint64_t) {});
      env.reg_region()[DEPCMDPAR0::Get(1).addr()].SetWriteCallback([](uint64_t) {});
    });
  });
  auto restore_dsts = DeferClearDstsCallback();
  dut_.RunInEnvironmentTypeContext([last_par0, depcfg_par0, depcfg_count, ep0_depstartcfg_count,
                                    ep0_depstrtxfer_count](Environment& env) {
    for (uint8_t ep : {uint8_t{0}, uint8_t{1}}) {
      env.reg_region()[DEPCMDPAR0::Get(ep).addr()].SetWriteCallback(
          [ep, last_par0](uint64_t raw) { (*last_par0)[ep].store(static_cast<uint32_t>(raw)); });
      auto& depcmd = env.reg_region()[DEPCMD::Get(ep).addr()];
      depcmd.SetReadCallback([]() -> uint64_t { return 0; });
      depcmd.SetWriteCallback([ep, last_par0, depcfg_par0, depcfg_count, ep0_depstartcfg_count,
                               ep0_depstrtxfer_count](uint64_t raw) {
        uint32_t cmd_typ = DEPCMD::Get(ep).FromValue(static_cast<uint32_t>(raw)).CMDTYP();
        if (cmd_typ == DEPCMD::DEPCFG) {
          (*depcfg_par0)[ep].store((*last_par0)[ep].load());
          (*depcfg_count)[ep].fetch_add(1);
        } else if (cmd_typ == DEPCMD::DEPSTARTCFG) {
          ep0_depstartcfg_count->fetch_add(1);
        } else if (cmd_typ == DEPCMD::DEPSTRTXFER) {
          ep0_depstrtxfer_count->fetch_add(1);
        }
      });
    }
    env.reg_region()[DSTS::Get().addr()].SetReadCallback([]() -> uint32_t {
      return DSTS::Get().FromValue(0).set_CONNECTSPD(DSTS::CONNECTSPD_HIGH).reg_value();
    });
  });

  // Bus reset starts canceling ep_num while keeping EP0 enabled.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleResetEvent(drv);
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_TRUE(uep.on_idle_callbacks.empty());
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
  });

  // Connection Done while ep_num is still kCanceling: DEPCFG(ACTION_MODIFY) must update both
  // ep0_.out and ep0_.in max_packet_size to 64 immediately without waiting for ep_num to idle.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerConnectionDone(drv);
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_TRUE(uep.on_idle_callbacks.empty());
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEp0OutMaxPacketSize(drv), uint16_t{64});
    EXPECT_EQ(Dwc3TestHelper::GetEp0InMaxPacketSize(drv), uint16_t{64});
  });
  EXPECT_EQ((*depcfg_count)[0].load(), 1u);
  EXPECT_EQ((*depcfg_count)[1].load(), 1u);
  auto par0_out = DEPCFG_DEPCMDPAR0::Get(0).FromValue((*depcfg_par0)[0].load());
  EXPECT_EQ(par0_out.ACTION(), DEPCFG_DEPCMDPAR0::ACTION_MODIFY);
  EXPECT_EQ(par0_out.MAX_PACKET_SIZE(), 64u);
  auto par0_in = DEPCFG_DEPCMDPAR0::Get(1).FromValue((*depcfg_par0)[1].load());
  EXPECT_EQ(par0_in.ACTION(), DEPCFG_DEPCMDPAR0::ACTION_MODIFY);
  EXPECT_EQ(par0_in.MAX_PACKET_SIZE(), 64u);
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);
  EXPECT_EQ(ep0_depstrtxfer_count->load(), 0u);

  // Completing the user endpoint cancel does not re-run DEPCFG or Ep0Start.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_EQ(Dwc3TestHelper::GetEp0OutMaxPacketSize(drv), uint16_t{64});
    EXPECT_EQ(Dwc3TestHelper::GetEp0InMaxPacketSize(drv), uint16_t{64});
  });
  EXPECT_EQ((*depcfg_count)[0].load(), 1u);
  EXPECT_EQ((*depcfg_count)[1].load(), 1u);
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);
  EXPECT_EQ(ep0_depstrtxfer_count->load(), 0u);

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_P(Dwc3EndpointsTest, HandleDisconnectedEventKeepsEp0EnabledAndArmed) {
  const bool enqueue_many = GetParam();

  auto dalepena_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto track_ep0_dalepena_clear = std::make_shared<std::atomic<bool>>(false);
  auto ep0_dalepena_cleared = std::make_shared<std::atomic<bool>>(false);
  auto cleanup_dalepena = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetReadCallback([]() -> uint64_t { return 0; });
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });
  dut_.RunInEnvironmentTypeContext(
      [dalepena_val, track_ep0_dalepena_clear, ep0_dalepena_cleared](Environment& env) {
        auto& reg = env.reg_region()[DALEPENA::Get().addr()];
        reg.SetReadCallback([dalepena_val]() -> uint64_t { return dalepena_val->load(); });
        reg.SetWriteCallback(
            [dalepena_val, track_ep0_dalepena_clear, ep0_dalepena_cleared](uint64_t raw) {
              uint32_t val = static_cast<uint32_t>(raw);
              dalepena_val->store(val);
              if (track_ep0_dalepena_clear->load() && (val & 0x3u) != 0x3u) {
                ep0_dalepena_cleared->store(true);
              }
            });
      });

  TriggerConnection();
  dut_.RunInDriverContext([](Dwc3& drv) { TriggerEpTransferStarted(drv, 0, 1); });

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  ASSERT_EQ(dalepena_val->load() & ((1u << 0) | (1u << 1) | (1u << ep_num)),
            (1u << 0) | (1u << 1) | (1u << ep_num));
  track_ep0_dalepena_clear->store(true);

  auto ep0_depstartcfg_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_dependxfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_depstrtxfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  auto cleanup_depcmd1 = DeferClearDepcmdCallbacks(1);
  dut_.RunInEnvironmentTypeContext(
      [ep0_depstartcfg_count, ep0_dependxfer_count, ep0_depstrtxfer_count](Environment& env) {
        for (uint8_t ep : {uint8_t{0}, uint8_t{1}}) {
          auto& reg = env.reg_region()[DEPCMD::Get(ep).addr()];
          reg.SetReadCallback([]() -> uint64_t { return 0; });
          reg.SetWriteCallback(
              [ep, ep0_depstartcfg_count, ep0_dependxfer_count, ep0_depstrtxfer_count](uint64_t v) {
                uint32_t cmd_typ = DEPCMD::Get(ep).FromValue(static_cast<uint32_t>(v)).CMDTYP();
                if (cmd_typ == DEPCMD::DEPSTARTCFG) {
                  ep0_depstartcfg_count->fetch_add(1);
                } else if (cmd_typ == DEPCMD::DEPENDXFER) {
                  ep0_dependxfer_count->fetch_add(1);
                } else if (cmd_typ == DEPCMD::DEPSTRTXFER) {
                  ep0_depstrtxfer_count->fetch_add(1);
                }
              });
        }
      });

  dwc3_trb_t* setup_trb_before = nullptr;
  uint64_t gen_before = 0;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    ASSERT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    ASSERT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kActiveSingle);
    setup_trb_before = Dwc3TestHelper::GetCurrentReadTrb(drv);
    ASSERT_NE(setup_trb_before, nullptr);
    gen_before = Dwc3TestHelper::GetEp0SetupGeneration(drv);

    Dwc3TestHelper::HandleDisconnectedEvent(drv);

    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, ep_num));
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_EQ(Dwc3TestHelper::GetConnectionSpeed(drv), fdescriptor::UsbSpeed::kUndefined);

    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kActiveSingle);
    EXPECT_EQ(Dwc3TestHelper::GetEpRsrcId(drv, 0), 1u);
    EXPECT_EQ(Dwc3TestHelper::GetCurrentReadTrb(drv), setup_trb_before);
    EXPECT_EQ(TRB_TRBCTL(setup_trb_before->control), static_cast<uint32_t>(TRB_TRBCTL_SETUP));
    EXPECT_NE(setup_trb_before->control & TRB_HWO, 0u);
    EXPECT_GT(Dwc3TestHelper::GetEp0SetupGeneration(drv), gen_before);
  });
  EXPECT_FALSE(ep0_dalepena_cleared->load());
  EXPECT_EQ(dalepena_val->load() & 0x3u, 0x3u);
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);
  EXPECT_EQ(ep0_dependxfer_count->load(), 0u);
  EXPECT_EQ(ep0_depstrtxfer_count->load(), 0u);

  // Completing the user endpoint cancel clears ep_num's DALEPENA bit while leaving DALEPENA[1:0]
  // enabled.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, ep_num));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
  });
  EXPECT_FALSE(ep0_dalepena_cleared->load());
  EXPECT_EQ(dalepena_val->load() & (1u << ep_num), 0u);
  EXPECT_EQ(dalepena_val->load() & 0x3u, 0x3u);

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_P(Dwc3EndpointsTest, BusResetWithDisabledEp0DefersEp0StartUntilUserEndpointsIdle) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  dut_.RunInDriverContext([](Dwc3& drv) { TriggerEpTransferStarted(drv, 0, 1); });

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  auto ep0_depstartcfg_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  dut_.RunInEnvironmentTypeContext([ep0_depstartcfg_count](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(0).addr()];
    reg.SetReadCallback([]() -> uint64_t { return 0; });
    reg.SetWriteCallback([ep0_depstartcfg_count](uint64_t v) {
      if (DEPCMD::Get(0).FromValue(static_cast<uint32_t>(v)).CMDTYP() == DEPCMD::DEPSTARTCFG) {
        ep0_depstartcfg_count->fetch_add(1);
      }
    });
  });

  // Simulate EP0 unexpectedly disabled before a bus reset while a user endpoint is active.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::Ep0Reset(drv);
    ASSERT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    const uint64_t gen_before = Dwc3TestHelper::GetEp0SetupGeneration(drv);

    Dwc3TestHelper::HandleResetEvent(drv);

    // User endpoint is still canceling; EP0 setup_generation must still advance synchronously
    // while fallback Ep0Start() (DEPSTARTCFG(0)) is deferred.
    EXPECT_EQ(GetUserEndpoint(drv, ep_num).ep.transfer_state, TransferState::kCanceling);
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_GT(Dwc3TestHelper::GetEp0SetupGeneration(drv), gen_before);
  });
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);

  // Once the user endpoint cancel finishes, the deferred callback starts EP0.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0), TransferState::kStartingSingle);
    EXPECT_EQ(Dwc3TestHelper::GetEpStaleStartsToEnd(drv, 0), 0u);
  });
  EXPECT_EQ(ep0_depstartcfg_count->load(), 1u);

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_P(Dwc3EndpointsTest, BusResetWithDisabledEp0FollowedByConnectionDonePreservesSpeed) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  dut_.RunInDriverContext([](Dwc3& drv) { TriggerEpTransferStarted(drv, 0, 1); });

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  auto ep0_depstartcfg_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  auto restore_dsts = DeferClearDstsCallback();
  dut_.RunInEnvironmentTypeContext([ep0_depstartcfg_count](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(0).addr()];
    reg.SetReadCallback([]() -> uint64_t { return 0; });
    reg.SetWriteCallback([ep0_depstartcfg_count](uint64_t v) {
      if (DEPCMD::Get(0).FromValue(static_cast<uint32_t>(v)).CMDTYP() == DEPCMD::DEPSTARTCFG) {
        ep0_depstartcfg_count->fetch_add(1);
      }
    });
    env.reg_region()[DSTS::Get().addr()].SetReadCallback([]() -> uint32_t {
      return DSTS::Get().FromValue(0).set_CONNECTSPD(DSTS::CONNECTSPD_HIGH).reg_value();
    });
  });

  // Simulate EP0 disabled before a bus reset followed by ConnectionDone while ep_num is still
  // canceling: ep0_.cur_speed set by ConnectionDone must not be clobbered when ep_num goes idle.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::Ep0Reset(drv);
    ASSERT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 0));

    Dwc3TestHelper::HandleResetEvent(drv);
    TriggerConnectionDone(drv);

    EXPECT_EQ(GetUserEndpoint(drv, ep_num).ep.transfer_state, TransferState::kCanceling);
    EXPECT_EQ(Dwc3TestHelper::GetEp0CurSpeed(drv), fdescriptor::UsbSpeed::kHigh);
  });
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEp0CurSpeed(drv), fdescriptor::UsbSpeed::kHigh);
    EXPECT_EQ(Dwc3TestHelper::GetEp0OutMaxPacketSize(drv), uint16_t{64});
    EXPECT_EQ(Dwc3TestHelper::GetEp0InMaxPacketSize(drv), uint16_t{64});
  });
  EXPECT_EQ(ep0_depstartcfg_count->load(), 1u);

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_P(Dwc3EndpointsTest, ConnectionDoneDeferredEp0StartRetryRestoresSpeed) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  dut_.RunInDriverContext([](Dwc3& drv) { TriggerEpTransferStarted(drv, 0, 1); });

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  auto ep0_depstartcfg_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto last_cmd_failed = std::make_shared<std::atomic<bool>>(false);
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  auto restore_dsts = DeferClearDstsCallback();
  dut_.RunInEnvironmentTypeContext([ep0_depstartcfg_count, last_cmd_failed](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(0).addr()];
    reg.SetWriteCallback([ep0_depstartcfg_count, last_cmd_failed](uint64_t v) {
      if (DEPCMD::Get(0).FromValue(static_cast<uint32_t>(v)).CMDTYP() == DEPCMD::DEPSTARTCFG) {
        const uint32_t attempt = ep0_depstartcfg_count->fetch_add(1);
        // Fail the first deferred Ep0Start() synchronously so Ep0Reset() clears ep0_.cur_speed;
        // let the ConnectionDone callback's retry succeed.
        last_cmd_failed->store(attempt == 0);
      } else {
        last_cmd_failed->store(false);
      }
    });
    reg.SetReadCallback([last_cmd_failed]() -> uint32_t {
      if (last_cmd_failed->load()) {
        return DEPCMD::Get(0).FromValue(0).set_CMDACT(0).set_CMDSTATUS(1).reg_value();
      }
      return 0;
    });
    env.reg_region()[DSTS::Get().addr()].SetReadCallback([]() -> uint32_t {
      return DSTS::Get().FromValue(0).set_CONNECTSPD(DSTS::CONNECTSPD_HIGH).reg_value();
    });
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::Ep0Reset(drv);
    ASSERT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 0));

    Dwc3TestHelper::HandleResetEvent(drv);
    TriggerConnectionDone(drv);

    EXPECT_EQ(GetUserEndpoint(drv, ep_num).ep.transfer_state, TransferState::kCanceling);
    EXPECT_EQ(Dwc3TestHelper::GetEp0CurSpeed(drv), fdescriptor::UsbSpeed::kHigh);
  });
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEp0CurSpeed(drv), fdescriptor::UsbSpeed::kHigh);
    EXPECT_EQ(Dwc3TestHelper::GetEp0OutMaxPacketSize(drv), uint16_t{64});
    EXPECT_EQ(Dwc3TestHelper::GetEp0InMaxPacketSize(drv), uint16_t{64});
  });
  EXPECT_EQ(ep0_depstartcfg_count->load(), 2u);

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_P(Dwc3EndpointsTest, ConnectionDoneDeferredEp0StartSkipsRetryWhenCmdActStuck) {
  const bool enqueue_many = GetParam();
  TriggerConnection();
  dut_.RunInDriverContext([](Dwc3& drv) { TriggerEpTransferStarted(drv, 0, 1); });

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  const uint64_t timeouts_before = dut_.RunInDriverContext<uint64_t>(
      [](Dwc3& drv) { return Dwc3TestHelper::GetCmdActTimeouts(drv); });

  auto ep0_depstartcfg_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto cmdact_stuck = std::make_shared<std::atomic<bool>>(false);
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  auto restore_dsts = DeferClearDstsCallback();
  dut_.RunInEnvironmentTypeContext([ep0_depstartcfg_count, cmdact_stuck](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(0).addr()];
    reg.SetWriteCallback([ep0_depstartcfg_count, cmdact_stuck](uint64_t v) {
      if (DEPCMD::Get(0).FromValue(static_cast<uint32_t>(v)).CMDTYP() == DEPCMD::DEPSTARTCFG) {
        ep0_depstartcfg_count->fetch_add(1);
        cmdact_stuck->store(true);
      }
    });
    reg.SetReadCallback([cmdact_stuck]() -> uint32_t {
      return DEPCMD::Get(0).FromValue(0).set_CMDACT(cmdact_stuck->load() ? 1 : 0).reg_value();
    });
    env.reg_region()[DSTS::Get().addr()].SetReadCallback([]() -> uint32_t {
      return DSTS::Get().FromValue(0).set_CONNECTSPD(DSTS::CONNECTSPD_HIGH).reg_value();
    });
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::Ep0Reset(drv);
    ASSERT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 0));

    Dwc3TestHelper::HandleResetEvent(drv);
    TriggerConnectionDone(drv);

    EXPECT_EQ(GetUserEndpoint(drv, ep_num).ep.transfer_state, TransferState::kCanceling);
  });
  EXPECT_EQ(ep0_depstartcfg_count->load(), 0u);

  // First deferred Ep0Start() times out with DEPCMD(0).CMDACT=1; ConnectionDone's callback must
  // see CMDACT set and skip invoking Ep0Start() a second time.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::IsXferIdle(drv, ep_num));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::None);
    EXPECT_EQ(Dwc3TestHelper::GetCmdActTimeouts(drv), timeouts_before + 1);
  });
  EXPECT_EQ(ep0_depstartcfg_count->load(), 1u);

  cmdact_stuck->store(false);
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_P(Dwc3EndpointsTest, UserEpStartTransferFailureRollsBackToIdleAndFailsRequest) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  auto last_cmdtyp = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_depcmd = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, last_cmdtyp](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    reg.SetWriteCallback([ep_num, last_cmdtyp](uint64_t v) {
      last_cmdtyp->store(DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(v)).CMDTYP());
    });
    reg.SetReadCallback([ep_num, last_cmdtyp]() -> uint32_t {
      if (last_cmdtyp->load() == DEPCMD::DEPSTRTXFER) {
        return DEPCMD::Get(ep_num).FromValue(0).set_CMDACT(0).set_CMDSTATUS(1).reg_value();
      }
      return 0;
    });
  });

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_NO_RESOURCES);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_EQ(uep.ep.stale_starts_to_end, 0u);
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_TRUE(uep.fifo.IsEmpty());
    EXPECT_EQ(uep.ep.command_failures, 1u);
    (void)enqueue_many;
  });
}

TEST_P(Dwc3EndpointsTest, UserEpStartTransferTimeoutKeepsStartingStateAndActiveRequest) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  const uint64_t timeouts_before = dut_.RunInDriverContext<uint64_t>(
      [](Dwc3& drv) { return Dwc3TestHelper::GetCmdActTimeouts(drv); });

  auto cmdact_stuck = std::make_shared<std::atomic<bool>>(false);
  auto cleanup_depcmd = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, cmdact_stuck](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    reg.SetWriteCallback([ep_num, cmdact_stuck](uint64_t val_raw) {
      if (DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(val_raw)).CMDTYP() ==
          DEPCMD::DEPSTRTXFER) {
        cmdact_stuck->store(true);
      }
    });
    reg.SetReadCallback([ep_num, cmdact_stuck]() -> uint32_t {
      return DEPCMD::Get(ep_num).FromValue(0).set_CMDACT(cmdact_stuck->load() ? 1 : 0).reg_value();
    });
  });

  // DEPSTRTXFER times out with CMDACT=1: the driver must keep kStarting* and leave the active
  // request and TRB owned by hardware rather than completing the request back to the client.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<uint64_t>([](Dwc3& drv) {
      return Dwc3TestHelper::GetCmdActTimeouts(drv);
    }) == timeouts_before + 1;
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state,
              enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);
    EXPECT_EQ(uep.ep.queued_trbs, 1u);
    EXPECT_FALSE(uep.fifo.IsEmpty());
    ASSERT_TRUE(uep.server.has_value());
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.ep.command_failures, 1u);
    EXPECT_EQ(Dwc3TestHelper::GetCmdActTimeouts(drv), timeouts_before + 1);
  });

  // Once hardware finishes the slow DEPSTRTXFER and emits XferStarted + XferComplete, the
  // transfer proceeds and completes normally.
  cmdact_stuck->store(false);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_OK(completions[0].status);
}

TEST_P(Dwc3EndpointsTest, UserEpStartTransferTimeoutThenDelayedFailureRollsBackToIdle) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  const uint64_t timeouts_before = dut_.RunInDriverContext<uint64_t>(
      [](Dwc3& drv) { return Dwc3TestHelper::GetCmdActTimeouts(drv); });

  auto cmdact_stuck = std::make_shared<std::atomic<bool>>(false);
  auto dependxfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_depcmd = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, cmdact_stuck, dependxfer_count](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    reg.SetWriteCallback([ep_num, cmdact_stuck, dependxfer_count](uint64_t v) {
      const uint32_t cmdtyp = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(v)).CMDTYP();
      if (cmdtyp == DEPCMD::DEPSTRTXFER) {
        cmdact_stuck->store(true);
      } else if (cmdtyp == DEPCMD::DEPENDXFER) {
        dependxfer_count->fetch_add(1);
      }
    });
    reg.SetReadCallback([ep_num, cmdact_stuck]() -> uint32_t {
      return DEPCMD::Get(ep_num).FromValue(0).set_CMDACT(cmdact_stuck->load() ? 1 : 0).reg_value();
    });
  });

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<uint64_t>([](Dwc3& drv) {
      return Dwc3TestHelper::GetCmdActTimeouts(drv);
    }) == timeouts_before + 1;
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state,
              enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);
    EXPECT_EQ(uep.ep.queued_trbs, 1u);
    EXPECT_FALSE(uep.fifo.IsEmpty());
    EXPECT_EQ(uep.ep.command_failures, 1u);
    EXPECT_EQ(uep.ep.sync_failed_start_events, 0u);
  });

  // Clear CMDACT and deliver the delayed DEPEVT_CMD_CMPLT(DEPSTRTXFER, status=1).
  cmdact_stuck->store(false);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleEvent(
        drv, Dwc3TestHelper::MakeDepCmdCmpltEvent(ep_num, DEPCMD::DEPSTRTXFER, /*status=*/1));
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_EQ(uep.ep.rsrc_id, Endpoint::kInvalidResourceId);
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_TRUE(uep.fifo.IsEmpty());
    ASSERT_TRUE(uep.server.has_value());
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_EQ(uep.ep.command_failures, 1u);
    EXPECT_EQ(uep.ep.stale_starts_to_end, 0u);
  });

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_NO_RESOURCES);
  EXPECT_EQ(dependxfer_count->load(), 0u);
}

TEST_P(Dwc3EndpointsTest, UserEpStartTransferTimeoutThenCancelAllAndDelayedFailureCompletesIdle) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  const uint64_t timeouts_before = dut_.RunInDriverContext<uint64_t>(
      [](Dwc3& drv) { return Dwc3TestHelper::GetCmdActTimeouts(drv); });

  auto cmdact_stuck = std::make_shared<std::atomic<bool>>(false);
  auto dependxfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_depcmd = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, cmdact_stuck, dependxfer_count](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    reg.SetWriteCallback([ep_num, cmdact_stuck, dependxfer_count](uint64_t v) {
      const uint32_t cmdtyp = DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(v)).CMDTYP();
      if (cmdtyp == DEPCMD::DEPSTRTXFER) {
        cmdact_stuck->store(true);
      } else if (cmdtyp == DEPCMD::DEPENDXFER) {
        dependxfer_count->fetch_add(1);
      }
    });
    reg.SetReadCallback([ep_num, cmdact_stuck]() -> uint32_t {
      return DEPCMD::Get(ep_num).FromValue(0).set_CMDACT(cmdact_stuck->load() ? 1 : 0).reg_value();
    });
  });

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<uint64_t>([](Dwc3& drv) {
      return Dwc3TestHelper::GetCmdActTimeouts(drv);
    }) == timeouts_before + 1;
  });
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);

  auto cancel_result =
      std::make_shared<std::optional<fidl::Result<fendpoint::Endpoint::CancelAll>>>();
  auto cancel_completed = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_result, cancel_completed](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        *cancel_result = std::move(res);
        cancel_completed->Signal();
      });
  WaitForState(ep_num, TransferState::kPendingCancel);

  auto idle_callback_result = std::make_shared<std::optional<bool>>();
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_FALSE(Dwc3TestHelper::IsEndpointIdle(drv, ep_num));
    Dwc3TestHelper::WaitForAllUserEndpointsIdle(
        drv, [idle_callback_result](bool idle) { *idle_callback_result = idle; });
    EXPECT_FALSE(idle_callback_result->has_value());
  });
  EXPECT_FALSE(cancel_completed->signaled());

  // Delayed failure while in kPendingCancel must complete the request with ZX_ERR_CANCELED,
  // flush CancelAll, transition to idle, fire the idle barrier callback, and skip DEPENDXFER.
  cmdact_stuck->store(false);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleEvent(
        drv, Dwc3TestHelper::MakeDepCmdCmpltEvent(ep_num, DEPCMD::DEPSTRTXFER, /*status=*/1));
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_EQ(uep.ep.rsrc_id, Endpoint::kInvalidResourceId);
    EXPECT_TRUE(Dwc3TestHelper::IsEndpointIdle(drv, ep_num));
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_TRUE(uep.fifo.IsEmpty());
    EXPECT_EQ(uep.ep.command_failures, 1u);
    ASSERT_TRUE(uep.server.has_value());
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_FALSE(uep.server->pending_cancel_reason.has_value());
  });

  ASSERT_TRUE(idle_callback_result->has_value());
  EXPECT_TRUE(**idle_callback_result);
  cancel_completed->Wait();
  ASSERT_TRUE(cancel_result->has_value());
  EXPECT_TRUE((*cancel_result)->is_ok());

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_CANCELED);
  EXPECT_EQ(dependxfer_count->load(), 0u);
}

TEST_P(Dwc3EndpointsTest,
       UserEpStartTransferTimeoutThenCancelAllPreservesAndStartsPipelinedRequest) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  const uint64_t timeouts_before = dut_.RunInDriverContext<uint64_t>(
      [](Dwc3& drv) { return Dwc3TestHelper::GetCmdActTimeouts(drv); });

  auto cmdact_stuck = std::make_shared<std::atomic<bool>>(false);
  auto latch_next_start = std::make_shared<std::atomic<bool>>(true);
  auto cleanup_depcmd = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, cmdact_stuck, latch_next_start](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    reg.SetWriteCallback([ep_num, cmdact_stuck, latch_next_start](uint64_t v) {
      if (DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(v)).CMDTYP() == DEPCMD::DEPSTRTXFER &&
          latch_next_start->exchange(false)) {
        cmdact_stuck->store(true);
      }
    });
    reg.SetReadCallback([ep_num, cmdact_stuck]() -> uint32_t {
      return DEPCMD::Get(ep_num).FromValue(0).set_CMDACT(cmdact_stuck->load() ? 1 : 0).reg_value();
    });
  });

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<uint64_t>([](Dwc3& drv) {
      return Dwc3TestHelper::GetCmdActTimeouts(drv);
    }) == timeouts_before + 1;
  });
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);

  auto cancel_result =
      std::make_shared<std::optional<fidl::Result<fendpoint::Endpoint::CancelAll>>>();
  auto cancel_completed = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_result, cancel_completed](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        *cancel_result = std::move(res);
        cancel_completed->Signal();
      });
  WaitForState(ep_num, TransferState::kPendingCancel);

  // Pipeline a second request while kPendingCancel is waiting for the delayed start failure event.
  QueueRequest(1, 512, 256, fdescriptor::EndpointType::kBulk);
  WaitForQueuedCount(ep_num, 1u);

  // Delayed failure while in kPendingCancel must complete only the active cancelled request,
  // preserve the pipelined request, and immediately start the pipelined request via
  // UserEpQueueNext().
  cmdact_stuck->store(false);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleEvent(
        drv, Dwc3TestHelper::MakeDepCmdCmpltEvent(ep_num, DEPCMD::DEPSTRTXFER, /*status=*/1));
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state,
              enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);
    EXPECT_EQ(uep.ep.queued_trbs, 1u);
    ASSERT_TRUE(uep.server.has_value());
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_TRUE(uep.server->queued_reqs.empty());
    EXPECT_FALSE(uep.server->pending_cancel_reason.has_value());
  });

  cancel_completed->Wait();
  ASSERT_TRUE(cancel_result->has_value());
  EXPECT_TRUE((*cancel_result)->is_ok());

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_EQ(completions[0].status, ZX_ERR_CANCELED);

  // Finish the pipelined request normally and verify it completes with ZX_OK.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferStarted(drv, ep_num, kResourceId);
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });
  completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 256u);
}

TEST_P(Dwc3EndpointsTest, UserEpSyncStartFailureEventDoesNotAbortSubsequentStart) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  auto fail_next_start_xfer = std::make_shared<std::atomic<bool>>(true);
  auto last_cmd_failed = std::make_shared<std::atomic<bool>>(false);
  auto cleanup_depcmd = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, fail_next_start_xfer,
                                    last_cmd_failed](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    reg.SetWriteCallback([ep_num, fail_next_start_xfer, last_cmd_failed](uint64_t v) {
      if (DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(v)).CMDTYP() == DEPCMD::DEPSTRTXFER) {
        last_cmd_failed->store(fail_next_start_xfer->exchange(false));
      } else {
        last_cmd_failed->store(false);
      }
    });
    reg.SetReadCallback([ep_num, last_cmd_failed]() -> uint32_t {
      if (last_cmd_failed->load()) {
        return DEPCMD::Get(ep_num).FromValue(0).set_CMDACT(0).set_CMDSTATUS(1).reg_value();
      }
      return 0;
    });
  });

  // First request fails synchronously with CMDSTATUS=1 and records sync_failed_start_events == 1.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  std::vector<CompletionResult> first_completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(first_completions.size(), 1u);
  EXPECT_EQ(first_completions[0].status, ZX_ERR_NO_RESOURCES);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_EQ(uep.ep.sync_failed_start_events, 1u);
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_TRUE(uep.fifo.IsEmpty());
    EXPECT_EQ(uep.ep.command_failures, 1u);
  });

  // Queue a second request before the first command's DEPEVT_CMD_CMPLT(status=1) drains.
  const TransferState expected_starting =
      enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle;
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  WaitForState(ep_num, expected_starting);

  // Draining the first command's DEPEVT_CMD_CMPLT(status=1) must consume sync_failed_start_events
  // and leave the second request's start untouched.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleEvent(
        drv, Dwc3TestHelper::MakeDepCmdCmpltEvent(ep_num, DEPCMD::DEPSTRTXFER, /*status=*/1));
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.sync_failed_start_events, 0u);
    EXPECT_EQ(uep.ep.transfer_state, expected_starting);
    ASSERT_TRUE(uep.server.has_value());
    EXPECT_EQ(uep.server->active_reqs.size(), 1u);
    EXPECT_EQ(uep.ep.queued_trbs, 1u);
    EXPECT_FALSE(uep.fifo.IsEmpty());
    EXPECT_EQ(uep.ep.command_failures, 1u);
  });

  // Deliver XferStarted (status=0) and transfer completion for the second request.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleEvent(drv, Dwc3TestHelper::MakeDepCmdCmpltEvent(
                                         ep_num, DEPCMD::DEPSTRTXFER, /*status=*/0, kResourceId));
  });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    if (enqueue_many) {
      TriggerEpTransferInProgress(drv, ep_num);
    } else {
      TriggerEpTransferComplete(drv, ep_num);
    }
  });

  std::vector<CompletionResult> second_completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(second_completions.size(), 1u);
  EXPECT_OK(second_completions[0].status);
}

TEST_P(Dwc3EndpointsTest, UserEpSkippedStartTransferDoesNotIncrementSyncFailedStartEvents) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x82;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  const uint64_t timeouts_before = dut_.RunInDriverContext<uint64_t>(
      [](Dwc3& drv) { return Dwc3TestHelper::GetCmdActTimeouts(drv); });

  auto cmdact_stuck = std::make_shared<std::atomic<bool>>(true);
  auto latch_next_start = std::make_shared<std::atomic<bool>>(false);
  auto depstartxfer_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_depcmd = DeferClearDepcmdCallbacks(ep_num);
  dut_.RunInEnvironmentTypeContext([ep_num, cmdact_stuck, latch_next_start,
                                    depstartxfer_writes](Environment& env) {
    auto& reg = env.reg_region()[DEPCMD::Get(ep_num).addr()];
    reg.SetWriteCallback([ep_num, cmdact_stuck, latch_next_start, depstartxfer_writes](uint64_t v) {
      if (DEPCMD::Get(ep_num).FromValue(static_cast<uint32_t>(v)).CMDTYP() == DEPCMD::DEPSTRTXFER) {
        depstartxfer_writes->fetch_add(1);
        if (latch_next_start->exchange(false)) {
          cmdact_stuck->store(true);
        }
      }
    });
    reg.SetReadCallback([ep_num, cmdact_stuck]() -> uint32_t {
      return DEPCMD::Get(ep_num).FromValue(0).set_CMDACT(cmdact_stuck->load() ? 1 : 0).reg_value();
    });
  });

  // With CMDACT already set, CheckEpCmdIdle() skips DEPSTRTXFER with ZX_ERR_BAD_STATE. Hardware
  // emits no DEPEVT_CMD_CMPLT, so sync_failed_start_events must stay 0.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  std::vector<CompletionResult> skipped_completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(skipped_completions.size(), 1u);
  EXPECT_STATUS(skipped_completions[0].status, ZX_ERR_BAD_STATE);
  EXPECT_EQ(depstartxfer_writes->load(), 0u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_EQ(uep.ep.sync_failed_start_events, 0u);
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_TRUE(uep.fifo.IsEmpty());
    EXPECT_EQ(uep.ep.command_failures, 1u);
    EXPECT_EQ(Dwc3TestHelper::GetCmdActTimeouts(drv), timeouts_before);
  });

  // A subsequent timed-out DEPSTRTXFER must still roll back on its delayed DEPEVT_CMD_CMPLT
  // failure event rather than having that event swallowed by a stale sync_failed_start_events.
  cmdact_stuck->store(false);
  latch_next_start->store(true);
  QueueRequest(1, 512, 512, fdescriptor::EndpointType::kBulk);
  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<uint64_t>([](Dwc3& drv) {
      return Dwc3TestHelper::GetCmdActTimeouts(drv);
    }) == timeouts_before + 1;
  });
  WaitForState(ep_num,
               enqueue_many ? TransferState::kStartingOngoing : TransferState::kStartingSingle);
  EXPECT_EQ(depstartxfer_writes->load(), 1u);

  cmdact_stuck->store(false);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleEvent(
        drv, Dwc3TestHelper::MakeDepCmdCmpltEvent(ep_num, DEPCMD::DEPSTRTXFER, /*status=*/1));
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_EQ(uep.ep.sync_failed_start_events, 0u);
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_TRUE(uep.fifo.IsEmpty());
  });
  std::vector<CompletionResult> delayed_completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(delayed_completions.size(), 1u);
  EXPECT_STATUS(delayed_completions[0].status, ZX_ERR_NO_RESOURCES);
}

namespace {

TEST_P(Dwc3EndpointsTest, OnUnboundWhileCancelingDefersVmoUnpinUntilTransferEnded) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  const uint64_t vmo_size = UniqueVmoSize();
  RegisterVmo(1, vmo_size);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  // Close the client channel while a transfer is active. OnUnbound must initiate cancellation
  // (kCanceling) and defer unpinning the registered VMO until DEPEVT_CMD_CMPLT arrives.
  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(), vmo_size);
    EXPECT_TRUE(uep.server->GetRegisteredVmosInfo().empty());
  });
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  // An intervening USB bus reset while still kCanceling must NOT prematurely unpin the VMO.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::HandleResetEvent(drv);
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kCanceling);
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(), vmo_size);
  });
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  // Delivering DEPEVT_CMD_CMPLT completes the cancellation and unpins the VMO.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferEnded(drv, ep_num);
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(), 0u);
    EXPECT_TRUE(uep.server->GetRegisteredVmosInfo().empty());
  });
  EXPECT_FALSE(IsVmoSizePinned(vmo_size));
}

TEST_P(Dwc3EndpointsTest, EndpointVmoQuotaValidationAndUnregisterWhileActiveDefersUnpin) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);

  // Oversized VMO (> 4 MiB) is rejected without crashing.
  {
    fidl::Arena arena;
    fendpoint::wire::VmoInfo oversized =
        fendpoint::wire::VmoInfo::Builder(arena)
            .id(1)
            .size(usb::EndpointServer::kMaxRegisteredVmoSize + 4096)
            .Build();
    fidl::WireResult res = ep_client_.wire_sync()->RegisterVmos(
        fidl::VectorView<fendpoint::wire::VmoInfo>::FromExternal(&oversized, 1));
    ASSERT_OK(res.status());
    EXPECT_TRUE(res->vmos.empty());
  }

  // RegisterVmos up to kMaxRegisteredVmos succeeds, and a subsequent 65th VMO is rejected.
  {
    fidl::Arena arena;
    std::vector<fendpoint::wire::VmoInfo> infos;
    infos.reserve(usb::EndpointServer::kMaxRegisteredVmos);
    for (size_t i = 1; i <= usb::EndpointServer::kMaxRegisteredVmos; ++i) {
      infos.push_back(fendpoint::wire::VmoInfo::Builder(arena).id(i).size(4096).Build());
    }
    fidl::WireResult res = ep_client_.wire_sync()->RegisterVmos(
        fidl::VectorView<fendpoint::wire::VmoInfo>::FromExternal(infos.data(), infos.size()));
    ASSERT_OK(res.status());
    EXPECT_EQ(res->vmos.size(), usb::EndpointServer::kMaxRegisteredVmos);

    fendpoint::wire::VmoInfo extra = fendpoint::wire::VmoInfo::Builder(arena)
                                         .id(usb::EndpointServer::kMaxRegisteredVmos + 1)
                                         .size(4096)
                                         .Build();
    fidl::WireResult extra_res = ep_client_.wire_sync()->RegisterVmos(
        fidl::VectorView<fendpoint::wire::VmoInfo>::FromExternal(&extra, 1));
    ASSERT_OK(extra_res.status());
    EXPECT_TRUE(extra_res->vmos.empty());
  }

  // Start a transfer on VMO 1 and verify UnregisterVmos succeeds while deferring the BTI unpin
  // until the endpoint returns to idle.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  {
    uint64_t id = 1;
    fidl::WireResult unreg_res =
        ep_client_.wire_sync()->UnregisterVmos(fidl::VectorView<uint64_t>::FromExternal(&id, 1));
    ASSERT_OK(unreg_res.status());
    EXPECT_TRUE(unreg_res->failed_vmo_ids.empty());
    EXPECT_TRUE(unreg_res->errors.empty());
  }

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(), usb::EndpointServer::kMaxRegisteredVmos * 4096u);
    EXPECT_EQ(uep.server->GetRegisteredVmosInfo().size(),
              usb::EndpointServer::kMaxRegisteredVmos - 1);
  });

  // Once the transfer completes and no active DMA remains (returning to kIdle for single-TRB mode
  // or staying in kActiveOngoing with empty active_reqs for ongoing bulk mode), the deferred VMO is
  // unpinned immediately.
  if (enqueue_many) {
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferInProgress(drv, ep_num); });
    WaitForActiveCount(ep_num, 0);
  } else {
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferComplete(drv, ep_num); });
    WaitForState(ep_num, TransferState::kIdle);
  }
  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1u);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state,
              enqueue_many ? TransferState::kActiveOngoing : TransferState::kIdle);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(),
              (usb::EndpointServer::kMaxRegisteredVmos - 1) * 4096u);
  });

  // Unregistering another VMO while ongoing bulk mode has no active requests unpins immediately
  // without deferring into quarantine.
  {
    uint64_t id = 2;
    fidl::WireResult unreg_res =
        ep_client_.wire_sync()->UnregisterVmos(fidl::VectorView<uint64_t>::FromExternal(&id, 1));
    ASSERT_OK(unreg_res.status());
    EXPECT_TRUE(unreg_res->failed_vmo_ids.empty());
    EXPECT_TRUE(unreg_res->errors.empty());
  }
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(),
              (usb::EndpointServer::kMaxRegisteredVmos - 2) * 4096u);
  });

  {
    uint64_t id = 1;
    fidl::WireResult unreg_res =
        ep_client_.wire_sync()->UnregisterVmos(fidl::VectorView<uint64_t>::FromExternal(&id, 1));
    ASSERT_OK(unreg_res.status());
    ASSERT_EQ(unreg_res->failed_vmo_ids.size(), 1u);
    ASSERT_EQ(unreg_res->errors.size(), 1u);
    EXPECT_EQ(unreg_res->failed_vmo_ids[0], 1u);
    EXPECT_EQ(unreg_res->errors[0], ZX_ERR_NOT_FOUND);
  }
}

class Dwc3DisconnectDeferredUnpinTest : public Dwc3EndpointsTestFixture<UnmanagedTestFixture> {
 public:
  void TearDown() override {
    UnbindHarness();
    Dwc3EndpointsTestFixture<UnmanagedTestFixture>::TearDown();
  }

 protected:
  struct DisconnectHarness {
    FakeUsbDciInterface fake_dci;
    libsync::Completion set_connected_false_received;
    std::optional<fidl::ServerBindingRef<fdci::UsbDciInterface>> binding;
  };

  void UnbindHarness() {
    if (driver_started_ && harness_.binding.has_value()) {
      dut_.RunInDriverContext([this](Dwc3&) { harness_.binding->Unbind(); });
      dut_.runtime().RunUntilIdle();
      harness_.binding.reset();
    }
  }

  void StartDriver(bool bypass_platform_extension) {
    zx::result start = dut_.StartDriverWithCustomStartArgs(
        [bypass_platform_extension](fdf::DriverStartArgs& args) {
          dwc3_config::Config cfg;
          cfg.enable_suspend() = false;
          cfg.bypass_platform_extension() = bypass_platform_extension;
          args.config(cfg.ToVmo());
        });
    ASSERT_OK(start);
    driver_started_ = true;
    dut_.runtime().RunUntilIdle();
    WaitForPhy();

    dut_.RunInDriverContext([this, bypass_platform_extension](Dwc3& drv) {
      PlatformExtension* ext = this->GetPlatformExtension(drv);
      if (bypass_platform_extension) {
        EXPECT_EQ(ext, nullptr);
      } else {
        ASSERT_NE(ext, nullptr);
        EXPECT_TRUE(ext->PowersDownCoreOnDisconnect());
      }
    });
  }

  void StopDriver() {
    UnbindHarness();
    dci_ = {};
    EXPECT_OK(dut_.StopDriver().status_value());
    driver_started_ = false;
  }

  void SetupDeferredDisconnect(uint8_t ep_address, uint64_t vmo_size, bool start_active_transfer) {
    harness_.fake_dci.SetDeferSetConnectedFalse(true);
    harness_.fake_dci.SetSetConnectedCallback([this](bool connected) {
      if (!connected) {
        harness_.set_connected_false_received.Signal();
      }
    });
    harness_.binding = BindDciInterface(&harness_.fake_dci);

    auto dci_service = dut_.Connect<fdci::UsbDciService::Device>();
    ASSERT_OK(dci_service.status_value());
    dci_.Bind(std::move(*dci_service));
    ASSERT_OK(dci_->StartController().status());

    TriggerPhyConnection(true);
    ASSERT_NO_FATAL_FAILURE(SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512));
    ASSERT_NO_FATAL_FAILURE(RegisterVmo(1, vmo_size));
    ASSERT_TRUE(IsVmoSizePinned(vmo_size));

    const uint8_t ep_num = UsbAddressToEpNum(ep_address);
    dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
    dut_.runtime().RunUntilIdle();
    QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
    WaitForState(ep_num, TransferState::kStartingOngoing);
    if (start_active_transfer) {
      dut_.RunInDriverContext(
          [&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
      WaitForState(ep_num, TransferState::kActiveOngoing);
    }
  }

  void TriggerPhyConnection(bool connected) {
    dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });
    dut_.RunInEnvironmentTypeContext(
        [connected](Environment& env) { env.usb_phy().TriggerConnection(connected); });
    if (connected) {
      dut_.runtime().RunUntil([&] {
        return dut_.RunInDriverContext<bool>(
            [](Dwc3& drv) { return Dwc3TestHelper::GetPowerOn(drv); });
      });
      WaitForPhy();
    }
  }

  void TriggerDisconnectAndWaitForDci() {
    TriggerPhyConnection(false);
    dut_.runtime().RunUntil([this] { return harness_.set_connected_false_received.signaled(); });
    dut_.runtime().RunUntilIdle();
    ASSERT_TRUE(harness_.fake_dci.has_deferred_set_connected());
  }

  void CompleteDeferredDisconnect() {
    dut_.RunInDriverContext(
        [this](Dwc3& drv) { harness_.fake_dci.CompleteDeferredSetConnected(ZX_OK); });
    dut_.runtime().RunUntil([&] {
      return dut_.RunInDriverContext<bool>(
          [](Dwc3& drv) { return !Dwc3TestHelper::GetPowerOn(drv); });
    });
    WaitForPhy();
  }

  DisconnectHarness harness_;
  bool driver_started_ = false;
};

TEST_F(Dwc3DisconnectDeferredUnpinTest,
       QualcommDisconnectInterruptingCancelingKeepsVmoPinnedUntilPowerDownCore) {
  StartDriver(/*bypass_platform_extension=*/false);
  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  const uint64_t vmo_size = UniqueVmoSize();

  ASSERT_NO_FATAL_FAILURE(
      SetupDeferredDisconnect(ep_address, vmo_size, /*start_active_transfer=*/true));

  // Close the client channel so the endpoint enters kCanceling with the VMO deferred.
  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  // Trigger physical disconnect while kCanceling is still waiting for DEPEVT_CMD_CMPLT.
  ASSERT_NO_FATAL_FAILURE(TriggerDisconnectAndWaitForDci());

  // Across SetConnected(false), the core stays powered and dma_quiesce_uncertain keeps the VMO
  // pinned without blocking DisableEndpoint.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_TRUE(uep.ep.dma_quiesce_uncertain);
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
  });
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  fidl::WireResult disable_res = dci_->DisableEndpoint(ep_address);
  ASSERT_OK(disable_res.status());
  EXPECT_TRUE(disable_res->is_ok());
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  // Completing SetConnected(false) runs PowerDownCore(), which powers off the core and unpins the
  // deferred VMO.
  CompleteDeferredDisconnect();

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.dma_quiesce_uncertain);
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
  });
  EXPECT_FALSE(IsVmoSizePinned(vmo_size));

  StopDriver();
}

TEST_F(Dwc3DisconnectDeferredUnpinTest,
       QualcommDisconnectInterruptingStartingKeepsVmoPinnedUntilPowerDownCore) {
  StartDriver(/*bypass_platform_extension=*/false);
  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  const uint64_t vmo_size = UniqueVmoSize();

  ASSERT_NO_FATAL_FAILURE(
      SetupDeferredDisconnect(ep_address, vmo_size, /*start_active_transfer=*/false));

  // Unregister the VMO while DEPSTRTXFER is still in flight so the endpoint stays in
  // kStartingOngoing with the VMO queued in deferred_unpin_vmos_.
  {
    uint64_t id = 1;
    fidl::WireResult unreg_res =
        ep_client_.wire_sync()->UnregisterVmos(fidl::VectorView<uint64_t>::FromExternal(&id, 1));
    ASSERT_OK(unreg_res.status());
    EXPECT_TRUE(unreg_res->failed_vmo_ids.empty());
  }
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kStartingOngoing);
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
  });
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  // Trigger physical disconnect while kStartingOngoing has not yet reported DEPEVT_XFER_STARTED.
  ASSERT_NO_FATAL_FAILURE(TriggerDisconnectAndWaitForDci());

  // Across SetConnected(false), StopEvents() latched dma_quiesce_uncertain so the VMO remains
  // pinned even if the client unbinds and calls DisableEndpoint.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_TRUE(uep.server->active_reqs.empty());
    EXPECT_TRUE(uep.ep.dma_quiesce_uncertain);
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
  });
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  ep_client_ = {};
  fidl::WireResult disable_res = dci_->DisableEndpoint(ep_address);
  ASSERT_OK(disable_res.status());
  EXPECT_TRUE(disable_res->is_ok());
  dut_.runtime().RunUntilIdle();
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  // Completing SetConnected(false) runs PowerDownCore() and unpins the deferred VMO.
  CompleteDeferredDisconnect();

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.dma_quiesce_uncertain);
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
  });
  EXPECT_FALSE(IsVmoSizePinned(vmo_size));

  StopDriver();
}

TEST_F(Dwc3DisconnectDeferredUnpinTest, QualcommDisconnectWithFailedSuspendKeepsVmoPinned) {
  StartDriver(/*bypass_platform_extension=*/false);
  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  const uint64_t vmo_size = UniqueVmoSize();

  ASSERT_NO_FATAL_FAILURE(
      SetupDeferredDisconnect(ep_address, vmo_size, /*start_active_transfer=*/true));

  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  // Fail regulator disable so platform_extension_->Suspend() fails inside PowerDownCore().
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.vreg().set_disable_result(zx::error(ZX_ERR_IO)); });

  ASSERT_NO_FATAL_FAILURE(TriggerDisconnectAndWaitForDci());
  CompleteDeferredDisconnect();

  // Because Suspend() failed, core power removal is unconfirmed and the deferred VMO must stay
  // pinned with uncertain DMA latched.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.dma_quiesce_uncertain);
    EXPECT_TRUE(Dwc3TestHelper::HasUncertainDma(drv));
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
  });
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  // Recovering power on a subsequent connection allows Stop() to reset hardware, clear uncertain
  // DMA, and unpin the deferred VMO cleanly.
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.vreg().set_disable_result(zx::ok()); });
  TriggerPhyConnection(true);
  StopDriver();
}

TEST_F(Dwc3DisconnectDeferredUnpinTest, NonQualcommDisconnectUnpinsInResetHw) {
  StartDriver(/*bypass_platform_extension=*/true);
  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  const uint64_t vmo_size = UniqueVmoSize();

  ASSERT_NO_FATAL_FAILURE(
      SetupDeferredDisconnect(ep_address, vmo_size, /*start_active_transfer=*/true));

  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  // Trigger physical disconnect without a platform extension that powers down the core.
  ASSERT_NO_FATAL_FAILURE(TriggerDisconnectAndWaitForDci());

  // ResetHw() already ran synchronously before SetConnected(false) and before PowerDownCore(),
  // clearing dma_quiesce_uncertain and unpinning the deferred VMO while power_on() is still true.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(uep.ep.dma_quiesce_uncertain);
    EXPECT_FALSE(Dwc3TestHelper::HasUncertainDma(drv));
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
  });
  EXPECT_FALSE(IsVmoSizePinned(vmo_size));

  CompleteDeferredDisconnect();
  StopDriver();
}

TEST_F(Dwc3DisconnectDeferredUnpinTest,
       NonQualcommDisconnectResetTimeoutKeepsVmoPinnedUntilNextReset) {
  StartDriver(/*bypass_platform_extension=*/true);
  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  const uint64_t vmo_size = UniqueVmoSize();

  ASSERT_NO_FATAL_FAILURE(
      SetupDeferredDisconnect(ep_address, vmo_size, /*start_active_transfer=*/true));

  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  // Hold DCTL.CSFTRST set so ResetHw() times out during disconnect.
  auto stall_csftrst = std::make_shared<std::atomic<bool>>(true);
  dut_.RunInEnvironmentTypeContext([stall_csftrst](Environment& env) {
    auto& dctl = env.reg_region()[DCTL::Get().addr()];
    dctl.SetReadCallback([stall_csftrst] -> uint32_t {
      return stall_csftrst->load(std::memory_order_acquire)
                 ? DCTL::Get().FromValue(0).set_CSFTRST(1).reg_value()
                 : 0u;
    });
  });

  ASSERT_NO_FATAL_FAILURE(TriggerDisconnectAndWaitForDci());
  CompleteDeferredDisconnect();

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.dma_quiesce_uncertain);
    EXPECT_TRUE(Dwc3TestHelper::HasUncertainDma(drv));
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
  });
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  // Once CSFTRST clears, the next connect runs ResetHw(), clearing uncertain DMA and unpinning.
  stall_csftrst->store(false, std::memory_order_release);
  TriggerPhyConnection(true);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.dma_quiesce_uncertain);
    EXPECT_FALSE(Dwc3TestHelper::HasUncertainDma(drv));
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
  });
  EXPECT_FALSE(IsVmoSizePinned(vmo_size));

  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.reg_region()[DCTL::Get().addr()].SetReadCallback([] -> uint32_t { return 0; });
  });
  StopDriver();
}

TEST_F(Dwc3DisconnectDeferredUnpinTest, PendingConnectToEndpointDuringStopRepliesCanceled) {
  StartDriver(/*bypass_platform_extension=*/false);
  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  const uint64_t vmo_size = UniqueVmoSize();

  ASSERT_NO_FATAL_FAILURE(
      SetupDeferredDisconnect(ep_address, vmo_size, /*start_active_transfer=*/true));

  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  zx::result new_endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
  ASSERT_OK(new_endpoints);

  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto connect_done = std::make_shared<libsync::Completion>();
  auto connect_fidl_status = std::make_shared<std::atomic<zx_status_t>>(ZX_ERR_INTERNAL);
  auto connect_app_status = std::make_shared<std::atomic<zx_status_t>>(ZX_OK);
  async_dci->ConnectToEndpoint(ep_address, std::move(new_endpoints->server))
      .ThenExactlyOnce([connect_done, connect_fidl_status, connect_app_status](
                           fidl::WireUnownedResult<fdci::UsbDci::ConnectToEndpoint>& res) {
        connect_fidl_status->store(res.status(), std::memory_order_relaxed);
        if (res.ok()) {
          connect_app_status->store(res.value().is_error() ? res.value().error_value() : ZX_OK,
                                    std::memory_order_relaxed);
        }
        connect_done->Signal();
      });

  WaitForHardwareIdleCallback(ep_num);
  EXPECT_FALSE(connect_done->signaled());

  StopDriver();
  connect_done->Wait();
  EXPECT_OK(connect_fidl_status->load(std::memory_order_relaxed));
  EXPECT_STATUS(connect_app_status->load(std::memory_order_relaxed), ZX_ERR_CANCELED);
}

TEST_F(Dwc3DisconnectDeferredUnpinTest, ConnectToEndpointFailsWhenDmaQuiesceUncertain) {
  StartDriver(/*bypass_platform_extension=*/false);
  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  const uint64_t vmo_size = UniqueVmoSize();

  ASSERT_NO_FATAL_FAILURE(
      SetupDeferredDisconnect(ep_address, vmo_size, /*start_active_transfer=*/true));

  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  zx::result pending_endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
  ASSERT_OK(pending_endpoints);

  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto connect_done = std::make_shared<libsync::Completion>();
  async_dci->ConnectToEndpoint(ep_address, std::move(pending_endpoints->server))
      .ThenExactlyOnce(
          [connect_done](fidl::WireUnownedResult<fdci::UsbDci::ConnectToEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              ASSERT_TRUE(res.value().is_error());
              EXPECT_STATUS(res.value().error_value(), ZX_ERR_IO_NOT_PRESENT);
            }
            connect_done->Signal();
          });

  WaitForHardwareIdleCallback(ep_num);
  EXPECT_FALSE(connect_done->signaled());

  // Physical disconnect runs StopActiveTransfers() then StopEvents(). RemoveRequests() leaves
  // stale_cancels_to_ignore > 0 so ConnectToEndpoint stays parked until StopEvents() latches
  // dma_quiesce_uncertain, causing the pending connect to fail with ZX_ERR_IO_NOT_PRESENT while
  // deferred VMOs remain pinned.
  ASSERT_NO_FATAL_FAILURE(TriggerDisconnectAndWaitForDci());
  dut_.runtime().RunUntil([&] { return connect_done->signaled(); });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.ep.dma_quiesce_uncertain);
    EXPECT_FALSE(uep.connect_pending);
    EXPECT_FALSE(uep.server->IsBound());
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
  });
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  // Subsequent ConnectToEndpoint calls while dma_quiesce_uncertain is latched also fail immediately
  // with ZX_ERR_IO_NOT_PRESENT.
  {
    zx::result rejected_endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
    ASSERT_OK(rejected_endpoints);
    fidl::WireResult conn_res =
        dci_->ConnectToEndpoint(ep_address, std::move(rejected_endpoints->server));
    ASSERT_OK(conn_res.status());
    ASSERT_TRUE(conn_res.value().is_error());
    EXPECT_STATUS(conn_res.value().error_value(), ZX_ERR_IO_NOT_PRESENT);
  }
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  // Once PowerDownCore() powers off the core, dma_quiesce_uncertain clears, the deferred VMO is
  // unpinned, and ConnectToEndpoint succeeds again.
  CompleteDeferredDisconnect();
  EXPECT_FALSE(IsVmoSizePinned(vmo_size));

  {
    zx::result rebound_endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
    ASSERT_OK(rebound_endpoints);
    fidl::WireResult conn_res =
        dci_->ConnectToEndpoint(ep_address, std::move(rebound_endpoints->server));
    ASSERT_OK(conn_res.status());
    EXPECT_TRUE(conn_res.value().is_ok());
  }

  StopDriver();
}

TEST_F(Dwc3EndpointsTestBase, ConnectToEndpointRejectsInvalidEndpointHandle) {
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  // Over the FIDL client transport, encoding a non-optional invalid handle fails before dispatch.
  {
    fidl::WireResult invalid_res =
        dci_->ConnectToEndpoint(ep_address, fidl::ServerEnd<fendpoint::Endpoint>{});
    EXPECT_STATUS(invalid_res.status(), ZX_ERR_INVALID_ARGS);
  }

  // Invoke Dwc3::ConnectToEndpoint directly with an invalid ServerEnd to verify the server-side
  // guard replies ZX_ERR_INVALID_ARGS without setting connect_pending or binding the endpoint.
  zx::channel client_chan, server_chan;
  ASSERT_OK(zx::channel::create(0, &client_chan, &server_chan));
  class ChannelReplyTransaction final : public fidl::Transaction {
   public:
    explicit ChannelReplyTransaction(zx::unowned_channel chan) : chan_(chan) {}
    std::unique_ptr<Transaction> TakeOwnership() override {
      ADD_FAILURE() << "Unexpected TakeOwnership";
      return {};
    }
    zx_status_t Reply(fidl::OutgoingMessage* message, fidl::WriteOptions write_options) override {
      message->Write(chan_->borrow(), std::move(write_options));
      return message->status();
    }
    void Close(zx_status_t epitaph) override {
      ADD_FAILURE() << "Unexpected Close: " << zx_status_get_string(epitaph);
    }

   private:
    zx::unowned_channel chan_;
  };

  dut_.RunInDriverContext([&](Dwc3& drv) {
    fdci::UsbDciConnectToEndpointRequest req;
    req.ep_addr() = ep_address;
    ChannelReplyTransaction txn(server_chan.borrow());
    fidl::Server<fdci::UsbDci>::ConnectToEndpointCompleter::Sync completer(&txn);
    drv.ConnectToEndpoint(req, completer);

    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.connect_pending);
    EXPECT_FALSE(uep.server->IsBound());
  });

  alignas(FIDL_ALIGNMENT) uint8_t bytes[ZX_CHANNEL_MAX_MSG_BYTES];
  fidl::IncomingHeaderAndMessage msg =
      fidl::MessageRead(client_chan.borrow(), fidl::ChannelMessageStorageView{
                                                  .bytes = fidl::BufferSpan(bytes, sizeof(bytes)),
                                                  .handles = nullptr,
                                                  .handle_metadata = nullptr,
                                                  .handle_capacity = 0,
                                              });
  ASSERT_OK(msg.status());
  const fidl::WireFormatMetadata metadata =
      fidl::WireFormatMetadata::FromTransactionalHeader(*msg.header());
  fit::result decoded =
      fidl::StandaloneInplaceDecode<fidl::WireResponse<fdci::UsbDci::ConnectToEndpoint>>(
          std::move(msg).SkipTransactionHeader(), metadata);
  ASSERT_TRUE(decoded.is_ok()) << decoded.error_value();
  ASSERT_TRUE(decoded->is_err());
  EXPECT_STATUS(decoded->err(), ZX_ERR_INVALID_ARGS);

  zx::result valid_endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
  ASSERT_OK(valid_endpoints);
  fidl::WireResult valid_res =
      dci_->ConnectToEndpoint(ep_address, std::move(valid_endpoints->server));
  ASSERT_OK(valid_res.status());
  EXPECT_TRUE(valid_res.value().is_ok());
}

TEST_P(Dwc3EndpointsTest, ConnectToEndpointWhileCancelingWaitsForTransferEndedAndRebindsCleanly) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  const uint64_t vmo_size = UniqueVmoSize();
  RegisterVmo(1, vmo_size);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  const TransferState active_state =
      enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle;
  WaitForState(ep_num, active_state);

  // Calling ConnectToEndpoint while a channel is still bound must return ZX_ERR_ALREADY_BOUND
  // without canceling the active transfer or disturbing the bound client's VMO.
  {
    zx::result rejected_endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
    ASSERT_OK(rejected_endpoints);
    fidl::WireResult conn_res =
        dci_->ConnectToEndpoint(ep_address, std::move(rejected_endpoints->server));
    ASSERT_OK(conn_res.status());
    ASSERT_TRUE(conn_res.value().is_error());
    EXPECT_STATUS(conn_res.value().error_value(), ZX_ERR_ALREADY_BOUND);
    dut_.RunInDriverContext([&](Dwc3& drv) {
      UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
      EXPECT_EQ(uep.ep.transfer_state, active_state);
      EXPECT_TRUE(uep.server->IsBound());
      EXPECT_EQ(uep.server->GetRegisteredVmosInfo().size(), 1u);
    });
  }

  // Close the active channel so the endpoint becomes unbound while DEPENDXFER is still in flight.
  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  zx::result new_endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
  ASSERT_OK(new_endpoints);
  auto [new_client_end, new_server_end] = std::move(*new_endpoints);

  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto connect_done = std::make_shared<libsync::Completion>();
  async_dci->ConnectToEndpoint(ep_address, std::move(new_server_end))
      .ThenExactlyOnce(
          [connect_done](fidl::WireUnownedResult<fdci::UsbDci::ConnectToEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            connect_done->Signal();
          });

  WaitForHardwareIdleCallback(ep_num);
  EXPECT_FALSE(connect_done->signaled());

  // An overlapping ConnectToEndpoint while the first connect waits for hardware idle must return
  // ZX_ERR_ALREADY_BOUND without evicting the pending caller.
  {
    zx::result overlapping = fidl::CreateEndpoints<fendpoint::Endpoint>();
    ASSERT_OK(overlapping);
    fidl::WireResult overlap_res =
        dci_->ConnectToEndpoint(ep_address, std::move(overlapping->server));
    ASSERT_OK(overlap_res.status());
    ASSERT_TRUE(overlap_res.value().is_error());
    EXPECT_STATUS(overlap_res.value().error_value(), ZX_ERR_ALREADY_BOUND);
  }
  EXPECT_FALSE(connect_done->signaled());

  // Old VMO remains pinned while DMA cancellation is still in flight.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(), vmo_size);
    EXPECT_TRUE(uep.server->GetRegisteredVmosInfo().empty());
  });
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  // Deliver DEPEVT_CMD_CMPLT: old VMO is unpinned and the new Endpoint connection is bound.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return connect_done->signaled(); });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(), 0u);
    EXPECT_TRUE(uep.server->GetRegisteredVmosInfo().empty());
  });
  EXPECT_FALSE(IsVmoSizePinned(vmo_size));

  ep_client_.Bind(std::move(new_client_end), client_loop_.dispatcher(), &event_handler_);
  RegisterVmo(2, 4096);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    auto vmos = uep.server->GetRegisteredVmosInfo();
    ASSERT_EQ(vmos.size(), 1u);
    EXPECT_EQ(vmos[0].id, 2u);
  });
}

TEST_P(Dwc3EndpointsTest, DisableEndpointWhileActiveWaitsForTransferEndedBeforeReplying) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto disable_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce([disable_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        disable_done->Signal();
      });

  WaitForState(ep_num, TransferState::kCanceling);
  WaitForHardwareIdleCallback(ep_num);
  EXPECT_FALSE(disable_done->signaled());
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.ep.enabled);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return disable_done->signaled(); });
}

TEST_P(Dwc3EndpointsTest,
       PendingDisableAndConnectToEndpointStayParkedAcrossHandleResetEventUntilTransferEnded) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  const uint64_t vmo_size = UniqueVmoSize();
  RegisterVmo(1, vmo_size);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  zx::result new_endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
  ASSERT_OK(new_endpoints);

  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto disable_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce([disable_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        disable_done->Signal();
      });

  auto connect_done = std::make_shared<libsync::Completion>();
  async_dci->ConnectToEndpoint(ep_address, std::move(new_endpoints->server))
      .ThenExactlyOnce(
          [connect_done](fidl::WireUnownedResult<fdci::UsbDci::ConnectToEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            connect_done->Signal();
          });

  WaitForHardwareIdleCallback(ep_num, 2);
  EXPECT_FALSE(disable_done->signaled());
  EXPECT_FALSE(connect_done->signaled());

  // A USB bus reset cancels on_idle_callbacks but must leave hardware-idle waits parked until
  // DEPEVT_CMD_CMPLT arrives.
  auto ep0_cleanup = DeferClearDepcmdCallbacks(0);
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.reg_region()[DEPCMD::Get(0).addr()].SetReadCallback([]() -> uint32_t { return 0; });
  });
  dut_.RunInDriverContext([](Dwc3& drv) { Dwc3TestHelper::HandleResetEvent(drv); });
  dut_.runtime().RunUntilIdle();

  EXPECT_FALSE(disable_done->signaled());
  EXPECT_FALSE(connect_done->signaled());
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.on_hardware_idle_callbacks.size(), 2u);
    EXPECT_TRUE(uep.connect_pending);
    EXPECT_FALSE(uep.server->IsBound());
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
  });
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  // Deliver DEPEVT_CMD_CMPLT: deferred VMO unpins and both pending calls complete cleanly.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return disable_done->signaled() && connect_done->signaled(); });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.connect_pending);
    EXPECT_TRUE(uep.server->IsBound());
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
  });
  EXPECT_FALSE(IsVmoSizePinned(vmo_size));
}

TEST_P(Dwc3EndpointsTest, PendingDisableAndConnectStayParkedWhileStaleCancelPending) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  const uint64_t vmo_size = UniqueVmoSize();
  RegisterVmo(1, vmo_size);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  auto dalepena_disabled = std::make_shared<std::atomic<bool>>(false);
  dut_.RunInEnvironmentTypeContext([ep_num, dalepena_disabled](Environment& env) {
    env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback(
        [ep_num, dalepena_disabled](uint64_t val) {
          if ((val & (1u << ep_num)) == 0) {
            dalepena_disabled->store(true, std::memory_order_relaxed);
          }
        });
  });
  auto cleanup_dalepena = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  zx::result new_endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
  ASSERT_OK(new_endpoints);

  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto disable_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce([disable_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
        EXPECT_OK(res.status());
        if (res.ok()) {
          EXPECT_TRUE(res.value().is_ok());
        }
        disable_done->Signal();
      });

  auto connect_done = std::make_shared<libsync::Completion>();
  async_dci->ConnectToEndpoint(ep_address, std::move(new_endpoints->server))
      .ThenExactlyOnce(
          [connect_done](fidl::WireUnownedResult<fdci::UsbDci::ConnectToEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            connect_done->Signal();
          });

  WaitForHardwareIdleCallback(ep_num, 2);

  // RemoveRequests() while kCanceling sets transfer_state = kIdle and records a stale cancel.
  // Hardware-idle callbacks must stay parked until DEPEVT_CMD_CMPLT clears DALEPENA and unpins
  // deferred VMOs.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    Dwc3TestHelper::RemoveRequests(drv, uep, ZX_ERR_IO_NOT_PRESENT);
  });
  dut_.runtime().RunUntilIdle();

  EXPECT_FALSE(dalepena_disabled->load(std::memory_order_relaxed));
  EXPECT_FALSE(disable_done->signaled());
  EXPECT_FALSE(connect_done->signaled());
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.transfer_state, TransferState::kIdle);
    EXPECT_EQ(uep.ep.stale_cancels_to_ignore, 1u);
    EXPECT_EQ(uep.on_hardware_idle_callbacks.size(), 2u);
    EXPECT_TRUE(uep.connect_pending);
    EXPECT_FALSE(uep.server->IsBound());
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
  });
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  // A new DisableEndpoint arriving while stale_cancels_to_ignore > 0 also waits instead of taking
  // the synchronous idle fast path.
  auto disable2_done = std::make_shared<libsync::Completion>();
  async_dci->DisableEndpoint(ep_address)
      .ThenExactlyOnce(
          [disable2_done](fidl::WireUnownedResult<fdci::UsbDci::DisableEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            disable2_done->Signal();
          });
  WaitForHardwareIdleCallback(ep_num, 3);
  EXPECT_FALSE(disable2_done->signaled());

  // Deliver the stale DEPEVT_CMD_CMPLT: DALEPENA clears, deferred VMO unpins, and all parked
  // hardware-idle callbacks complete.
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] {
    return disable_done->signaled() && connect_done->signaled() && disable2_done->signaled();
  });

  EXPECT_TRUE(dalepena_disabled->load(std::memory_order_relaxed));
  EXPECT_FALSE(IsVmoSizePinned(vmo_size));
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.ep.stale_cancels_to_ignore, 0u);
    EXPECT_FALSE(uep.connect_pending);
    EXPECT_TRUE(uep.server->IsBound());
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
  });
}

TEST_P(Dwc3EndpointsTest, DisconnectEndpointCancelsActiveTransferUnpinsAndAllowsRebind) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  const uint64_t vmo_size = UniqueVmoSize();
  RegisterVmo(1, vmo_size);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto disconnect_done = std::make_shared<libsync::Completion>();
  async_dci->DisconnectEndpoint(ep_address)
      .ThenExactlyOnce(
          [disconnect_done](fidl::WireUnownedResult<fdci::UsbDci::DisconnectEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            disconnect_done->Signal();
          });

  WaitForState(ep_num, TransferState::kCanceling);
  WaitForHardwareIdleCallback(ep_num);
  EXPECT_FALSE(disconnect_done->signaled());

  // The channel is already closed with ZX_ERR_CANCELED without sending final completion events,
  // while the retired VMO stays pinned until DMA drains.
  EXPECT_STATUS(event_handler_.WaitForFidlError(), ZX_ERR_CANCELED);
  EXPECT_EQ(event_handler_.completion_count(), 0u);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.server->IsBound());
    EXPECT_TRUE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(), vmo_size);
    EXPECT_TRUE(uep.server->GetRegisteredVmosInfo().empty());
  });
  EXPECT_TRUE(IsVmoSizePinned(vmo_size));

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return disconnect_done->signaled(); });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.server->IsBound());
    EXPECT_FALSE(uep.server->HasDeferredUnpinVmos());
    EXPECT_EQ(uep.server->GetTotalPinnedBytes(), 0u);
  });
  EXPECT_FALSE(IsVmoSizePinned(vmo_size));

  // Subsequent ConnectToEndpoint succeeds immediately on the idle endpoint.
  zx::result new_endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
  ASSERT_OK(new_endpoints);
  fidl::WireResult conn_res = dci_->ConnectToEndpoint(ep_address, std::move(new_endpoints->server));
  ASSERT_OK(conn_res.status());
  ASSERT_TRUE(conn_res.value().is_ok());

  ep_client_ = {};
  ep_client_.Bind(std::move(new_endpoints->client), client_loop_.dispatcher(), &event_handler_);
  RegisterVmo(2, 4096);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    auto vmos = uep.server->GetRegisteredVmosInfo();
    ASSERT_EQ(vmos.size(), 1u);
    EXPECT_EQ(vmos[0].id, 2u);
  });
}

TEST_P(Dwc3EndpointsTest, DisconnectEndpointIsIdempotentWhenUnbound) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  // Disconnecting an unbound, idle endpoint succeeds immediately.
  {
    fidl::WireResult disconnect_res = dci_->DisconnectEndpoint(ep_address);
    ASSERT_OK(disconnect_res.status());
    ASSERT_TRUE(disconnect_res.value().is_ok());
  }

  // Disconnecting an already-unbound endpoint with an active cancellation in flight waits for
  // hardware idle and unpins deferred VMOs before replying.
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  const uint64_t vmo_size = UniqueVmoSize();
  RegisterVmo(1, vmo_size);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);
  ASSERT_TRUE(IsVmoSizePinned(vmo_size));

  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto disconnect_done = std::make_shared<libsync::Completion>();
  async_dci->DisconnectEndpoint(ep_address)
      .ThenExactlyOnce(
          [disconnect_done](fidl::WireUnownedResult<fdci::UsbDci::DisconnectEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            disconnect_done->Signal();
          });

  WaitForHardwareIdleCallback(ep_num);
  EXPECT_FALSE(disconnect_done->signaled());

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return disconnect_done->signaled(); });
  EXPECT_FALSE(IsVmoSizePinned(vmo_size));
}

TEST_P(Dwc3EndpointsTest, DisconnectEndpointCancelsPendingConnectToEndpoint) {
  const bool enqueue_many = GetParam();
  TriggerConnection();

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);

  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferNotReady(drv, ep_num, 0); });
  dut_.runtime().RunUntilIdle();

  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1);
  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferStarted(drv, ep_num, kResourceId); });
  WaitForState(ep_num, enqueue_many ? TransferState::kActiveOngoing : TransferState::kActiveSingle);

  ep_client_ = {};
  WaitForUnbound(ep_num, TransferState::kCanceling);

  zx::result pending_endpoints = fidl::CreateEndpoints<fendpoint::Endpoint>();
  ASSERT_OK(pending_endpoints);

  fidl::WireSharedClient<fdci::UsbDci> async_dci = ConnectAsyncDci();
  auto connect_done = std::make_shared<libsync::Completion>();
  async_dci->ConnectToEndpoint(ep_address, std::move(pending_endpoints->server))
      .ThenExactlyOnce(
          [connect_done](fidl::WireUnownedResult<fdci::UsbDci::ConnectToEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_error());
              if (res.value().is_error()) {
                EXPECT_STATUS(res.value().error_value(), ZX_ERR_CANCELED);
              }
            }
            connect_done->Signal();
          });
  WaitForHardwareIdleCallback(ep_num);

  auto disconnect_done = std::make_shared<libsync::Completion>();
  async_dci->DisconnectEndpoint(ep_address)
      .ThenExactlyOnce(
          [disconnect_done](fidl::WireUnownedResult<fdci::UsbDci::DisconnectEndpoint>& res) {
            EXPECT_OK(res.status());
            if (res.ok()) {
              EXPECT_TRUE(res.value().is_ok());
            }
            disconnect_done->Signal();
          });
  WaitForHardwareIdleCallback(ep_num, 2);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&] { return connect_done->signaled() && disconnect_done->signaled(); });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    UserEndpoint& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_FALSE(uep.connect_pending);
    EXPECT_FALSE(uep.server->IsBound());
  });
}

TEST_F(Dwc3EndpointsTestBase, DisconnectEndpointRejectsInvalidAddress) {
  TriggerConnection();

  for (uint8_t bad_addr : {uint8_t{0x00}, uint8_t{0x80}, uint8_t{0x12}, uint8_t{0x7F}}) {
    fidl::WireResult disconnect_res = dci_->DisconnectEndpoint(bad_addr);
    ASSERT_OK(disconnect_res.status());
    ASSERT_TRUE(disconnect_res.value().is_error());
    EXPECT_STATUS(disconnect_res.value().error_value(), ZX_ERR_INVALID_ARGS);
  }
}

INSTANTIATE_TEST_SUITE_P(Dwc3EndpointsTestCases, Dwc3EndpointsTest, testing::Bool());

using Dwc3CoherentEndpointsTest = Dwc3EndpointsTestFixture<UnmanagedTestFixture>;

TEST_F(Dwc3CoherentEndpointsTest, BulkOutOngoingMultiTrbShortPacketInspectAndCancel) {
  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.SetIoCoherentDma(true); });
  SetUpAndPowerOnDriver();
  auto teardown = fit::defer([&]() {
    ep_client_ = {};
    dci_ = {};
    TearDownAndPowerOffDriver();
  });

  auto dci_service = dut_.Connect<fdci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok()) << dci_service.status_string();
  dci_.Bind(std::move(*dci_service));
  fidl::WireResult start_res = dci_->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());

  const uint8_t ep_address = 0x02;
  const uint8_t ep_num = UsbAddressToEpNum(ep_address);
  SetupEndpoint(ep_address, fdescriptor::EndpointType::kBulk, 512);
  RegisterVmo(1, 4096);
  RegisterVmo(2, 4096);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    ASSERT_TRUE(drv.io_coherent_dma());
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.cache_mode(), DmaCacheMode::kCachedCoherent);
    TriggerEpTransferNotReady(drv, ep_num, 0);
  });
  ASSERT_FALSE(HasFatalFailure());
  dut_.runtime().RunUntilIdle();

  // Queue a 2-region scatter-gather Bulk OUT request, generating 2 chained TRBs on a coherent ring.
  {
    frequest::BufferRegion region1;
    region1.vmo_id(1);
    region1.offset(0);
    region1.size(512);

    frequest::BufferRegion region2;
    region2.vmo_id(2);
    region2.offset(0);
    region2.size(512);

    std::vector<frequest::BufferRegion> regions;
    regions.reserve(2);
    regions.push_back(std::move(region1));
    regions.push_back(std::move(region2));

    frequest::Request req;
    req.data(std::move(regions));
    req.defer_completion(false);
    req.information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo{}));
    req.short_(false);

    std::vector<frequest::Request> reqs;
    reqs.push_back(std::move(req));
    fit::result result = ep_client_->QueueRequests({std::move(reqs)});
    ASSERT_TRUE(result.is_ok()) << "QueueRequests failed: "
                                << result.error_value().FormatDescription();
  }

  WaitForState(ep_num, TransferState::kStartingOngoing);
  WaitForActiveCount(ep_num, 1u);

  dwc3_trb_t* first_trb = nullptr;
  dwc3_trb_t* second_trb = nullptr;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_EQ(uep.fifo.GetActiveCount(), 2u);
    ASSERT_EQ(uep.ep.queued_trbs, 2u);
    first_trb = uep.fifo.current_read();
    dwc3_trb_t* fifo_base = first_trb - uep.fifo.ReadOffset();
    second_trb = fifo_base + ((uep.fifo.ReadOffset() + 1) % uep.fifo.TotalSlots());

    // Exercise coherent Fifo::Read() in dwc3-metrics.cc while active TRBs are pending.
    auto hierarchy = fpromise::run_single_threaded(
                         inspect::ReadFromInspector(Dwc3TestHelper::RecordMetrics(drv)))
                         .take_value();
    const auto* coherent_prop =
        hierarchy.node().get_property<inspect::BoolPropertyValue>("io_coherent_dma");
    ASSERT_NE(coherent_prop, nullptr);
    EXPECT_TRUE(coherent_prop->value());

    const auto* active_trbs = hierarchy.GetByPath(
        {"endpoints", std::format("endpoint-0x{:02x}", ep_num), "trb_fifo", "active_trbs"});
    ASSERT_NE(active_trbs, nullptr);
    EXPECT_EQ(active_trbs->children().size(), 2u);
    for (const auto& child : active_trbs->children()) {
      const auto* hwo = child.node().get_property<inspect::BoolPropertyValue>("hardware_owned");
      ASSERT_NE(hwo, nullptr);
      EXPECT_TRUE(hwo->value());
    }

    TriggerEpTransferStarted(drv, ep_num, kResourceId);
  });
  ASSERT_FALSE(HasFatalFailure());
  WaitForState(ep_num, TransferState::kActiveOngoing);

  // Simulate hardware completing TRB 0 with a short packet (128 bytes received -> 384 residual).
  // Exercises coherent TrbFifo::ReadOne() and coherent TrbFifo::SkipTrbs() on the trailing TRB.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    first_trb->status = TRB_BUFSIZ(384) | TRB_SPR;
    first_trb->control &= ~TRB_HWO;
    Dwc3TestHelper::HandleEpTransferInProgressEvent(drv, ep_num);
  });
  dut_.runtime().RunUntilIdle();

  std::vector<CompletionResult> completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(completions.size(), 1UL);
  EXPECT_OK(completions[0].status);
  EXPECT_EQ(completions[0].transfer_size, 128UL);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.fifo.IsEmpty());
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_EQ(second_trb->control & TRB_HWO, 0u);
  });

  // Queue another request on the live coherent ongoing ring (DEPUPDXFER) and cancel it.
  QueueRequest(1, 0, 512, fdescriptor::EndpointType::kBulk);
  WaitForActiveCount(ep_num, 1u);

  dwc3_trb_t* canceled_trb = nullptr;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    ASSERT_EQ(uep.fifo.GetActiveCount(), 1u);
    canceled_trb = uep.fifo.current_read();
    EXPECT_NE(canceled_trb->control & TRB_HWO, 0u);
  });
  ASSERT_FALSE(HasFatalFailure());

  auto cancel_result =
      std::make_shared<std::optional<fidl::Result<fendpoint::Endpoint::CancelAll>>>();
  auto cancel_completed = std::make_shared<libsync::Completion>();
  ep_client_->CancelAll().Then(
      [cancel_result, cancel_completed](fidl::Result<fendpoint::Endpoint::CancelAll>& res) {
        *cancel_result = std::move(res);
        cancel_completed->Signal();
      });
  WaitForState(ep_num, TransferState::kCanceling);

  dut_.RunInDriverContext([&](Dwc3& drv) { TriggerEpTransferEnded(drv, ep_num); });
  dut_.runtime().RunUntil([&]() { return cancel_completed->signaled(); });
  ASSERT_TRUE(cancel_result->has_value());
  EXPECT_TRUE((*cancel_result)->is_ok());

  std::vector<CompletionResult> cancel_completions = event_handler_.WaitForCompletions(1);
  ASSERT_EQ(cancel_completions.size(), 1UL);
  EXPECT_STATUS(cancel_completions[0].status, ZX_ERR_CANCELED);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_TRUE(uep.fifo.IsEmpty());
    EXPECT_EQ(uep.ep.queued_trbs, 0u);
    EXPECT_EQ(canceled_trb->control & TRB_HWO, 0u);
  });
}

}  // namespace

}  // namespace dwc3
