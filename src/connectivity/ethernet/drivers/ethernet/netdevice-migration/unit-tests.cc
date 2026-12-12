// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.network.driver/cpp/driver/fidl.h>
#include <fidl/fuchsia.hardware.network/cpp/fidl.h>
#include <fidl/fuchsia.net/cpp/wire_types.h>
#include <fuchsia/hardware/ethernet/cpp/banjo.h>
#include <lib/fake-bti/bti.h>
#include <lib/fdf/cpp/arena.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/bti.h>
#include <lib/zx/time.h>
#include <lib/zx/vmo.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <iterator>
#include <mutex>
#include <numeric>
#include <optional>
#include <set>
#include <span>
#include <string>
#include <tuple>
#include <unordered_set>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/connectivity/ethernet/drivers/ethernet/netdevice-migration/fixture.h"
#include "src/connectivity/ethernet/drivers/ethernet/netdevice-migration/netdevice_migration.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/lib/testing/predicates/status.h"

namespace netdev = fuchsia_hardware_network_driver;

namespace {

using netdevice_migration_testing::FakeEthernetImpl;
using netdevice_migration_testing::FakeNetworkDeviceIfc;
using netdevice_migration_testing::kFifoDepth;
using netdevice_migration_testing::kMaxBufferSize;
using netdevice_migration_testing::kNetbufSz;
using netdevice_migration_testing::kVmoId;
using netdevice_migration_testing::kVmoSize;
using netdevice_migration_testing::NetdeviceMigrationDefaultSetupTest;
using netdevice_migration_testing::NetdeviceMigrationTest;
using netdevice_migration_testing::SetParamCall;

// Thread-safe countdown supporting bounded waits and failure on over-decrement.
class BoundedCountdown {
 public:
  explicit BoundedCountdown(size_t expected) : remaining_(expected) {
    if (expected == 0) {
      done_.Signal();
    }
  }

  void CountDown() {
    bool should_signal = false;
    {
      std::scoped_lock lock(mutex_);
      if (remaining_ == 0) {
        ADD_FAILURE() << "BoundedCountdown decremented past zero";
        return;
      }
      should_signal = (--remaining_ == 0);
    }
    if (should_signal) {
      done_.Signal();
    }
  }

  [[nodiscard]] zx_status_t Wait(zx::time deadline) { return done_.Wait(deadline); }

 private:
  std::mutex mutex_;
  size_t remaining_ __TA_GUARDED(mutex_);
  libsync::Completion done_;
};

class NetdeviceMigrationEthernetDmaSetupTest : public NetdeviceMigrationTest {
 protected:
  void SetUp() override {
    fit::deferred_callback clear_bti_handler = ScopedEthernetHandler(
        &FakeEthernetImpl::SetGetBtiHandler,
        [](zx::bti* out_bti) { EXPECT_OK(fake_bti_create(out_bti->reset_and_get_address())); });
    ASSERT_NO_FATAL_FAILURE(SetUpWithFeatures(ETHERNET_FEATURE_DMA));
    clear_bti_handler.call();
    RunWithFakeEthernet(
        [](FakeEthernetImpl& fake_ethernet) { EXPECT_EQ(fake_ethernet.get_bti_calls(), 1u); });
  }
};

class NetdeviceMigrationEthernetSetupTest : public NetdeviceMigrationDefaultSetupTest {
 protected:
  void SetUp() override {
    ASSERT_NO_FATAL_FAILURE(NetdeviceMigrationDefaultSetupTest::SetUp());
    ASSERT_NO_FATAL_FAILURE(StartEthernet());
  }
};

struct PortClassTestCase {
  std::string name;
  ethernet_feature_t features;
  fuchsia_hardware_network::PortClass expected_port_class;
};

const PortClassTestCase port_class_test_cases[]{
    {
        .name = "Ethernet",
        .features = 0,
        .expected_port_class = fuchsia_hardware_network::PortClass::kEthernet,
    },
    {
        .name = "WLAN",
        .features = ETHERNET_FEATURE_WLAN,
        .expected_port_class = fuchsia_hardware_network::PortClass::kWlanClient,
    },
    {
        .name = "WLAN_AP",
        .features = ETHERNET_FEATURE_WLAN_AP,
        .expected_port_class = fuchsia_hardware_network::PortClass::kWlanAp,
    },
    {
        .name = "WLAN_AP_and_WLAN",
        .features = ETHERNET_FEATURE_WLAN_AP | ETHERNET_FEATURE_WLAN,
        .expected_port_class = fuchsia_hardware_network::PortClass::kWlanAp,
    },
    {
        .name = "Virtual",
        .features = ETHERNET_FEATURE_SYNTH,
        .expected_port_class = fuchsia_hardware_network::PortClass::kVirtual,
    },
};

class PortClassSetupTest : public NetdeviceMigrationTest,
                           public testing::WithParamInterface<PortClassTestCase> {};

TEST_P(PortClassSetupTest, PortClassTest) {
  const PortClassTestCase test_case = GetParam();
  ASSERT_NO_FATAL_FAILURE(SetUpWithFeatures(test_case.features));
  RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
    const fuchsia_hardware_network::PortBaseInfo port_info = helper.PortInfo();
    ASSERT_EQ(test_case.expected_port_class, port_info.port_class());
  });
}

INSTANTIATE_TEST_SUITE_P(NetdeviceMigration, PortClassSetupTest,
                         testing::ValuesIn<PortClassTestCase>(port_class_test_cases),
                         [](const testing::TestParamInfo<PortClassSetupTest::ParamType>& info) {
                           return info.param.name;
                         });

TEST_F(NetdeviceMigrationDefaultSetupTest, DeviceInfoPreconditions) {
  RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
    const netdev::DeviceImplInfo& info = helper.Info();
    // buffer_alignment > max_buffer_length leads to either unnecessary wasting of contiguous
    // memory, or for the configuration to be rejected altogether.
    ASSERT_LE(info.buffer_alignment(), info.max_buffer_length());
  });
}

TEST_F(NetdeviceMigrationDefaultSetupTest, NetworkDeviceImplInit) {
  fdf::Arena arena(0u);
  auto [client, server] = fdf::Endpoints<netdev::NetworkDeviceIfc>::Create();
  fdf::WireUnownedResult result = NetDeviceClient().buffer(arena)->Init(std::move(client));
  ASSERT_OK(result.status());
  EXPECT_STATUS(result->s, ZX_ERR_ALREADY_BOUND);
}

