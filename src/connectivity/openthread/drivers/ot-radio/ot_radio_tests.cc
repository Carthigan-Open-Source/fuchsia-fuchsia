// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/default.h>
#include <lib/fidl/cpp/wire/channel.h>
#include <lib/fit/defer.h>
#include <lib/zx/port.h>

#include <gtest/gtest.h>

#include "ot_radio.h"

namespace {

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

TEST(OtRadioTestCase, EmptyFrameRejectedTest) {
  ot::OtRadioDevice dev(nullptr);
  ASSERT_EQ(zx::port::create(0, &dev.port_), ZX_OK);

  async::Loop setup_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  auto cleanup = fit::defer([&] {
    setup_loop.Shutdown();
    dev.LoopForTest().Shutdown();
  });
  ASSERT_EQ(setup_loop.StartThread("ot-radio-test-setup-loop"), ZX_OK);

  auto setup_endpoints = fidl::CreateEndpoints<fuchsia_lowpan_spinel::DeviceSetup>();
  ASSERT_EQ(setup_endpoints.status_value(), ZX_OK);
  auto setup_binding =
      fidl::BindServer(setup_loop.dispatcher(), std::move(setup_endpoints->server), &dev);
  fidl::WireSyncClient<fuchsia_lowpan_spinel::DeviceSetup> setup_client(
      std::move(setup_endpoints->client));

  auto device_endpoints = fidl::CreateEndpoints<fuchsia_lowpan_spinel::Device>();
  ASSERT_EQ(device_endpoints.status_value(), ZX_OK);

  auto set_channel_result = setup_client->SetChannel(std::move(device_endpoints->server));
  ASSERT_EQ(set_channel_result.status(), ZX_OK);
  ASSERT_TRUE(set_channel_result->is_ok());

  dev.SetPowerStatusForTest(OT_SPINEL_DEVICE_ON);
  dev.SetOutboundAllowanceForTest(ot::kOutboundAllowanceInit);

  fidl::WireSyncClient<fuchsia_lowpan_spinel::Device> device_client(
      std::move(device_endpoints->client));

  // Sending a zero-length frame while powered on with positive outbound
  // allowance must emit OnError(kUnspecified, false) without out-of-bounds
  // reads, queueing an empty TX packet, or consuming outbound allowance.
  fidl::VectorView<uint8_t> empty_frame;
  ASSERT_EQ(device_client->SendFrame(empty_frame).status(), ZX_OK);
  ASSERT_EQ(dev.LoopForTest().RunUntilIdle(), ZX_OK);
  ASSERT_EQ(dev.GetTxQueueSizeForTest(), 0u);
  ASSERT_EQ(dev.GetOutboundAllowanceForTest(), ot::kOutboundAllowanceInit);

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
  ASSERT_TRUE(event_handler.HandleOneEvent(device_client.client_end()).ok());
  ASSERT_EQ(event_handler.unexpected_events_, 0u);
  ASSERT_TRUE(event_handler.on_error_called_);
  ASSERT_EQ(event_handler.error_, fuchsia_lowpan_spinel::wire::Error::kUnspecified);
  ASSERT_FALSE(event_handler.did_close_);

  device_client = {};
  ASSERT_EQ(dev.LoopForTest().RunUntilIdle(), ZX_OK);
  setup_binding.Unbind();
}

}  // namespace
