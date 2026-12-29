// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/default.h>
#include <lib/fidl/cpp/wire/channel.h>
#include <lib/zx/port.h>
#include <lib/zx/time.h>

#include <limits>
#include <optional>

#include <gtest/gtest.h>

#include "ot_radio.h"

namespace {

class OtRadioChannelTest : public ::testing::Test {
 protected:
  void SetUp() override {
    ASSERT_EQ(zx::port::create(0, &dev_.port_), ZX_OK);
    dev_.InitSpinelFramerForTest();
    ASSERT_EQ(setup_loop_.StartThread("ot-radio-test-setup-loop"), ZX_OK);

    auto setup_endpoints = fidl::CreateEndpoints<fuchsia_lowpan_spinel::DeviceSetup>();
    ASSERT_EQ(setup_endpoints.status_value(), ZX_OK);
    setup_binding_.emplace(
        fidl::BindServer(setup_loop_.dispatcher(), std::move(setup_endpoints->server), &dev_));
    setup_client_.Bind(std::move(setup_endpoints->client));
  }

  void TearDown() override {
    device_client_ = {};
    ASSERT_EQ(dev_.LoopForTest().RunUntilIdle(), ZX_OK);
    if (setup_binding_.has_value()) {
      setup_binding_->Unbind();
    }
    setup_loop_.Shutdown();
    dev_.LoopForTest().Shutdown();
  }

  void ConnectChannel() {
    auto device_endpoints = fidl::CreateEndpoints<fuchsia_lowpan_spinel::Device>();
    ASSERT_EQ(device_endpoints.status_value(), ZX_OK);
    auto set_channel_result = setup_client_->SetChannel(std::move(device_endpoints->server));
    ASSERT_EQ(set_channel_result.status(), ZX_OK);
    ASSERT_TRUE(set_channel_result->is_ok());
    device_client_.Bind(std::move(device_endpoints->client));
  }

  void DisconnectChannel() {
    device_client_ = {};
    ASSERT_EQ(dev_.LoopForTest().RunUntilIdle(), ZX_OK);
  }

  ot::OtRadioDevice& dev() { return dev_; }
  fidl::WireSyncClient<fuchsia_lowpan_spinel::Device>& device_client() { return device_client_; }