TEST_F(NetdeviceMigrationDefaultSetupTest, NetworkDeviceImplStartStop) {
  constexpr struct {
    const char* name;
    bool device_started;
    // Step calls ImplStart if set, ImplStop otherwise.
    std::optional<zx_status_t> start_status;
  } kTestSteps[] = {
      {
          .name = "successful start",
          .device_started = true,
          .start_status = ZX_OK,
      },
      {
          .name = "already bound start",
          .device_started = true,
          .start_status = ZX_ERR_ALREADY_BOUND,
      },
      {
          .name = "stop",
      },
  };
  RunWithFakeEthernet(
      [](FakeEthernetImpl& fake_ethernet) { EXPECT_EQ(fake_ethernet.stop_calls(), 0u); });
  for (const auto& step : kTestSteps) {
    SCOPED_TRACE(step.name);
    size_t stop_calls_before = 0;
    RunWithFakeEthernet(
        [&](FakeEthernetImpl& fake_ethernet) { stop_calls_before = fake_ethernet.stop_calls(); });
    if (step.start_status.has_value()) {
      ASSERT_NO_FATAL_FAILURE(NetdevImplStart(step.start_status.value()));
      RunWithFakeEthernet([&](FakeEthernetImpl& fake_ethernet) {
        EXPECT_EQ(fake_ethernet.stop_calls(), stop_calls_before);
      });
    } else {
      fdf::Arena arena(0u);
      ASSERT_OK(NetDeviceClient().buffer(arena)->Stop().status());
      RunWithFakeEthernet([&](FakeEthernetImpl& fake_ethernet) {
        EXPECT_EQ(fake_ethernet.stop_calls(), stop_calls_before + 1);
      });
    }
    RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
      EXPECT_EQ(helper.IsTxStarted(), step.device_started);
      EXPECT_EQ(helper.IsRxStarted(), step.device_started);
    });
  }
}

TEST_F(NetdeviceMigrationEthernetSetupTest, EthernetIfcStatus) {
  fdf::Arena arena(0u);
  fdf::WireUnownedResult result = PortClient().buffer(arena)->GetStatus();
  ASSERT_OK(result.status());

  EXPECT_EQ(result->status.mtu(), ETH_MTU_SIZE);
  EXPECT_EQ(result->status.flags(), fuchsia_hardware_network::wire::StatusFlags{});

  libsync::Completion port_status_changed;
  fit::deferred_callback clear_port_status = ExpectOnlinePortStatusChanged(port_status_changed);

  EthernetIfcClient().Status(ETHERNET_STATUS_ONLINE);
  ASSERT_OK(port_status_changed.Wait(zx::deadline_after(kWaitTimeout)));
  clear_port_status.call();
  EXPECT_EQ(FakeNetworkDevice().port_status_changed_calls(), 1u);

  result = PortClient().buffer(arena)->GetStatus();
  ASSERT_OK(result.status());
  EXPECT_EQ(result->status.mtu(), ETH_MTU_SIZE);
  EXPECT_EQ(result->status.flags(), fuchsia_hardware_network::wire::StatusFlags::kOnline);
}

TEST_F(NetdeviceMigrationDefaultSetupTest, EthernetIfcStatusCalledFromEthernetImplStart) {
  libsync::Completion eth_started;
  fit::deferred_callback clear_start_handler = ScopedEthernetHandler(
      &FakeEthernetImpl::SetStartHandler, [&](const ethernet_ifc_protocol_t* proto) -> zx_status_t {
        auto client = ddk::EthernetIfcProtocolClient(proto);
        client.Status(ETHERNET_STATUS_ONLINE);
        eth_started.Signal();
        return ZX_OK;
      });
  libsync::Completion port_status_changed;
  fit::deferred_callback clear_port_status = ExpectOnlinePortStatusChanged(port_status_changed);

  ASSERT_NO_FATAL_FAILURE(NetdevImplPrepareVmo(kVmoId));
  ASSERT_NO_FATAL_FAILURE(NetdevImplStart(ZX_OK));
  // We don't need to provide any buffers. Just calling QueueRxSpace will trigger Ethernet start.
  // Provide an empty list of expectations so that the QueueRxSpace method doesn't overwrite our
  // start handler above.
  ASSERT_NO_FATAL_FAILURE(QueueRxSpace({}, 0, {}));

  ASSERT_OK(eth_started.Wait(zx::deadline_after(kWaitTimeout)));
  clear_start_handler.call();
  ASSERT_OK(port_status_changed.Wait(zx::deadline_after(kWaitTimeout)));
  clear_port_status.call();
  EXPECT_EQ(FakeNetworkDevice().port_status_changed_calls(), 1u);
  RunWithFakeEthernet(
      [](FakeEthernetImpl& fake_ethernet) { EXPECT_EQ(fake_ethernet.start_calls(), 1u); });

  fdf::Arena arena(0u);
  fdf::WireUnownedResult result = PortClient().buffer(arena)->GetStatus();
  ASSERT_OK(result.status());
  EXPECT_EQ(result->status.mtu(), ETH_MTU_SIZE);
  EXPECT_EQ(result->status.flags(), fuchsia_hardware_network::wire::StatusFlags::kOnline);
}

