// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fuchsia/hardware/ethernet/c/banjo.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <cstddef>
#include <cstdint>
#include <vector>

#include <gtest/gtest.h>

#include "src/connectivity/ethernet/drivers/usb-cdc-ecm/usb-cdc-ecm-test-fixture.h"
#include "src/connectivity/ethernet/drivers/usb-cdc-ecm/usb-cdc-ecm.h"
#include "src/lib/testing/predicates/status.h"

namespace {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

using usb_cdc_ecm_testing::CompletionSpec;
using usb_cdc_ecm_testing::FlushDriverAndEnv;
using usb_cdc_ecm_testing::kTestIntEpAddr;
using usb_cdc_ecm_testing::kTestRxEpAddr;
using usb_cdc_ecm_testing::kTestTxEpAddr;
using usb_cdc_ecm_testing::QueueTestTxFrame;
using usb_cdc_ecm_testing::RecordedEthernetIfcState;
using usb_cdc_ecm_testing::RecordingEthernetIfc;
using usb_cdc_ecm_testing::RunUntilEvent;
using usb_cdc_ecm_testing::StartNoOpEthernet;
using usb_cdc_ecm_testing::TestTxFrame;
using usb_cdc_ecm_testing::UsbCdcEcmDriverTest;
using usb_cdc_ecm_testing::UsbCdcEcmTestEnvironment;

constexpr size_t kRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;

// Ensure driver logs are routed to the test component's LogSink at <= WARN so
// log_settings.max_severity = "INFO" cannot pass vacuously.
void AssertLoggerRouted(usb_cdc_ecm::UsbCdcEcm* driver) {
  ASSERT_NE(driver, nullptr);
  ASSERT_TRUE(driver->has_logger());
  ASSERT_FALSE(driver->logger().IsNoOp());
  ASSERT_LE(driver->logger().GetSeverity(), fdf::WARN);
  ASSERT_TRUE(fdf::Logger::HasGlobalInstance());
  ASSERT_EQ(fdf::Logger::GlobalInstance(), &driver->logger());
}

// This test package runs with log_settings.max_severity = "INFO", so any WARN
// or ERROR log emitted on expected disconnect paths fails the test.
class UsbCdcEcmUnplugLogTest : public UsbCdcEcmDriverTest {
 protected:
  void SetUp() override {
    ASSERT_NO_FATAL_FAILURE(UsbCdcEcmDriverTest::SetUp());
    ASSERT_NO_FATAL_FAILURE(AssertLoggerRouted(driver_test().driver()));
  }

  void ExpectTxCompletionAbortsPending(size_t netbuf_size, TestTxFrame* frame1, TestTxFrame* frame2,
                                       zx_status_t completion_status, size_t expected_reset_count) {
    static constexpr uint8_t kPayload[16] = {0xaa, 0xbb, 0xcc, 0xdd};
    usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
    QueueTestTxFrame(drv, netbuf_size, frame1, kPayload, sizeof(kPayload));
    QueueTestTxFrame(drv, netbuf_size, frame2, kPayload, sizeof(kPayload));
    ASSERT_TRUE(frame1->status.has_value());
    ASSERT_OK(frame1->status.value());
    ASSERT_FALSE(frame2->status.has_value());
    RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });

    ASSERT_TRUE(CompleteNext(kTestTxEpAddr, completion_status));
    RunUntilEvent(driver_test(), [&] { return frame2->status.has_value(); });
    ASSERT_TRUE(frame2->status.has_value());
    EXPECT_STATUS(frame2->status.value(), ZX_ERR_UNAVAILABLE);
    EXPECT_EQ(ResetEndpointCount(kTestTxEpAddr), expected_reset_count);
    EXPECT_EQ(QueuedCount(kTestTxEpAddr), 0u);
  }

  void VerifyStopCancelAllQuiet(zx_status_t err) {
    usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
    ethernet_info_t info = {};
    TestTxFrame tx_frame;
    auto stop_ifc = fit::defer([drv] { drv->EthernetImplStop(); });
    ASSERT_NO_FATAL_FAILURE(StartNoOpEthernet(drv, &info));

    ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
    RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kRxPoolSize; });
    static constexpr uint8_t kPayload[8] = {1, 2, 3, 4, 5, 6, 7, 8};
    QueueTestTxFrame(drv, info.netbuf_size, &tx_frame, kPayload, sizeof(kPayload));
    ASSERT_TRUE(tx_frame.status.has_value());
    ASSERT_OK(tx_frame.status.value());
    RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });

    stop_ifc.call();
    driver_test().RunInEnvironmentTypeContext([err](UsbCdcEcmTestEnvironment& env) {
      for (uint8_t ep : {kTestIntEpAddr, kTestRxEpAddr, kTestTxEpAddr}) {
        env.usb_fidl_server().Endpoint(ep).SetCancelAllStatus(err);
      }
    });

    ASSERT_OK(StopDriver().status_value());
    for (uint8_t ep : {kTestIntEpAddr, kTestRxEpAddr, kTestTxEpAddr}) {
      EXPECT_EQ(CancelAllCount(ep), 1u);
      EXPECT_EQ(QueuedCount(ep), 0u);
    }
  }

  void VerifyInterruptAndTxDisconnectQuiet(zx_status_t err) {
    usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
    ethernet_info_t info = {};
    TestTxFrame frame1;
    TestTxFrame frame2;
    auto stop_ifc = fit::defer([drv] { drv->EthernetImplStop(); });
    ASSERT_NO_FATAL_FAILURE(StartNoOpEthernet(drv, &info));

    ASSERT_TRUE(CompleteNext(kTestIntEpAddr, err));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(ResetEndpointCount(kTestIntEpAddr), 0u);
    EXPECT_EQ(QueuedCount(kTestIntEpAddr), 0u);

    ASSERT_NO_FATAL_FAILURE(
        ExpectTxCompletionAbortsPending(info.netbuf_size, &frame1, &frame2, err, 0));
  }

  void VerifyResetEndpointQuiet(zx_status_t reset_err, zx_status_t trigger_err) {
    usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
    ethernet_info_t info = {};
    TestTxFrame frame1;
    TestTxFrame frame2;
    auto stop_ifc = fit::defer([drv] { drv->EthernetImplStop(); });
    ASSERT_NO_FATAL_FAILURE(StartNoOpEthernet(drv, &info));

    ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
    RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kRxPoolSize; });

    SetResetEndpointStatus(reset_err);

    ASSERT_TRUE(CompleteNext(kTestIntEpAddr, trigger_err));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(ResetEndpointCount(kTestIntEpAddr), 1u);
    EXPECT_EQ(QueuedCount(kTestIntEpAddr), 0u);

    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, trigger_err));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 1u);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize - 1);

    ASSERT_NO_FATAL_FAILURE(
        ExpectTxCompletionAbortsPending(info.netbuf_size, &frame1, &frame2, trigger_err, 1));
  }
};

TEST_F(UsbCdcEcmUnplugLogTest, SetPacketFilterQuietOnNotPresentAndPreservesFilter) {
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  const uint16_t initial_filter = drv->rx_packet_filter_for_testing();
  ASSERT_EQ(uint32_t{initial_filter} & fdescriptor::kCdcPacketTypePromiscuous, 0u);

  SetControlOutStatus(ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(drv->rx_packet_filter_for_testing(), initial_filter);

  SetControlOutStatus(ZX_OK);
  EXPECT_OK(drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0));
  const uint16_t promisc_filter =
      static_cast<uint16_t>(uint32_t{initial_filter} | fdescriptor::kCdcPacketTypePromiscuous);
  EXPECT_EQ(drv->rx_packet_filter_for_testing(), promisc_filter);
  EXPECT_EQ(LastPacketFilter(), promisc_filter);

  SetControlOutStatus(ZX_ERR_IO_NOT_PRESENT);
  EXPECT_STATUS(drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 0, nullptr, 0),
                ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(drv->rx_packet_filter_for_testing(), promisc_filter);
}