 private:
  ot::OtRadioDevice dev_{nullptr};
  async::Loop setup_loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  std::optional<fidl::ServerBindingRef<fuchsia_lowpan_spinel::DeviceSetup>> setup_binding_;
  fidl::WireSyncClient<fuchsia_lowpan_spinel::DeviceSetup> setup_client_;
  fidl::WireSyncClient<fuchsia_lowpan_spinel::Device> device_client_;
};

TEST(OtRadioTestCase, ResetRetryWithoutFidlBindingTest) {
  ot::OtRadioDevice dev(nullptr);
  dev.BeginResetRetryTimer();
  ASSERT_TRUE(dev.IsHardResetting());

  // While `inbound_frame_available_` is false and the retry timer has not
  // expired, `ShouldRetryReset()` returns false and keeps the timer active.
  ASSERT_FALSE(dev.ShouldRetryReset());
  ASSERT_TRUE(dev.IsHardResetting());

  // Simulate an inbound frame arriving before any FIDL client has bound
  // `fidl_binding_` via `SetChannel()`. `HandleResetRetry()` must clear the
  // reset retry timer without aborting on an unbound `fidl_binding_`.
  dev.SetInboundFrameAvailableForTest(true);
  dev.HandleResetRetry();
  ASSERT_FALSE(dev.IsHardResetting());
}

TEST_F(OtRadioChannelTest, EmptyFrameRejectedTest) {
  ASSERT_NO_FATAL_FAILURE(ConnectChannel());

  dev().SetPowerStatusForTest(OT_SPINEL_DEVICE_ON);
  dev().SetOutboundAllowanceForTest(ot::kOutboundAllowanceInit);

  // Sending a zero-length frame while powered on with positive outbound
  // allowance must emit OnError(kUnspecified, false) without out-of-bounds
  // reads, queueing an empty TX packet, or consuming outbound allowance.
  fidl::VectorView<uint8_t> empty_frame;
  ASSERT_EQ(device_client()->SendFrame(empty_frame).status(), ZX_OK);
  ASSERT_EQ(dev().LoopForTest().RunUntilIdle(), ZX_OK);
  ASSERT_EQ(dev().GetTxQueueSizeForTest(), 0u);
  ASSERT_EQ(dev().GetOutboundAllowanceForTest(), ot::kOutboundAllowanceInit);

  class EventHandler final : public fidl::WireSyncEventHandler<fuchsia_lowpan_spinel::Device> {
   public:
    void OnReadyForSendFrames(
        fidl::WireEvent<fuchsia_lowpan_spinel::Device::OnReadyForSendFrames>* event) override {
      unexpected_events_++;
    }
    void OnReceiveFrame(
        fidl::WireEvent<fuchsia_lowpan_spinel::Device::OnReceiveFrame>* event) override {
      unexpected_events_++;
    }
    void OnError(fidl::WireEvent<fuchsia_lowpan_spinel::Device::OnError>* event) override {
      on_error_called_ = true;
      error_ = event->error;
      did_close_ = event->did_close;
    }

    size_t unexpected_events_ = 0;
    bool on_error_called_ = false;
    fuchsia_lowpan_spinel::wire::Error error_ = fuchsia_lowpan_spinel::wire::Error::kClosed;
    bool did_close_ = true;
  };

  EventHandler event_handler;
  ASSERT_TRUE(event_handler.HandleOneEvent(device_client().client_end()).ok());
  ASSERT_EQ(event_handler.unexpected_events_, 0u);
  ASSERT_TRUE(event_handler.on_error_called_);
  ASSERT_EQ(event_handler.error_, fuchsia_lowpan_spinel::wire::Error::kUnspecified);
  ASSERT_FALSE(event_handler.did_close_);
}

TEST_F(OtRadioChannelTest, SetChannelResetsInboundAllowanceTest) {
  ASSERT_EQ(dev().GetInboundAllowanceForTest(), 0u);
  ASSERT_FALSE(dev().HasInboundAllowanceForTest());

  dev().SetMaxInboundAllowance();
  ASSERT_EQ(dev().GetInboundAllowanceForTest(), ot::kOutboundAllowanceInit);
  ASSERT_TRUE(dev().HasInboundAllowanceForTest());

  // Initial `SetChannel()` must reset both `inbound_allowance_` and
  // `SpinelFramer`'s inbound allowance status under `spi_rx_lock_`.
  ASSERT_NO_FATAL_FAILURE(ConnectChannel());
  ASSERT_EQ(dev().GetInboundAllowanceForTest(), 0u);
  ASSERT_FALSE(dev().HasInboundAllowanceForTest());

  // Grant allowance, then unbind the client channel and verify a subsequent
  // `SetChannel()` cleanly resets both the allowance and the framer status.
  ASSERT_EQ(device_client()->ReadyToReceiveFrames(std::numeric_limits<uint32_t>::max()).status(),
            ZX_OK);
  ASSERT_EQ(dev().LoopForTest().RunUntilIdle(), ZX_OK);
  ASSERT_EQ(dev().GetInboundAllowanceForTest(), std::numeric_limits<uint32_t>::max());
  ASSERT_TRUE(dev().HasInboundAllowanceForTest());

  ASSERT_NO_FATAL_FAILURE(DisconnectChannel());

  ASSERT_NO_FATAL_FAILURE(ConnectChannel());
  ASSERT_EQ(dev().GetInboundAllowanceForTest(), 0u);
  ASSERT_FALSE(dev().HasInboundAllowanceForTest());
}

TEST_F(OtRadioChannelTest, ReadyToReceiveFramesGrantsAllowanceTest) {
  ASSERT_NO_FATAL_FAILURE(ConnectChannel());

  // A positive allowance request updates both `inbound_allowance_` and
  // `SpinelFramer`'s allowance status and queues a wakeup on `dev().port_`.
  ASSERT_EQ(device_client()->ReadyToReceiveFrames(2).status(), ZX_OK);
  ASSERT_EQ(dev().LoopForTest().RunUntilIdle(), ZX_OK);
  ASSERT_EQ(dev().GetInboundAllowanceForTest(), 2u);
  ASSERT_TRUE(dev().HasInboundAllowanceForTest());

  zx_port_packet_t packet = {};
  ASSERT_EQ(dev().port_.wait(zx::time::infinite_past(), &packet), ZX_OK);
  ASSERT_EQ(packet.key, static_cast<uint64_t>(ot::PORT_KEY_RADIO_IRQ));
}

TEST_F(OtRadioChannelTest, ZeroInboundAllowanceIgnoredTest) {
  ASSERT_NO_FATAL_FAILURE(ConnectChannel());

  // A zero allowance request when allowance is 0 must be ignored without
  // queuing a wakeup on `dev().port_`.
  ASSERT_EQ(device_client()->ReadyToReceiveFrames(0).status(), ZX_OK);
  ASSERT_EQ(dev().LoopForTest().RunUntilIdle(), ZX_OK);
  ASSERT_EQ(dev().GetInboundAllowanceForTest(), 0u);
  ASSERT_FALSE(dev().HasInboundAllowanceForTest());

  zx_port_packet_t packet = {};
  ASSERT_EQ(dev().port_.wait(zx::time::infinite_past(), &packet), ZX_ERR_TIMED_OUT);

  // Grant positive allowance and drain the resulting wakeup packet.
  ASSERT_EQ(device_client()->ReadyToReceiveFrames(2).status(), ZX_OK);
  ASSERT_EQ(dev().LoopForTest().RunUntilIdle(), ZX_OK);
  ASSERT_EQ(dev().port_.wait(zx::time::infinite_past(), &packet), ZX_OK);

  // A zero allowance request while allowance is already positive must also be
  // ignored without queuing a spurious wakeup on `dev().port_`.
  ASSERT_EQ(device_client()->ReadyToReceiveFrames(0).status(), ZX_OK);
  ASSERT_EQ(dev().LoopForTest().RunUntilIdle(), ZX_OK);
  ASSERT_EQ(dev().GetInboundAllowanceForTest(), 2u);
  ASSERT_TRUE(dev().HasInboundAllowanceForTest());
  ASSERT_EQ(dev().port_.wait(zx::time::infinite_past(), &packet), ZX_ERR_TIMED_OUT);
}

TEST_F(OtRadioChannelTest, InboundAllowanceSaturatesTest) {
  ASSERT_NO_FATAL_FAILURE(ConnectChannel());

  ASSERT_EQ(device_client()->ReadyToReceiveFrames(2).status(), ZX_OK);
  ASSERT_EQ(dev().LoopForTest().RunUntilIdle(), ZX_OK);
  ASSERT_EQ(dev().GetInboundAllowanceForTest(), 2u);

  // Adding beyond `UINT32_MAX` must saturate instead of wrapping around to 0.
  ASSERT_EQ(device_client()->ReadyToReceiveFrames(std::numeric_limits<uint32_t>::max()).status(),
            ZX_OK);
  ASSERT_EQ(dev().LoopForTest().RunUntilIdle(), ZX_OK);
  ASSERT_EQ(dev().GetInboundAllowanceForTest(), std::numeric_limits<uint32_t>::max());
  ASSERT_TRUE(dev().HasInboundAllowanceForTest());
}

}  // namespace