TEST_F(NetdeviceMigrationEthernetDmaSetupTest, NetworkDeviceImplPrepareReleaseVmo) {
  constexpr uint8_t kVMOs = 3;
  std::array<fake_bti_pinned_vmo_info_t, kVMOs> pinned_vmos;
  size_t pinned;
  RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
    ASSERT_OK(fake_bti_get_pinned_vmos(helper.Bti().get(), pinned_vmos.data(), pinned_vmos.size(),
                                       &pinned));
  });
  ASSERT_EQ(pinned, 0u);

  for (uint8_t vmo_id = 1; vmo_id <= kVMOs; vmo_id++) {
    ASSERT_NO_FATAL_FAILURE(NetdevImplPrepareVmo(vmo_id));
    RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
      ASSERT_OK(fake_bti_get_pinned_vmos(helper.Bti().get(), pinned_vmos.data(), pinned_vmos.size(),
                                         &pinned));
      ASSERT_EQ(pinned, vmo_id);
      helper.WithVmoStore<void>(
          [vmo_id](netdevice_migration::NetdeviceMigrationVmoStore& vmo_store) {
            auto* stored = vmo_store.GetVmo(vmo_id);
            ASSERT_NE(stored, nullptr);
            auto data = stored->data();
            ASSERT_EQ(data.size(), kVmoSize);
          });
    });
  }

  fdf::Arena arena(0u);
  for (uint8_t vmo_id = pinned_vmos.size(); vmo_id > 0;) {
    ASSERT_OK(NetDeviceClient().buffer(arena)->ReleaseVmo(vmo_id--).status());
    RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
      ASSERT_OK(fake_bti_get_pinned_vmos(helper.Bti().get(), pinned_vmos.data(), pinned_vmos.size(),
                                         &pinned));
    });
    ASSERT_EQ(pinned, vmo_id);
  }
}

TEST_F(NetdeviceMigrationTest, NetworkDeviceDoesNotGetBtiIfEthDoesNotSupportDma) {
  RunWithFakeEthernet([](FakeEthernetImpl& fake_ethernet) {
    fake_ethernet.SetInfo({
        .features = 0,
        .netbuf_size = sizeof(ethernet_netbuf_t),
    });
  });
  ASSERT_OK(StartDriver().status_value());
  RunWithFakeEthernet([](FakeEthernetImpl& fake_ethernet) {
    EXPECT_EQ(fake_ethernet.query_calls(), 1u);
    EXPECT_EQ(fake_ethernet.get_bti_calls(), 0u);
  });
}

TEST_F(NetdeviceMigrationTest, InvalidNetbufSzRemovesDriver) {
  RunWithFakeEthernet([](FakeEthernetImpl& fake_ethernet) {
    fake_ethernet.SetInfo({
        .netbuf_size = sizeof(ethernet_netbuf_t) / 2,
    });
  });
  EXPECT_EQ(StartDriver().status_value(), ZX_ERR_NOT_SUPPORTED);
  RunWithFakeEthernet(
      [](FakeEthernetImpl& fake_ethernet) { EXPECT_EQ(fake_ethernet.query_calls(), 1u); });
}

TEST_F(NetdeviceMigrationDefaultSetupTest, ObservesNetbufSz) {
  RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
    helper.WithNetbufPool<void>([](netdevice_migration::NetbufPool& netbuf_pool) {
      std::optional netbuf = netbuf_pool.pop();
      ASSERT_TRUE(netbuf.has_value());
      ASSERT_GE(netbuf->size(), kNetbufSz);
    });
  });
}

TEST_F(NetdeviceMigrationDefaultSetupTest, NetworkDeviceImplQueueRxSpace) {
  // Literals have been arbitrarily selected in order to have distinct space
  // buffers to assert on, while observing preconditions on length.
  netdev::wire::RxSpaceBuffer spaces[] = {
      {
          .region = {
              .offset = 42,
              .length = ETH_MTU_SIZE,
          },
      },
      {
          .region = {
              .offset = 0,
              .length = kMaxBufferSize,
          },
      },
      {
          .region = {
              .offset = 13,
              .length = ETH_MTU_SIZE + 100,
          },
      },
  };
  // An unstarted netdevice will immediately return queued buffers.
  BoundedCountdown completed_rx(std::size(spaces));
  fit::deferred_callback clear_complete_rx =
      ScopedNetworkDeviceHandler(&FakeNetworkDeviceIfc::SetCompleteRxHandler,
                                 [&](netdev::wire::NetworkDeviceIfcCompleteRxRequest* request) {
                                   EXPECT_EQ(request->rx.size(), 1u);
                                   completed_rx.CountDown();
                                 });

  // Do not expect anything from QueueRxSpace here, it shouldn't do anything other than returns the
  // buffers before Start is called.
  ASSERT_NO_FATAL_FAILURE(QueueRxSpace(spaces, std::size(spaces), {}));
  ASSERT_OK(completed_rx.Wait(zx::deadline_after(kWaitTimeout)));
  clear_complete_rx.call();
  EXPECT_EQ(FakeNetworkDevice().complete_rx_calls(), std::size(spaces));

  ASSERT_NO_FATAL_FAILURE(NetdevImplStart(ZX_OK));
  RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
    helper.WithRxSpaces<void>([](auto& rx_spaces) { EXPECT_TRUE(rx_spaces.empty()); });
  });
  ASSERT_NO_FATAL_FAILURE(QueueRxSpace(spaces, std::size(spaces)));
  RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
    helper.WithRxSpaces<void>([&spaces](auto& rx_spaces) {
      ASSERT_EQ(rx_spaces.size(), std::size(spaces));
      for (const netdev::wire::RxSpaceBuffer& space : spaces) {
        EXPECT_EQ(rx_spaces.front().region.offset, space.region.offset);
        EXPECT_EQ(rx_spaces.front().region.length, space.region.length);
        rx_spaces.pop();
      }
    });
  });
}

class QueueRxSpaceFailedPreconditionTest : public NetdeviceMigrationDefaultSetupTest,
                                           public testing::WithParamInterface<uint64_t> {};

TEST_P(QueueRxSpaceFailedPreconditionTest, RemovesDriver) {
  constexpr uint32_t kSpaceId = 13;
  netdev::wire::RxSpaceBuffer spaces[] = {
      {
          .id = kSpaceId,
          .region = {
              .length = GetParam(),
          },
      },
  };
  AssertDriverIsRunning();
  ASSERT_NO_FATAL_FAILURE(NetdevImplStart(ZX_OK));
  // CompleteRx will not be called so do not set a CompleteRx handler. Also don't set expectations
  // in QueueRxSpace since nothing should be called when the input is not valid.
  ASSERT_NO_FATAL_FAILURE(QueueRxSpace(spaces, std::size(spaces), {}));
  WaitUntilDriverIsNotRunning();
}

INSTANTIATE_TEST_SUITE_P(
    NetdeviceMigration, QueueRxSpaceFailedPreconditionTest, testing::Values(2 * kMaxBufferSize, 0),
    [](const testing::TestParamInfo<QueueRxSpaceFailedPreconditionTest::ParamType>& info) {
      if (info.param == 2 * kMaxBufferSize) {
        return std::string("TooBig");
      }
      if (info.param == 0) {
        return std::string("TooSmall");
      }
      return fxl::StringPrintf("UnknownParam_%lu", info.param);
    });