TEST_F(UsbCdcEcmUnplugLogTest, ReadCompleteQuietOnDisconnectStatuses) {
  static_assert(kRxPoolSize >= 2);
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  RecordedEthernetIfcState ifc_state;
  ethernet_ifc_protocol_t ifc = RecordingEthernetIfc(&ifc_state);
  auto stop_ifc = fit::defer([drv] { drv->EthernetImplStop(); });
  ASSERT_OK(drv->EthernetImplStart(&ifc));

  for (zx_status_t err : {ZX_ERR_IO_NOT_PRESENT, ZX_ERR_PEER_CLOSED, ZX_ERR_CANCELED}) {
    SCOPED_TRACE(zx_status_get_string(err));
    ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
    RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kRxPoolSize; });

    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, err));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize - 1);

    ASSERT_TRUE(CompleteBatch(
        kTestRxEpAddr, std::vector<CompletionSpec>(kRxPoolSize - 1, CompletionSpec::Status(err))));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), 0u);
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 0u);
    EXPECT_TRUE(ifc_state.received_frames.empty());
    EXPECT_EQ(ifc_state.status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));
  }
}

TEST_F(UsbCdcEcmUnplugLogTest, StopCancelAllQuietOnNotPresent) {
  VerifyStopCancelAllQuiet(ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UsbCdcEcmUnplugLogTest, StopCancelAllQuietOnPeerClosed) {
  VerifyStopCancelAllQuiet(ZX_ERR_PEER_CLOSED);
}

TEST_F(UsbCdcEcmUnplugLogTest, StopCancelAllQuietOnCanceled) {
  VerifyStopCancelAllQuiet(ZX_ERR_CANCELED);
}

TEST_F(UsbCdcEcmUnplugLogTest, InterruptAndTxDisconnectQuietOnNotPresent) {
  VerifyInterruptAndTxDisconnectQuiet(ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UsbCdcEcmUnplugLogTest, InterruptAndTxDisconnectQuietOnPeerClosed) {
  VerifyInterruptAndTxDisconnectQuiet(ZX_ERR_PEER_CLOSED);
}

TEST_F(UsbCdcEcmUnplugLogTest, InterruptAndTxDisconnectQuietOnCanceled) {
  VerifyInterruptAndTxDisconnectQuiet(ZX_ERR_CANCELED);
}

TEST_F(UsbCdcEcmUnplugLogTest, ResetEndpointQuietOnNotPresentRefused) {
  VerifyResetEndpointQuiet(ZX_ERR_IO_NOT_PRESENT, ZX_ERR_IO_REFUSED);
}

TEST_F(UsbCdcEcmUnplugLogTest, ResetEndpointQuietOnNotPresentInvalid) {
  VerifyResetEndpointQuiet(ZX_ERR_IO_NOT_PRESENT, ZX_ERR_IO_INVALID);
}

TEST_F(UsbCdcEcmUnplugLogTest, ResetEndpointQuietOnPeerClosedRefused) {
  VerifyResetEndpointQuiet(ZX_ERR_PEER_CLOSED, ZX_ERR_IO_REFUSED);
}

TEST_F(UsbCdcEcmUnplugLogTest, ResetEndpointQuietOnPeerClosedInvalid) {
  VerifyResetEndpointQuiet(ZX_ERR_PEER_CLOSED, ZX_ERR_IO_INVALID);
}

TEST_F(UsbCdcEcmUnplugLogTest, ResetEndpointQuietOnCanceledRefused) {
  VerifyResetEndpointQuiet(ZX_ERR_CANCELED, ZX_ERR_IO_REFUSED);
}

TEST_F(UsbCdcEcmUnplugLogTest, ResetEndpointQuietOnCanceledInvalid) {
  VerifyResetEndpointQuiet(ZX_ERR_CANCELED, ZX_ERR_IO_INVALID);
}

}  // namespace