TEST_F(NetdeviceMigrationDefaultSetupTest, EthernetIfcRecv) {
  constexpr uint32_t kSpaceId = 42;
  ASSERT_NO_FATAL_FAILURE(NetdevImplPrepareVmo(kVmoId));
  ASSERT_NO_FATAL_FAILURE(NetdevImplStart(ZX_OK));
  netdev::wire::RxSpaceBuffer spaces[] = {
      {
          .id = kSpaceId,
          .region = {
              .vmo = kVmoId,
              .offset = 0,
              .length = kMaxBufferSize,
          },
      },
  };
  ASSERT_NO_FATAL_FAILURE(QueueRxSpace(spaces, std::size(spaces)));
  constexpr uint8_t rcvd[] = {0, 1, 2, 3, 4, 5, 6, 7};
  libsync::Completion completed_rx;
  fit::deferred_callback clear_complete_rx = ScopedNetworkDeviceHandler(
      &FakeNetworkDeviceIfc::SetCompleteRxHandler,
      [&](netdev::wire::NetworkDeviceIfcCompleteRxRequest* request) {
        EXPECT_EQ(request->rx.size(), std::size(spaces));
        if (!request->rx.empty()) {
          EXPECT_EQ(request->rx[0].meta.port, netdevice_migration::NetdeviceMigration::kPortId);
          EXPECT_EQ(request->rx[0].meta.flags,
                    static_cast<uint32_t>(fuchsia_hardware_network::wire::RxFlags{}));
          EXPECT_EQ(request->rx[0].meta.frame_type,
                    fuchsia_hardware_network::wire::FrameType::kEthernet);
          EXPECT_EQ(request->rx[0].data.size(), 1u);
          if (!request->rx[0].data.empty()) {
            EXPECT_EQ(request->rx[0].data[0].id, kSpaceId);
            EXPECT_EQ(request->rx[0].data[0].offset, 0u);
            EXPECT_EQ(request->rx[0].data[0].length, std::size(rcvd));
          }
        }
        completed_rx.Signal();
      });

  EthernetIfcClient().Recv(rcvd, sizeof(rcvd), 0);
  ASSERT_OK(completed_rx.Wait(zx::deadline_after(kWaitTimeout)));
  clear_complete_rx.call();
  EXPECT_EQ(FakeNetworkDevice().complete_rx_calls(), 1u);

  RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
    helper.WithVmoStore<void>([&rcvd](auto& vmo_store) {
      auto* vmo = vmo_store.GetVmo(kVmoId);
      std::span<uint8_t> data = vmo->data();
      data = data.subspan(0, std::size(rcvd));
      for (size_t i = 0; i < std::size(rcvd); ++i) {
        EXPECT_EQ(data[i], rcvd[i]);
      }
    });
  });
}

TEST_F(NetdeviceMigrationEthernetSetupTest, EthernetIfcRecvNoBuffers) {
  constexpr uint8_t bytes[] = {0, 1, 2, 3, 4, 5, 6, 7};
  // CompleteRx will not be called so do not set a handler.
  EthernetIfcClient().Recv(bytes, sizeof(bytes), 0);
}

struct RecvFailedPreconditionInput {
  const char* name;
  const size_t buf_len;
  const uint8_t vmo_id;
  const uint64_t offset = 0;
};

class RecvFailedPreconditionTest : public NetdeviceMigrationDefaultSetupTest,
                                   public testing::WithParamInterface<RecvFailedPreconditionInput> {
};

TEST_P(RecvFailedPreconditionTest, RemovesDriver) {
  RecvFailedPreconditionInput input = GetParam();
  constexpr uint32_t kSpaceId = 42;
  ASSERT_NO_FATAL_FAILURE(NetdevImplPrepareVmo(kVmoId));
  ASSERT_NO_FATAL_FAILURE(NetdevImplStart(ZX_OK));
  netdev::wire::RxSpaceBuffer spaces[] = {
      {
          .id = kSpaceId,
          .region = {
              .vmo = input.vmo_id,
              .offset = input.offset,
              .length = kMaxBufferSize,
          },
      },
  };
  ASSERT_NO_FATAL_FAILURE(QueueRxSpace(spaces, std::size(spaces)));
  uint8_t bytes[input.buf_len];
  AssertDriverIsRunning();
  // CompleteRx will not be called so do not set a handler.
  EthernetIfcClient().Recv(bytes, input.buf_len, 0);
  WaitUntilDriverIsNotRunning();
}

INSTANTIATE_TEST_SUITE_P(
    NetdeviceMigration, RecvFailedPreconditionTest,
    testing::Values(
        RecvFailedPreconditionInput{
            .name = "BufferTooBig",
            .buf_len = 2 * kMaxBufferSize,
            .vmo_id = kVmoId,
        },
        RecvFailedPreconditionInput{
            .name = "UnknownVmoId",
            .buf_len = ETH_FRAME_MAX_SIZE,
            .vmo_id = 24,
        },
        RecvFailedPreconditionInput{
            .name = "OffsetOutOfRange",
            .buf_len = ETH_FRAME_MAX_SIZE,
            .vmo_id = kVmoId,
            .offset = kVmoSize + 10,
        },
        RecvFailedPreconditionInput{
            .name = "LengthOutOfRange",
            .buf_len = ETH_FRAME_MAX_SIZE,
            .vmo_id = kVmoId,
            .offset = kVmoSize - 10,
        },
        RecvFailedPreconditionInput{
            .name = "IntegerOverflow",
            .buf_len = ETH_FRAME_MAX_SIZE,
            .vmo_id = kVmoId,
            .offset = UINT64_MAX - 10,
        }),
    [](const testing::TestParamInfo<RecvFailedPreconditionTest::ParamType>& info) {
      RecvFailedPreconditionInput input = info.param;
      return input.name;
    });

TEST_F(NetdeviceMigrationDefaultSetupTest, NetworkDeviceImplQueueTx) {
  ASSERT_NO_FATAL_FAILURE(QueueTx(false));
}

TEST_F(NetdeviceMigrationEthernetDmaSetupTest, NetworkDeviceImplQueueTxDma) {
  ASSERT_NO_FATAL_FAILURE(QueueTx(true));
}

struct FillTxQueueInput {
  const char* name;
  uint32_t buffer_count;
  uint32_t tx_queue_calls;
};

struct OutOfLineCallbacks {
  const char* name;
  bool enabled;
};

class FillTxQueueTest
    : public NetdeviceMigrationDefaultSetupTest,
      public testing::WithParamInterface<std::tuple<FillTxQueueInput, OutOfLineCallbacks>> {};

TEST_P(FillTxQueueTest, Succeeds) {
  FillTxQueueInput input = std::get<0>(GetParam());
  OutOfLineCallbacks ool = std::get<1>(GetParam());
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(kVmoSize, 0, &vmo));
  ASSERT_NO_FATAL_FAILURE(NetdevImplPrepareVmo(kVmoId, std::move(vmo)));
  const uint8_t* vmo_start = nullptr;
  RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
    vmo_start = helper.WithVmoStore<uint8_t*>(
        [](netdevice_migration::NetdeviceMigrationVmoStore& vmo_store) {
          auto* vmo = vmo_store.GetVmo(kVmoId);
          return vmo->data().data();
        });
  });

  // This should be guarded by expectations_mutex. Unfortunately thread annotations don't work on
  // local variables.
  // Use a multiset to track expected TX IDs, this allows the wrap around of IDs (the multi part) as
  // well as prevents a reliance on the ordering of the CompleteTx calls (the set part, as opposed
  // to a queue for example).
  std::unordered_multiset<uint32_t> expected_tx_ids;
  std::mutex expectations_mutex;

  // Ensure that the test only continues after the expected number of CompleteTx calls.
  BoundedCountdown all_transmissions_completed(static_cast<size_t>(input.tx_queue_calls) *
                                               input.buffer_count);
  fit::deferred_callback clear_complete_tx =
      ScopedNetworkDeviceHandler(&FakeNetworkDeviceIfc::SetCompleteTxHandler,
                                 [&](netdev::wire::NetworkDeviceIfcCompleteTxRequest* request) {
                                   EXPECT_EQ(request->tx.size(), 1u);
                                   if (!request->tx.empty()) {
                                     EXPECT_OK(request->tx[0].status);
                                     std::scoped_lock lock(expectations_mutex);
                                     auto expected_id = expected_tx_ids.find(request->tx[0].id);
                                     EXPECT_NE(expected_id, expected_tx_ids.end());
                                     if (expected_id != expected_tx_ids.end()) {
                                       expected_tx_ids.erase(expected_id);
                                     }
                                   }
                                   all_transmissions_completed.CountDown();
                                 });

  ASSERT_NO_FATAL_FAILURE(NetdevImplStart(ZX_OK));
  for (uint32_t call = 0; call < input.tx_queue_calls; ++call) {
    netdev::wire::TxBuffer buffers[input.buffer_count];
    netdev::wire::BufferRegion region = {.vmo = kVmoId, .length = ETH_MTU_SIZE};
    for (uint32_t buf_id = 0; buf_id < input.buffer_count; ++buf_id) {
      netdev::wire::TxBuffer buf = {
          .id = ((input.buffer_count * call) + buf_id) % kFifoDepth,
          .data = fidl::VectorView<netdev::wire::BufferRegion>::FromExternal(&region, 1)};
      buffers[buf_id] = buf;
      std::scoped_lock lock(expectations_mutex);
      expected_tx_ids.insert(buf.id);
    }
    struct CallbackRecord {
      ethernet_netbuf_t* netbuf;
      ethernet_impl_queue_tx_callback cb;
      void* cookie;
    };
    std::vector<CallbackRecord> callbacks;
    BoundedCountdown all_transmissions_queued(input.buffer_count);
    fit::deferred_callback clear_queue_tx_handler = ScopedEthernetHandler(
        &FakeEthernetImpl::SetQueueTxHandler,
        [&](uint32_t options, ethernet_netbuf_t* netbuf, ethernet_impl_queue_tx_callback callback,
            void* cookie) {
          if (!CheckTxNetbuf(options, netbuf, vmo_start, ETH_MTU_SIZE, false, callback)) {
            return;
          }
          if (ool.enabled) {
            callbacks.push_back({.netbuf = netbuf, .cb = callback, .cookie = cookie});
          } else {
            callback(cookie, ZX_OK, netbuf);
          }
          all_transmissions_queued.CountDown();
        });
    fdf::Arena arena(0u);
    ASSERT_OK(NetDeviceClient()
                  .buffer(arena)
                  ->QueueTx(fidl::VectorView<netdev::wire::TxBuffer>::FromExternal(
                      buffers, input.buffer_count))
                  .status());
    ASSERT_OK(all_transmissions_queued.Wait(zx::deadline_after(kWaitTimeout)));
    clear_queue_tx_handler.call();
    if (ool.enabled) {
      for (CallbackRecord& callback : callbacks) {
        callback.cb(callback.cookie, ZX_OK, callback.netbuf);
      }
    }
  }
  ASSERT_OK(all_transmissions_completed.Wait(zx::deadline_after(kWaitTimeout)));
  clear_complete_tx.call();
  EXPECT_EQ(FakeNetworkDevice().complete_tx_calls(),
            static_cast<size_t>(input.tx_queue_calls) * input.buffer_count);
  RunWithFakeEthernet([&](FakeEthernetImpl& fake_ethernet) {
    EXPECT_EQ(fake_ethernet.queue_tx_calls(),
              static_cast<size_t>(input.tx_queue_calls) * input.buffer_count);
  });
  std::scoped_lock lock(expectations_mutex);
  EXPECT_TRUE(expected_tx_ids.empty());
}

INSTANTIATE_TEST_SUITE_P(NetdeviceMigration, FillTxQueueTest,
                         testing::Combine(testing::Values(
                                              FillTxQueueInput{
                                                  .name = "FillQueueInOneCall",
                                                  .buffer_count = kFifoDepth,
                                                  .tx_queue_calls = 1,
                                              },
                                              FillTxQueueInput{
                                                  .name = "FillQueueAcrossTwoCalls",
                                                  .buffer_count = (3 * kFifoDepth) / 4,
                                                  .tx_queue_calls = 2,
                                              }),
                                          testing::Values(
                                              OutOfLineCallbacks{
                                                  .name = "OutOfLineCallbacks",
                                                  .enabled = true,
                                              },
                                              OutOfLineCallbacks{
                                                  .name = "InLineCallbacks",
                                                  .enabled = false,
                                              })),
                         [](const testing::TestParamInfo<FillTxQueueTest::ParamType>& info) {
                           FillTxQueueInput input = std::get<0>(info.param);
                           OutOfLineCallbacks callbacks = std::get<1>(info.param);
                           return fxl::StringPrintf("%s_%s", input.name, callbacks.name);
                         });

TEST_F(NetdeviceMigrationDefaultSetupTest, NetworkDeviceImplQueueTxNotStarted) {
  ASSERT_NO_FATAL_FAILURE(NetdevImplPrepareVmo(kVmoId));
  constexpr uint32_t kBufId = 42;
  netdev::wire::TxBuffer buf = {.id = kBufId};
  libsync::Completion completed_tx;
  fit::deferred_callback clear_complete_tx =
      ScopedNetworkDeviceHandler(&FakeNetworkDeviceIfc::SetCompleteTxHandler,
                                 [&](netdev::wire::NetworkDeviceIfcCompleteTxRequest* request) {
                                   EXPECT_EQ(request->tx.size(), 1u);
                                   if (!request->tx.empty()) {
                                     EXPECT_EQ(request->tx[0].id, kBufId);
                                     EXPECT_STATUS(request->tx[0].status, ZX_ERR_UNAVAILABLE);
                                   }
                                   completed_tx.Signal();
                                 });
  fdf::Arena arena(0u);
  ASSERT_OK(NetDeviceClient()
                .buffer(arena)
                ->QueueTx(fidl::VectorView<netdev::wire::TxBuffer>::FromExternal(&buf, 1))
                .status());
  ASSERT_OK(completed_tx.Wait(zx::deadline_after(kWaitTimeout)));
  clear_complete_tx.call();
  EXPECT_EQ(FakeNetworkDevice().complete_tx_calls(), 1u);
}

struct QueueTxFailedPreconditionInput {
  const char* name;
  size_t bufs;
  size_t parts;
  size_t buf_len;
  uint8_t vmo_id;
  uint64_t offset = 0;
};

class QueueTxFailedPreconditionTest
    : public NetdeviceMigrationDefaultSetupTest,
      public testing::WithParamInterface<QueueTxFailedPreconditionInput> {};

TEST_P(QueueTxFailedPreconditionTest, RemovesDriver) {
  QueueTxFailedPreconditionInput param = GetParam();
  ASSERT_NO_FATAL_FAILURE(NetdevImplPrepareVmo(kVmoId));
  ASSERT_NO_FATAL_FAILURE(NetdevImplStart(ZX_OK));
  AssertDriverIsRunning();
  std::vector<netdev::wire::BufferRegion> regions;
  for (size_t i = 0; i < param.parts; ++i) {
    regions.push_back({.vmo = param.vmo_id, .offset = param.offset, .length = param.buf_len});
  }
  constexpr uint32_t kBufId = 42;
  std::vector<netdev::wire::TxBuffer> buffers;
  for (size_t i = 0; i < param.bufs; ++i) {
    buffers.push_back({
        .id = kBufId,
        .data = fidl::VectorView<netdev::wire::BufferRegion>::FromExternal(regions),
    });
  }
  fdf::Arena arena(0u);
  EXPECT_TRUE(NetDeviceClient()
                  .buffer(arena)
                  ->QueueTx(fidl::VectorView<netdev::wire::TxBuffer>::FromExternal(buffers))
                  .ok());
  WaitUntilDriverIsNotRunning();
}

INSTANTIATE_TEST_SUITE_P(
    NetdeviceMigration, QueueTxFailedPreconditionTest,
    testing::Values(
        QueueTxFailedPreconditionInput{
            .name = "TooManyBuffers",
            .bufs = kFifoDepth + 1,
            .parts = 1,
            .buf_len = ETH_FRAME_MAX_SIZE,
            .vmo_id = kVmoId,
        },
        QueueTxFailedPreconditionInput{.name = "MoreThanOneBufferPart",
                                       .bufs = 1,
                                       .parts = 2,
                                       .buf_len = ETH_FRAME_MAX_SIZE,
                                       .vmo_id = kVmoId},
        QueueTxFailedPreconditionInput{.name = "BufferTooLong",
                                       .bufs = 1,
                                       .parts = 1,
                                       .buf_len = 2 * kMaxBufferSize,
                                       .vmo_id = kVmoId},
        QueueTxFailedPreconditionInput{.name = "UnknownVmoId",
                                       .bufs = 1,
                                       .parts = 1,
                                       .buf_len = ETH_FRAME_MAX_SIZE,
                                       .vmo_id = 42},
        QueueTxFailedPreconditionInput{.name = "OffsetOutOfRange",
                                       .bufs = 1,
                                       .parts = 1,
                                       .buf_len = ETH_FRAME_MAX_SIZE,
                                       .vmo_id = kVmoId,
                                       .offset = kVmoSize + 10},
        QueueTxFailedPreconditionInput{.name = "LengthOutOfRange",
                                       .bufs = 1,
                                       .parts = 1,
                                       .buf_len = ETH_FRAME_MAX_SIZE,
                                       .vmo_id = kVmoId,
                                       .offset = kVmoSize - 10},
        QueueTxFailedPreconditionInput{.name = "IntegerOverflow",
                                       .bufs = 1,
                                       .parts = 1,
                                       .buf_len = ETH_FRAME_MAX_SIZE,
                                       .vmo_id = kVmoId,
                                       .offset = UINT64_MAX - 10}),
    [](const testing::TestParamInfo<QueueTxFailedPreconditionTest::ParamType>& info) {
      QueueTxFailedPreconditionInput input = info.param;
      return input.name;
    });

TEST_F(NetdeviceMigrationDefaultSetupTest, MacAddrGetAddress) {
  fdf::Arena arena(0u);
  fdf::WireUnownedResult result = CreateMacAddrClient().buffer(arena)->GetAddress();
  ASSERT_OK(result.status());
  uint8_t expected[] = {0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF};
  for (size_t i = 0; i < ETH_MAC_SIZE; ++i) {
    EXPECT_EQ(result->mac.octets[i], expected[i]);
  }
}

TEST_F(NetdeviceMigrationDefaultSetupTest, MacAddrGetFeatures) {
  fdf::Arena arena(0u);
  fdf::WireUnownedResult result = CreateMacAddrClient().buffer(arena)->GetFeatures();
  ASSERT_OK(result.status());
  EXPECT_EQ(result->features.multicast_filter_count(),
            netdevice_migration::NetdeviceMigration::kMulticastFilterMax);
  EXPECT_EQ(result->features.supported_modes(),
            netdevice_migration::NetdeviceMigration::kSupportedMacFilteringModes);
}

TEST_F(NetdeviceMigrationDefaultSetupTest, TooManyMulticastMacFilters) {
  fdf::Arena arena(0u);
  fidl::VectorView<fuchsia_net::wire::MacAddress> mcast_macs(
      arena, netdevice_migration::NetdeviceMigration::kMulticastFilterMax + 1);
  // This should fail at the FIDL level, it should reject a vector that's too big.
  ASSERT_FALSE(
      CreateMacAddrClient()
          .buffer(arena)
          ->SetMode(fuchsia_hardware_network::wire::MacFilterMode::kMulticastFilter, mcast_macs)
          .ok());
}

TEST_F(NetdeviceMigrationDefaultSetupTest, InvalidMacMode) {
  fdf::Arena arena(0u);
  fidl::VectorView<fuchsia_net::wire::MacAddress> mcast_macs;
  fuchsia_hardware_network::wire::MacFilterMode invalid_mode =
      static_cast<fuchsia_hardware_network::wire::MacFilterMode>(
          static_cast<uint32_t>(fuchsia_hardware_network::wire::MacFilterMode::kMulticastFilter) |
          static_cast<uint32_t>(
              fuchsia_hardware_network::wire::MacFilterMode::kMulticastPromiscuous) |
          static_cast<uint32_t>(fuchsia_hardware_network::wire::MacFilterMode::kPromiscuous));

  AssertDriverIsRunning();
  ASSERT_OK(CreateMacAddrClient().buffer(arena)->SetMode(invalid_mode, mcast_macs).status());
  WaitUntilDriverIsNotRunning();
}

TEST_F(NetdeviceMigrationDefaultSetupTest, MacAddrSetMode) {
  fit::deferred_callback clear_handler =
      ScopedEthernetHandler(&FakeEthernetImpl::SetSetParamHandler,
                            [](uint32_t, int32_t, const uint8_t*, size_t) { return ZX_OK; });
  fdf::Arena arena(0u);
  constexpr size_t kFilterCount = netdevice_migration::NetdeviceMigration::kMulticastFilterMax;
  fidl::VectorView<fuchsia_net::wire::MacAddress> mac_filter(arena, kFilterCount);
  std::vector<uint8_t> expected_macs;
  expected_macs.reserve(kFilterCount * ETH_MAC_SIZE);
  for (size_t i = 0; i < mac_filter.size(); ++i) {
    // Fill up each mac address with {i, i + 1, i + 2, ...} to have some distinct test data.
    std::iota(std::begin(mac_filter[i].octets), std::end(mac_filter[i].octets), i);
    expected_macs.insert(expected_macs.end(), mac_filter[i].octets.begin(),
                         mac_filter[i].octets.end());
  }
  using fuchsia_hardware_network::wire::MacFilterMode;
  fdf::WireSyncClient<netdev::MacAddr> mac_addr_client = CreateMacAddrClient();

  auto take_calls = [&] {
    std::vector<SetParamCall> calls;
    RunWithFakeEthernet(
        [&](FakeEthernetImpl& fake_ethernet) { calls = fake_ethernet.TakeSetParamCalls(); });
    return std::multiset<SetParamCall>(std::make_move_iterator(calls.begin()),
                                       std::make_move_iterator(calls.end()));
  };

  ASSERT_OK(
      mac_addr_client.buffer(arena)->SetMode(MacFilterMode::kMulticastFilter, mac_filter).status());
  EXPECT_EQ(take_calls(), (std::multiset<SetParamCall>{
                              {.param = ETHERNET_SETPARAM_MULTICAST_PROMISC, .value = 0},
                              {.param = ETHERNET_SETPARAM_PROMISC, .value = 0},
                              {.param = ETHERNET_SETPARAM_MULTICAST_FILTER,
                               .value = static_cast<int32_t>(kFilterCount),
                               .data = expected_macs},
                          }));

  ASSERT_OK(
      mac_addr_client.buffer(arena)->SetMode(MacFilterMode::kMulticastPromiscuous, {}).status());
  EXPECT_EQ(take_calls(), (std::multiset<SetParamCall>{
                              {.param = ETHERNET_SETPARAM_PROMISC, .value = 0},
                              {.param = ETHERNET_SETPARAM_MULTICAST_PROMISC, .value = 1},
                          }));

  ASSERT_OK(mac_addr_client.buffer(arena)->SetMode(MacFilterMode::kPromiscuous, {}).status());
  EXPECT_EQ(take_calls(), (std::multiset<SetParamCall>{
                              {.param = ETHERNET_SETPARAM_PROMISC, .value = 1},
                          }));
}

TEST_F(NetdeviceMigrationDefaultSetupTest, GetMac) {
  fdf::Arena arena(0u);
  fdf::WireUnownedResult result = PortClient().buffer(arena)->GetMac();
  ASSERT_OK(result.status());
  RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
    fdf::WireUnownedResult mac = fdf::WireCall(result->mac_ifc).buffer(arena)->GetAddress();
    ASSERT_OK(mac.status());
    for (size_t i = 0; i < ETH_MAC_SIZE; ++i) {
      EXPECT_EQ(mac->mac.octets[i], helper.Mac()[i]);
    }
  });
}

TEST_F(NetdeviceMigrationDefaultSetupTest, ReturnsRxBuffersOnStop) {
  constexpr uint32_t kBufId = 27;
  netdev::wire::RxSpaceBuffer spaces[] = {
      {
          .id = kBufId,
          .region = {
              .offset = 42,
              .length = ETH_MTU_SIZE,
          },
      },
  };
  ASSERT_NO_FATAL_FAILURE(NetdevImplStart(ZX_OK));
  RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
    helper.WithRxSpaces<void>([](auto& rx_spaces) { EXPECT_TRUE(rx_spaces.empty()); });
  });
  ASSERT_NO_FATAL_FAILURE(QueueRxSpace(spaces, std::size(spaces)));
  RunWithFakeEthernet(
      [](FakeEthernetImpl& fake_ethernet) { EXPECT_EQ(fake_ethernet.stop_calls(), 0u); });
  libsync::Completion completed_rx;
  fit::deferred_callback clear_complete_rx =
      ScopedNetworkDeviceHandler(&FakeNetworkDeviceIfc::SetCompleteRxHandler,
                                 [&](netdev::wire::NetworkDeviceIfcCompleteRxRequest* request) {
                                   EXPECT_EQ(request->rx.size(), 1u);
                                   if (!request->rx.empty()) {
                                     const netdev::wire::RxBuffer& buffer = request->rx[0];
                                     EXPECT_EQ(buffer.data.size(), 1u);
                                     if (!buffer.data.empty()) {
                                       const netdev::wire::RxBufferPart& part = buffer.data[0];
                                       EXPECT_EQ(part.id, kBufId);
                                     }
                                   }
                                   completed_rx.Signal();
                                 });
  fdf::Arena arena(0u);
  ASSERT_OK(NetDeviceClient().buffer(arena)->Stop().status());
  ASSERT_OK(completed_rx.Wait(zx::deadline_after(kWaitTimeout)));
  clear_complete_rx.call();
  EXPECT_EQ(FakeNetworkDevice().complete_rx_calls(), 1u);
  RunWithFakeEthernet(
      [](FakeEthernetImpl& fake_ethernet) { EXPECT_EQ(fake_ethernet.stop_calls(), 1u); });
}

TEST_F(NetdeviceMigrationDefaultSetupTest, ReturnsTxBuffersOnStop) {
  ASSERT_NO_FATAL_FAILURE(NetdevImplPrepareVmo(kVmoId));
  ASSERT_NO_FATAL_FAILURE(NetdevImplStart(ZX_OK));
  auto count_netbuf_pool = [&] {
    size_t count = 0;
    RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
      helper.WithNetbufPool<void>([&](netdevice_migration::NetbufPool& netbuf_pool) {
        std::vector<netdevice_migration::Netbuf> popped;
        while (std::optional op = netbuf_pool.pop()) {
          popped.push_back(std::move(*op));
        }
        count = popped.size();
        for (netdevice_migration::Netbuf& op : popped) {
          netbuf_pool.push(std::move(op));
        }
      });
    });
    return count;
  };
  const size_t initial_pool_count = count_netbuf_pool();
  ASSERT_GT(initial_pool_count, 0u);

  constexpr uint32_t kBufId = 42;
  netdev::wire::BufferRegion region = {.vmo = kVmoId, .length = ETH_MTU_SIZE};
  netdev::wire::TxBuffer buf = {
      .id = kBufId,
      .data = fidl::VectorView<netdev::wire::BufferRegion>::FromExternal(&region, 1),
  };

  fit::callback<void()> complete_tx_callback;
  fit::deferred_callback clear_queue_tx_handler = ScopedEthernetHandler(
      &FakeEthernetImpl::SetQueueTxHandler,
      [&complete_tx_callback](uint32_t options, ethernet_netbuf_t* netbuf,
                              ethernet_impl_queue_tx_callback callback, void* cookie) {
        if (netbuf == nullptr || callback == nullptr) {
          ADD_FAILURE() << "EthernetImplQueueTx called with null netbuf or callback";
          return;
        }
        complete_tx_callback = [callback, cookie, netbuf] {
          callback(cookie, ZX_ERR_CANCELED, netbuf);
        };
      });
  fdf::Arena arena(0u);
  ASSERT_OK(NetDeviceClient()
                .buffer(arena)
                ->QueueTx(fidl::VectorView<netdev::wire::TxBuffer>::FromExternal(&buf, 1))
                .status());

  RunWithFakeEthernet(
      [](FakeEthernetImpl& fake_ethernet) { EXPECT_EQ(fake_ethernet.stop_calls(), 0u); });
  libsync::Completion completed_tx;
  fit::deferred_callback clear_complete_tx =
      ScopedNetworkDeviceHandler(&FakeNetworkDeviceIfc::SetCompleteTxHandler,
                                 [&](netdev::wire::NetworkDeviceIfcCompleteTxRequest* request) {
                                   EXPECT_EQ(request->tx.size(), 1u);
                                   if (!request->tx.empty()) {
                                     const netdev::wire::TxResult& result = request->tx[0];
                                     EXPECT_EQ(result.id, kBufId);
                                     EXPECT_STATUS(result.status, ZX_ERR_CANCELED);
                                   }
                                   completed_tx.Signal();
                                 });
  ASSERT_OK(NetDeviceClient().buffer(arena)->Stop().status());
  ASSERT_OK(completed_tx.Wait(zx::deadline_after(kWaitTimeout)));
  clear_complete_tx.call();
  EXPECT_EQ(FakeNetworkDevice().complete_tx_calls(), 1u);
  clear_queue_tx_handler.call();
  RunWithFakeEthernet([](FakeEthernetImpl& fake_ethernet) {
    EXPECT_EQ(fake_ethernet.queue_tx_calls(), 1u);
    EXPECT_EQ(fake_ethernet.stop_calls(), 1u);
  });
  EXPECT_EQ(count_netbuf_pool(), initial_pool_count - 1);
  // Ensure the fake binding has re-armed its channel wait after the Stop CompleteTx.
  ASSERT_OK(FakeNetworkDevice().SyncDispatcher(zx::deadline_after(kWaitTimeout)));
  ASSERT_TRUE(complete_tx_callback);
  complete_tx_callback();
  EXPECT_EQ(count_netbuf_pool(), initial_pool_count);
  ASSERT_OK(FakeNetworkDevice().SyncDispatcher(zx::deadline_after(kWaitTimeout)));
  EXPECT_EQ(FakeNetworkDevice().complete_tx_calls(), 1u);
}

}  // namespace
